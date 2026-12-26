//! A portable, source-bound IRIDAS 1D .cube. The source and table have
//! independent byte identities. Decoding a movie is deliberately outside
//! this module. All table math operates on unsigned 8-bit RGB code values.

use std::fmt::Write;

use crate::Hash;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Look {
    lanes: [[u8; 256]; 3],
}

impl Look {
    pub const MAX_SIZE: usize = 8192;

    /// Contrast in thousandths about the exact midpoint 127.5. Add
    /// brightness afterwards. Round half up once and clamp to `[0,255]`.
    pub fn adjust(brightness: i16, contrast: u16) -> Result<Self> {
        if !(-255..=255).contains(&brightness) || contrast > 8000 {
            return Err("expected brightness in -255..255 and contrast in 0..8000");
        }
        let table = std::array::from_fn(|i| {
            let scaled = (2 * i as i32 - 255) * i32::from(contrast)
                + 255_000
                + 2_000 * i32::from(brightness);
            (scaled + 1000).div_euclid(2000).clamp(0, 255) as u8
        });
        Ok(Self { lanes: [table; 3] })
    }

    /// Either one table shared by all channels or three consecutive
    /// 256-byte tables in red, green, blue order.
    pub fn curves(data: &[u8]) -> Result<Self> {
        match data.as_chunks::<256>() {
            ([lane], []) => Ok(Self { lanes: [*lane; 3] }),
            ([r, g, b], []) => Ok(Self {
                lanes: [*r, *g, *b],
            }),
            _ => Err("expected one or three 256-byte tables"),
        }
    }

    pub fn then(&self, next: &Self) -> Self {
        Self {
            lanes: std::array::from_fn(|lane| {
                self.lanes[lane].map(|v| next.lanes[lane][v as usize])
            }),
        }
    }

    /// Apply to a stream, including reads starting mid-pixel. The alpha
    /// channel of RGBA is kept byte for byte.
    pub fn apply(&self, offset: u64, data: &mut [u8], channels: usize) -> Result<()> {
        if !matches!(channels, 1 | 3 | 4) {
            return Err("expected gray, RGB or RGBA");
        }
        if channels == 1 && (self.lanes[0] != self.lanes[1] || self.lanes[0] != self.lanes[2]) {
            return Err("a grayscale stream requires matching channel curves");
        }
        let mut lane = (offset % channels as u64) as usize;
        for x in data {
            if lane < 3 {
                *x = self.lanes[lane][*x as usize];
            }
            lane += 1;
            if lane == channels {
                lane = 0;
            }
        }
        Ok(())
    }

    /// Keep the input digest in a comment so ordinary .cube readers can
    /// load the sidecar. Never write a path, executable or user-supplied
    /// directive into the table.
    pub fn cube(&self, hash: Hash, size: u64) -> Vec<u8> {
        let mut result = format!(
            "# Dits look 1 BLAKE3 {hash} {size}\nTITLE \"Dits RGB\"\nLUT_1D_SIZE 256\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n"
        );
        for i in 0..256 {
            for (lane, t) in self.lanes.iter().enumerate() {
                // Round up by <1 ppm. Six-place nearest decimal rounding
                // can truncate one code low in third-party integer readers.
                // The closest 8-bit value is unchanged in either convention.
                let normalized = (u32::from(t[i]) * 1_000_000).div_ceil(255);
                write!(
                    &mut result,
                    "{}.{:06}{}",
                    normalized / 1_000_000,
                    normalized % 1_000_000,
                    if lane == 2 { '\n' } else { ' ' }
                )
                .unwrap();
            }
        }
        result.into_bytes()
    }

    /// This reads Dits-produced tables only. Re-encode to check the hash,
    /// length, marker, exact precision, field count and every separator.
    pub fn parse(data: &[u8], hash: Hash, size: u64) -> Result<Self> {
        if data.len() > Self::MAX_SIZE {
            return Err("oversized Dits look");
        }
        let text = std::str::from_utf8(data).map_err(|_| "invalid Dits look")?;
        let mut rows = text.lines().skip(5);
        let mut look = Self {
            lanes: [[0; 256]; 3],
        };
        for i in 0..256 {
            let mut row = rows.next().ok_or("truncated Dits look")?.split(' ');
            for table in &mut look.lanes {
                let token = row.next().ok_or("missing channel in Dits look")?;
                let value = match token {
                    "1.000000" => 1_000_000,
                    _ => token
                        .strip_prefix("0.")
                        .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|n| n.parse::<u32>().ok())
                        .ok_or("invalid Dits look value")?,
                };
                table[i] = ((value * 255 + 500_000) / 1_000_000) as u8;
            }
        }
        if look.cube(hash, size) != data {
            return Err("noncanonical look or source identity mismatch");
        }
        Ok(look)
    }
}
