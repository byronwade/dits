//! Stream a seekable source once. FFmpeg only needs one pair to supply
//! the track configuration. All large picture payloads go straight to
//! their final positions in the unexposed candidate.

use std::{
    fs::{self, File},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::Path,
};

use anyhow::{ensure, Context, Result};
use dits_core::{
    quantize::{atom, shared},
    weighted::GOP,
};

const FTYP: &[u8; 28] = b"\0\0\0\x1cftypisom\0\0\x02\0isomiso2mp41";
const START: u64 = FTYP.len() as u64 + 16;

pub(super) struct Movie {
    file:   BufWriter<File>,
    hidden: Vec<u32>,
    bank:   Vec<Vec<u8>>,
    intra:  bool,
    params: Vec<Vec<u8>>,
}

impl Movie {
    pub fn new(candidate: &Path, intra: bool) -> Result<Self> {
        let mut file =
            BufWriter::with_capacity(256 << 10, File::options().write(true).open(candidate)?);
        file.write_all(FTYP)?;
        file.write_all(b"\0\0\0\x01mdat\0\0\0\0\0\0\0\0")?;
        Ok(Self { file, hidden: vec![], bank: vec![], params: vec![], intra })
    }

    pub fn parameter(&mut self, n: u8, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= 65535, "oversized HEVC parameter");
        if self.hidden.is_empty() {
            self.params.push(bytes.to_vec());
        } else {
            ensure!(
                self.params.get(n as usize).is_some_and(|v| v == bytes),
                "HEVC parameters changed within source"
            );
        }
        Ok(())
    }

    pub fn pair(&mut self, prefix: &[u8], payload: &[u8], display: &[u8]) -> Result<()> {
        let phase = if self.intra {
            0
        } else {
            self.hidden.len() % GOP as usize
        };
        if let Some(old) = self.bank.get(phase) {
            ensure!(display == old, "differing packets in shared display slot");
        } else {
            self.bank.push(display.to_vec());
        }
        let n = u32::try_from(prefix.len() + payload.len())?;
        self.file.write_all(&n.to_be_bytes())?;
        self.file.write_all(prefix)?;
        self.file.write_all(payload)?;
        self.hidden.push(n + 4);
        Ok(())
    }

    pub fn finish(mut self, template: &Path, tick: u32) -> Result<()> {
        ensure!(template.metadata()?.len() <= 20 << 20, "oversized template");
        let data = fs::read(template)?;
        let mut data = data.as_slice();
        let mut moov = None;
        while !data.is_empty() {
            let item = atom(data, data.len() as u64).map_err(anyhow::Error::msg)?;
            if &item.kind == b"moov" {
                ensure!(moov.is_none(), "more than one template moov");
                moov = Some(&data[item.header..item.length as usize]);
            }
            data = &data[item.length as usize..];
        }
        let width = u32::try_from(self.bank.first().context("missing display sample")?.len())?;
        for packet in self.bank {
            ensure!(packet.len() == width as usize, "variable shared packet sizes");
            self.file.write_all(&width.to_be_bytes())?;
            self.file.write_all(&packet)?;
        }
        let mdat_bytes = self.file.stream_position()? - FTYP.len() as u64;
        let movie = shared::movie(
            moov.context("missing template moov")?,
            START,
            &self.hidden,
            width + 4,
            self.intra,
            tick,
        )
        .map_err(anyhow::Error::msg)?;
        self.file.write_all(&movie)?;
        self.file.seek(SeekFrom::Start(START - 8))?;
        self.file.write_all(&mdat_bytes.to_be_bytes())?;
        self.file.flush()?;
        Ok(())
    }
}
