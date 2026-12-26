//! Source-bound export receipt. An ordinary file in a Dits tree, never
//! interpreted by normal reconstruction. A receiver must explicitly choose
//! to render with a compatible local tool. A receipt cannot contain command
//! lines, URLs, filenames, encoder options, or executable instructions.

use crate::{
    recipe::{Patch, MAX_LOGICAL},
    Hash,
};

const MAGIC: &[u8; 8] = b"DITSOUT\x01";
const HEADER: usize = 157;
pub const MAX_RUNS: usize = 8192;
pub const MAX_RECEIPT: usize = HEADER + (1 << 20);

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Preset {
    H264Mp4 = 1,
    ProresMov = 2,
    Vp9Webm = 3,
    Ffv1Mkv = 4,
    Png = 5,
    Jpeg = 6,
}

impl Preset {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264Mp4 => "h264-mp4",
            Self::ProresMov => "prores-mov",
            Self::Vp9Webm => "vp9-webm",
            Self::Ffv1Mkv => "ffv1-mkv",
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }

    fn parse(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::H264Mp4),
            2 => Ok(Self::ProresMov),
            3 => Ok(Self::Vp9Webm),
            4 => Ok(Self::Ffv1Mkv),
            5 => Ok(Self::Png),
            6 => Ok(Self::Jpeg),
            _ => Err("unknown export preset"),
        }
    }
}

/// Cap all encoded corrections, including their offsets and lengths.
/// Small files get a 64-byte floor. Never a second copy of an export.
pub fn budget(size: u64) -> usize {
    (size / 100).clamp(64, 1 << 20).min(size.saturating_sub(1)) as usize
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub preset: Preset,
    pub source: Hash,
    pub source_size: u64,
    pub look: Hash,
    pub size: u64,
    pub predicted: Hash,
    pub target: Hash,
    patches: Vec<Patch>,
}

impl Receipt {
    /// Both output hashes cover the complete byte stream. The second is
    /// computed after substituting the bounded literal exceptions.
    pub fn new(
        preset: Preset,
        source: (Hash, u64),
        look: Hash,
        size: u64,
        predicted: Hash,
        target: Hash,
        patches: Vec<Patch>,
    ) -> Result<Self> {
        let receipt = Self {
            preset,
            source: source.0,
            source_size: source.1,
            look,
            size,
            predicted,
            target,
            patches,
        };
        receipt.validate()?;
        Ok(receipt)
    }

    fn validate(&self) -> Result<()> {
        if !(1..=MAX_LOGICAL).contains(&self.size)
            || !(1..=MAX_LOGICAL).contains(&self.source_size)
            || self.patches.len() > MAX_RUNS
            || self.patches.is_empty() != (self.predicted == self.target)
        {
            return Err("invalid export size, hashes or correction count");
        }
        let mut remaining = budget(self.size);
        let mut end = 0;
        for (i, p) in self.patches.iter().enumerate() {
            remaining = remaining
                .checked_sub(12 + p.data.len())
                .ok_or("export correction budget exceeded")?;
            if p.at < end
                || (i > 0 && p.at == end)
                || p.remove == 0
                || p.remove != p.data.len() as u64
            {
                return Err("expected disjoint equal-length export corrections");
            }
            end =
                p.at.checked_add(p.remove)
                    .filter(|v| *v <= self.size)
                    .ok_or("correction past export end")?;
        }
        Ok(())
    }

    pub fn corrections(&self) -> usize {
        self.patches.len()
    }

    /// Apply just the corrections intersecting one output window.
    pub fn apply(&self, offset: u64, data: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|v| *v <= self.size)
            .ok_or("export exceeds recorded length")?;
        let first = self.patches.partition_point(|p| p.at + p.remove <= offset);
        for patch in &self.patches[first..] {
            if patch.at >= end {
                break;
            }
            let lo = offset.max(patch.at);
            let hi = end.min(patch.at + patch.remove);
            data[(lo - offset) as usize..(hi - offset) as usize]
                .copy_from_slice(&patch.data[(lo - patch.at) as usize..(hi - patch.at) as usize]);
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate()?;
        let mut bytes = MAGIC.to_vec();
        bytes.push(self.preset as u8);
        bytes.extend(self.source_size.to_le_bytes());
        bytes.extend(self.size.to_le_bytes());
        for digest in [self.source, self.look, self.predicted, self.target] {
            bytes.extend(digest.as_bytes());
        }
        bytes.extend((self.patches.len() as u32).to_le_bytes());
        for patch in &self.patches {
            bytes.extend(patch.at.to_le_bytes());
            bytes.extend((patch.data.len() as u32).to_le_bytes());
            bytes.extend(&patch.data);
        }
        Ok(bytes)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        if !(HEADER..=MAX_RECEIPT).contains(&data.len()) || !data.starts_with(MAGIC) {
            return Err("unknown or invalid export receipt");
        }
        let mut rest = &data[8..];
        fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N]> {
            let (head, tail) = bytes.split_first_chunk::<N>().ok_or("truncated receipt")?;
            *bytes = tail;
            Ok(*head)
        }
        let preset = Preset::parse(take::<1>(&mut rest)?[0])?;
        let source_size = u64::from_le_bytes(take(&mut rest)?);
        let size = u64::from_le_bytes(take(&mut rest)?);
        let source = Hash::from_bytes(take(&mut rest)?);
        let look = Hash::from_bytes(take(&mut rest)?);
        let predicted = Hash::from_bytes(take(&mut rest)?);
        let target = Hash::from_bytes(take(&mut rest)?);
        let count = u32::from_le_bytes(take(&mut rest)?) as usize;
        if count > MAX_RUNS || count > rest.len() / 13 || rest.len() > budget(size) {
            return Err("invalid export correction budget");
        }
        let mut patches = Vec::with_capacity(count);
        for _ in 0..count {
            let at = u64::from_le_bytes(take(&mut rest)?);
            let n = u32::from_le_bytes(take(&mut rest)?) as usize;
            let (data, tail) = rest
                .split_at_checked(n)
                .ok_or("truncated export correction")?;
            rest = tail;
            patches.push(Patch {
                at,
                remove: n as u64,
                data: data.to_vec(),
            });
        }
        if !rest.is_empty() {
            return Err("trailing export data");
        }
        Self::new(
            preset,
            (source, source_size),
            look,
            size,
            predicted,
            target,
            patches,
        )
    }
}
