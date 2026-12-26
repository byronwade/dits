//! Skip physical reads of holes without changing the logical bytes. On Linux
//! SEEK_DATA is allowed to conservatively report the entire file as data.
//! Other filesystems retain the ordinary streaming path.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
};

/// A sequential cursor with optional knowledge of the next data extent.
pub(super) struct Extents<'a> {
    file:      &'a mut File,
    offset:    u64,
    size:      u64,
    sparse:    bool,
    next_data: u64,
}

impl<'a> Extents<'a> {
    pub(super) fn new(file: &'a mut File) -> io::Result<Self> {
        let meta = file.metadata()?;
        #[cfg(target_os = "linux")]
        let sparse = {
            use std::os::unix::fs::MetadataExt;
            meta.is_file()
                && meta.len() >= 4 << 20
                && meta.blocks().saturating_mul(512) < meta.len() / 2
        };
        #[cfg(not(target_os = "linux"))]
        let sparse = false;
        file.rewind()?;
        Ok(Self { file, offset: 0, size: meta.len(), sparse, next_data: 0 })
    }

    /// Only a complete, known hole is skipped. Partially occupied windows
    /// go through the normal read path. Never rely on st_blocks for bytes.
    pub(super) fn read_exact(&mut self, buffer: &mut [u8]) -> io::Result<()> {
        let end = self
            .offset
            .checked_add(buffer.len() as u64)
            .filter(|end| *end <= self.size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "file length changed"))?;
        if self.sparse {
            if self.next_data <= self.offset {
                self.locate_data()?;
            }
            if self.sparse && end <= self.next_data {
                buffer.fill(0);
                self.offset = end;
                return Ok(());
            }
            self.file.seek(SeekFrom::Start(self.offset))?;
        }
        self.file.read_exact(buffer)?;
        self.offset = end;
        Ok(())
    }

    fn locate_data(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: the exclusively borrowed File owns this descriptor
            // throughout the call. Linux regular files use signed offsets.
            let pos = unsafe {
                libc::lseek64(self.file.as_raw_fd(), self.offset as libc::off64_t, libc::SEEK_DATA)
            };
            if pos >= 0 && pos as u64 >= self.offset && pos as u64 <= self.size {
                self.next_data = pos as u64;
            } else if pos < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
                self.next_data = self.size;
            } else {
                // Unsupported filesystem or an unexpected result. Fall back
                // to ordinary reads from this position, including zeros.
                self.sparse = false;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn data_at_both_sides_of_a_window_and_a_short_final_hole() {
        let mut file = tempfile::tempfile().unwrap();
        let mut expected = vec![0; 12_345_679];
        for offset in [0, 127_999, 3_999_999, 4_000_000, 6_123_999, 12_000_000] {
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(&[49, 51, 53]).unwrap();
            expected[offset as usize..offset as usize + 3].copy_from_slice(&[49, 51, 53]);
        }
        file.set_len(expected.len() as u64).unwrap();
        let mut reader = Extents::new(&mut file).unwrap();
        let mut buf = vec![88; expected.len()];
        for part in buf.chunks_mut(400_000) {
            reader.read_exact(part).unwrap();
        }
        assert!(buf == expected);
        assert!(reader.read_exact(&mut [0]).is_err());
    }
}
