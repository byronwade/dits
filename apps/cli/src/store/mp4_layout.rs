//! Exact byte layout of ISO-BMFF files stored as structural atoms plus media.
//!
//! Dits splits a supported MP4/MOV into its `ftyp`, its offset-normalized
//! `moov`, the other top-level atoms, and one chunked `mdat` payload. This
//! module is the single place that turns that metadata back into an ordered
//! list of byte segments. Restore uses it to write a file, and ingest uses the
//! *same* code to prove that the split is reversible before it is recorded, so
//! the two can never disagree.
//!
//! Two facts about the stored metadata matter for repositories written by older
//! versions:
//!
//! - `other_atoms` was always recorded in file order, but older readers looked
//!   atoms up by type. Files with several atoms of one type (two `free` atoms,
//!   vendor `uuid` boxes) came back wrong even though nothing was lost.
//!   [`Mp4Parts::segments`] pairs atoms by position, which recovers them.
//! - The `mdat` header form was not recorded. The three legal forms are few
//!   enough to try, and the entry's content hash identifies the right one.

use byteorder::{BigEndian, ByteOrder};

use crate::core::{Hash, Mp4Metadata, StoredAtom};

/// Atoms larger than this in total are not worth holding in memory; such files
/// are stored as ordinary chunked files instead.
pub(crate) const MAX_STRUCTURE_BYTES: u64 = 64 * 1024 * 1024;

/// The legal encodings of an `mdat` atom header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MdatHeader {
    /// 32-bit size, or the 64-bit form when the payload does not fit. This is
    /// the only form older Dits versions can write.
    Canonical,
    /// 64-bit size even though the payload would fit in 32 bits. Cameras and
    /// muxers that reserve space up front write this.
    Extended,
    /// Size zero, meaning "until the end of the file".
    ToEndOfFile,
}

impl MdatHeader {
    /// Every form, most likely first.
    pub(crate) const ALL: [Self; 3] = [Self::Canonical, Self::Extended, Self::ToEndOfFile];

    fn encode(self, payload: u64) -> Option<Vec<u8>> {
        match self {
            Self::Canonical => Some(crate::mp4::create_mdat_header(payload)),
            Self::Extended => {
                let total = payload.checked_add(16)?;
                let mut header = Vec::with_capacity(16);
                header.extend_from_slice(&1u32.to_be_bytes());
                header.extend_from_slice(b"mdat");
                header.extend_from_slice(&total.to_be_bytes());
                Some(header)
            },
            Self::ToEndOfFile => Some(b"\0\0\0\0mdat".to_vec()),
        }
    }
}

/// One contiguous run of the reconstructed file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Segment {
    /// Structural bytes, already in their final form.
    Literal(Vec<u8>),
    /// The media payload, streamed from the entry's chunks.
    Media {
        /// Payload length in bytes.
        size: u64,
    },
}

impl Segment {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::Literal(bytes) => bytes.len() as u64,
            Self::Media { size } => *size,
        }
    }
}

/// Why recorded metadata cannot describe a complete file.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum LayoutError {
    #[error("the recorded atom order has no '{0}' atom")]
    MissingAtom(&'static str),
    #[error(
        "the original file had more than one '{0}' atom, and the Dits version that recorded it \
         kept only the first"
    )]
    DroppedAtom(&'static str),
    #[error("{expected} additional atoms were recorded in order, but {actual} were stored")]
    AtomCount { expected: usize, actual: usize },
    #[error("atom '{expected}' was recorded in order, but '{actual}' was stored in its place")]
    AtomOrder { expected: String, actual: String },
    #[error("stored atom '{0}' has neither inline data nor an object reference")]
    EmptyAtom(String),
    #[error("stored atom '{atom}' cannot be read: {reason}")]
    Unavailable { atom: String, reason: String },
    #[error("the file size overflows a 64-bit integer")]
    SizeOverflow,
}

/// The structural bytes of one MP4/MOV, resolved from the object store or taken
/// directly from a file being added.
#[derive(Clone, Debug)]
pub(crate) struct Mp4Parts {
    /// Complete `ftyp` atom.
    pub(crate) ftyp:   Vec<u8>,
    /// Complete `moov` atom with chunk offsets relative to the media payload.
    pub(crate) moov:   Vec<u8>,
    /// Remaining top-level atoms as `(type, complete bytes)`, in file order.
    pub(crate) others: Vec<(String, Vec<u8>)>,
}

impl Mp4Parts {
    /// Pair stored atoms with their bytes, loading the ones kept as objects.
    pub(crate) fn resolve_others(
        stored: &[StoredAtom],
        mut load: impl FnMut(&Hash) -> Result<Vec<u8>, String>,
    ) -> Result<Vec<(String, Vec<u8>)>, LayoutError> {
        stored
            .iter()
            .map(|atom| {
                let bytes = match (&atom.inline_data, &atom.hash) {
                    (Some(inline), _) => inline.clone(),
                    (None, Some(hash)) => load(hash).map_err(|reason| {
                        LayoutError::Unavailable { atom: atom.atom_type.clone(), reason }
                    })?,
                    (None, None) => return Err(LayoutError::EmptyAtom(atom.atom_type.clone())),
                };
                Ok((atom.atom_type.clone(), bytes))
            })
            .collect()
    }

    /// Lay the file out in order, using one particular `mdat` header form.
    pub(crate) fn segments(
        &self,
        metadata: &Mp4Metadata,
        header: MdatHeader,
    ) -> Result<Vec<Segment>, LayoutError> {
        const DEFAULT_ORDER: [&str; 3] = ["ftyp", "moov", "mdat"];
        let order: Vec<&str> = if metadata.atom_order.is_empty() {
            DEFAULT_ORDER.to_vec()
        } else {
            metadata.atom_order.iter().map(String::as_str).collect()
        };

        for required in DEFAULT_ORDER {
            match order.iter().filter(|atom| **atom == required).count() {
                1 => {},
                0 => return Err(LayoutError::MissingAtom(required)),
                _ => return Err(LayoutError::DroppedAtom(required)),
            }
        }
        let expected_others = order.len() - DEFAULT_ORDER.len();
        // Repositories written before other atoms were tracked have an empty
        // order; everything else must account for every atom.
        if expected_others != self.others.len() {
            return Err(LayoutError::AtomCount {
                expected: expected_others,
                actual:   self.others.len(),
            });
        }

        let mdat_header = header
            .encode(metadata.mdat_size)
            .ok_or(LayoutError::SizeOverflow)?;

        // First pass: find where the media payload lands, because the absolute
        // offsets inside `moov` depend on it even when `moov` comes first.
        let mut others = self.others.iter();
        let mut position = 0u64;
        let mut media_start = 0u64;
        for atom in &order {
            let length = match *atom {
                "ftyp" => self.ftyp.len() as u64,
                "moov" => self.moov.len() as u64,
                "mdat" => {
                    media_start = position
                        .checked_add(mdat_header.len() as u64)
                        .ok_or(LayoutError::SizeOverflow)?;
                    (mdat_header.len() as u64)
                        .checked_add(metadata.mdat_size)
                        .ok_or(LayoutError::SizeOverflow)?
                },
                other => {
                    let (stored, bytes) = others.next().expect("atom counts were compared above");
                    if stored != other {
                        return Err(LayoutError::AtomOrder {
                            expected: other.to_string(),
                            actual:   stored.clone(),
                        });
                    }
                    bytes.len() as u64
                },
            };
            position = position
                .checked_add(length)
                .ok_or(LayoutError::SizeOverflow)?;
        }

        let mut others = self.others.iter();
        let mut segments = Vec::with_capacity(order.len() + 1);
        for atom in &order {
            match *atom {
                "ftyp" => segments.push(Segment::Literal(self.ftyp.clone())),
                "moov" => {
                    let mut moov = self.moov.clone();
                    if metadata.needs_offset_patching {
                        shift_offsets(
                            &mut moov,
                            &metadata.stco_offsets,
                            &metadata.co64_offsets,
                            media_start,
                        );
                    }
                    segments.push(Segment::Literal(moov));
                },
                "mdat" => {
                    segments.push(Segment::Literal(mdat_header.clone()));
                    segments.push(Segment::Media { size: metadata.mdat_size });
                },
                _ => {
                    let (_, bytes) = others.next().expect("atom counts were compared above");
                    segments.push(Segment::Literal(bytes.clone()));
                },
            }
        }
        Ok(segments)
    }

    /// Whether readers that look atoms up by type (every version before
    /// positional pairing) also reconstruct this file correctly.
    ///
    /// New entries only use the split form when this holds, so a repository
    /// written by this version stays readable by the ones before it.
    pub(crate) fn readable_by_type_lookup(&self) -> bool {
        self.others
            .iter()
            .enumerate()
            .all(|(index, (kind, bytes))| {
                self.others[index + 1..]
                    .iter()
                    .all(|(other_kind, other_bytes)| kind != other_kind || bytes == other_bytes)
            })
    }
}

/// Add `media_start` to every chunk offset, turning payload-relative offsets
/// back into absolute file offsets.
///
/// Ingest subtracts with the same wrapping arithmetic, so the two operations
/// are exact inverses even for tables that contain nonsense values.
fn shift_offsets(moov: &mut [u8], stco: &[(u64, u32)], co64: &[(u64, u32)], media_start: u64) {
    for (offset, count) in stco {
        for entry in table_entries(moov, *offset, *count, 4) {
            let value = BigEndian::read_u32(entry);
            BigEndian::write_u32(entry, value.wrapping_add(media_start as u32));
        }
    }
    for (offset, count) in co64 {
        for entry in table_entries(moov, *offset, *count, 8) {
            let value = BigEndian::read_u64(entry);
            BigEndian::write_u64(entry, value.wrapping_add(media_start));
        }
    }
}

/// Complete `width`-byte entries of one table, clipped to the atom.
fn table_entries(
    moov: &mut [u8],
    offset: u64,
    count: u32,
    width: usize,
) -> impl Iterator<Item = &mut [u8]> {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(moov.len());
    moov[start..].chunks_exact_mut(width).take(count as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    fn parts(others: &[(&str, &[u8])]) -> Mp4Parts {
        // One stco table with two payload-relative offsets at byte 8.
        let mut body = 0u32.to_be_bytes().to_vec();
        body.extend_from_slice(&5u32.to_be_bytes());
        Mp4Parts {
            ftyp:   atom(b"ftyp", b"isom"),
            moov:   atom(b"moov", &body),
            others: others
                .iter()
                .map(|(kind, bytes)| (kind.to_string(), bytes.to_vec()))
                .collect(),
        }
    }

    fn metadata(order: &[&str], mdat_size: u64) -> Mp4Metadata {
        Mp4Metadata {
            mdat_size,
            needs_offset_patching: true,
            stco_offsets: vec![(8, 2)],
            atom_order: order.iter().map(|atom| atom.to_string()).collect(),
            ..Default::default()
        }
    }

    fn assemble(segments: &[Segment], media: &[u8]) -> Vec<u8> {
        segments
            .iter()
            .flat_map(|segment| match segment {
                Segment::Literal(bytes) => bytes.clone(),
                Segment::Media { size } => {
                    assert_eq!(*size, media.len() as u64);
                    media.to_vec()
                },
            })
            .collect()
    }

    #[test]
    fn offsets_follow_the_media_payload_wherever_it_lands() {
        let parts = parts(&[("free", b"\0\0\0\x08free")]);
        for order in [
            ["ftyp", "moov", "free", "mdat"],
            ["ftyp", "free", "mdat", "moov"],
            ["free", "ftyp", "mdat", "moov"],
        ] {
            let bytes = assemble(
                &parts
                    .segments(&metadata(&order, 6), MdatHeader::Canonical)
                    .unwrap(),
                b"MEDIA!",
            );
            let media_start = bytes.windows(6).position(|w| w == b"MEDIA!").unwrap() as u32;
            let table = bytes.windows(4).position(|w| w == b"moov").unwrap() + 4;
            assert_eq!(BigEndian::read_u32(&bytes[table..]), media_start);
            assert_eq!(BigEndian::read_u32(&bytes[table + 4..]), media_start + 5);
        }
    }

    #[test]
    fn atoms_of_one_type_are_paired_by_position() {
        let parts = parts(&[("free", b"first"), ("free", b"second")]);
        let bytes = assemble(
            &parts
                .segments(
                    &metadata(&["ftyp", "free", "moov", "free", "mdat"], 0),
                    MdatHeader::Canonical,
                )
                .unwrap(),
            b"",
        );
        let first = bytes.windows(5).position(|w| w == b"first").unwrap();
        let moov = bytes.windows(4).position(|w| w == b"moov").unwrap();
        let second = bytes.windows(6).position(|w| w == b"second").unwrap();
        assert!(first < moov && moov < second);
        assert!(!parts.readable_by_type_lookup());
    }

    #[test]
    fn identical_repeated_atoms_stay_readable_by_older_versions() {
        assert!(parts(&[("free", b"same"), ("free", b"same"), ("uuid", b"x")])
            .readable_by_type_lookup());
    }

    #[test]
    fn every_mdat_header_form_is_encoded_as_the_specification_requires() {
        assert_eq!(MdatHeader::Canonical.encode(10).unwrap(), b"\0\0\0\x12mdat");
        assert_eq!(MdatHeader::Extended.encode(10).unwrap(), b"\0\0\0\x01mdat\0\0\0\0\0\0\0\x1a");
        assert_eq!(MdatHeader::ToEndOfFile.encode(10).unwrap(), b"\0\0\0\0mdat");
        assert_eq!(MdatHeader::Extended.encode(u64::MAX), None);
    }

    #[test]
    fn metadata_that_lost_an_atom_is_rejected_instead_of_guessed() {
        let two_mdats = metadata(&["ftyp", "moov", "mdat", "mdat"], 4);
        assert_eq!(
            parts(&[]).segments(&two_mdats, MdatHeader::Canonical),
            Err(LayoutError::DroppedAtom("mdat"))
        );
        assert_eq!(
            parts(&[])
                .segments(&metadata(&["ftyp", "free", "moov", "mdat"], 4), MdatHeader::Canonical),
            Err(LayoutError::AtomCount { expected: 1, actual: 0 })
        );
        assert_eq!(
            parts(&[("uuid", b"x")])
                .segments(&metadata(&["ftyp", "free", "moov", "mdat"], 4), MdatHeader::Canonical),
            Err(LayoutError::AtomOrder {
                expected: "free".to_string(),
                actual:   "uuid".to_string(),
            })
        );
        assert_eq!(
            parts(&[]).segments(&metadata(&["ftyp", "mdat"], 4), MdatHeader::Canonical),
            Err(LayoutError::MissingAtom("moov"))
        );
    }

    #[test]
    fn offset_tables_that_run_past_the_atom_are_clipped() {
        let mut parts = parts(&[]);
        parts.moov.truncate(13); // Leaves one complete entry and one stray
                                 // byte.
        let mut metadata = metadata(&["ftyp", "moov", "mdat"], 0);
        metadata.stco_offsets = vec![(8, u32::MAX), (u64::MAX, 1)];
        let segments = parts.segments(&metadata, MdatHeader::Canonical).unwrap();
        let Segment::Literal(moov) = &segments[1] else {
            panic!("moov is structural")
        };
        let media_start = parts.ftyp.len() + parts.moov.len() + 8;
        assert_eq!(BigEndian::read_u32(&moov[8..]) as usize, media_start);
        assert_eq!(moov[12], parts.moov[12]);
    }
}
