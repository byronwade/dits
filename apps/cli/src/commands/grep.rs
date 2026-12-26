//! Search tracked working files, including additions. Never follow links.
//! Validate before printing so a text prefix on a binary file cannot leak
//! arbitrary data. Keep a single line regardless of file or match count.

use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, Write},
};

use anyhow::{Context, Result};
use regex::RegexBuilder;

use super::workspace::Workspace;
use crate::{
    core::{FileStatus, FileType},
    util::path_is_within,
};

#[derive(Clone, Debug, Default)]
pub struct GrepOptions {
    pub pattern:            String,
    pub line_number:        bool,
    pub ignore_case:        bool,
    pub word_regexp:        bool,
    pub count:              bool,
    pub files_with_matches: bool,
    pub fixed_strings:      bool,
    pub paths:              Vec<String>,
}

const MAX_LINE: u64 = 8 << 20;

fn lines(
    reader: &mut impl BufRead,
    mut visit: impl FnMut(u64, &str) -> io::Result<()>,
) -> io::Result<bool> {
    let mut data = Vec::new();
    let mut number = 0;
    // Avoid searching a binary prefix for its first newline.
    if reader.fill_buf()?.contains(&0) {
        return Ok(false);
    }
    loop {
        data.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut data)?;
        if n == 0 {
            return Ok(true);
        }
        if n as u64 > MAX_LINE || data.contains(&0) {
            return Ok(false);
        }
        let Ok(text) = std::str::from_utf8(&data) else {
            return Ok(false);
        };
        let line = match text.strip_suffix('\n') {
            Some(s) => s.strip_suffix('\r').unwrap_or(s),
            None => text,
        };
        number += 1;
        visit(number, line)?;
    }
}

pub fn grep(options: &GrepOptions) -> Result<()> {
    let work = Workspace::open_read_only()?;
    let index = work.repo.load_index_read_only()?;
    let paths = if options.paths.is_empty() {
        vec![work.path(".")?]
    } else {
        work.paths(&options.paths)?
    };
    let mut pattern = if options.fixed_strings {
        regex::escape(&options.pattern)
    } else {
        options.pattern.clone()
    };
    if options.word_regexp {
        pattern = format!(r"\b(?:{pattern})\b");
    }
    let re = RegexBuilder::new(&pattern)
        .case_insensitive(options.ignore_case)
        .build()
        .context("invalid search pattern")?;
    let mut output = io::stdout().lock();
    for (path, entry) in &index.entries {
        if entry.file_type != FileType::Regular
            || matches!(entry.status, FileStatus::Deleted | FileStatus::Untracked)
            || !paths.iter().any(|prefix| path_is_within(path, prefix))
        {
            continue;
        }
        let full = match work.repo.resolve_worktree_path(path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Skipping unsafe working path {path} ({e})");
                continue;
            },
        };
        match fs::symlink_metadata(&full) {
            Ok(info) if !info.is_file() => continue,
            Err(e)
                if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) =>
            {
                continue
            },
            Err(e) => return Err(e.into()),
            _ => {},
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let f = opts
            .open(&full)
            .with_context(|| format!("opening {path}"))?;
        let info = f.metadata()?;
        if !info.is_file() {
            continue;
        }
        let mut reader = BufReader::with_capacity(128 << 10, f.take(info.len()));
        let mut count = 0u64;
        if !lines(&mut reader, |_, text| {
            count += u64::from(re.is_match(text));
            Ok(())
        })? || count == 0
        {
            continue;
        }
        let display = work.display(path);
        if options.files_with_matches {
            writeln!(output, "{display}")?;
        } else if options.count {
            writeln!(output, "{display}:{count}")?;
        } else {
            let mut f = reader.into_inner().into_inner();
            f.rewind()?;
            let mut reader = BufReader::with_capacity(128 << 10, f.take(info.len()));
            let valid = lines(&mut reader, |number, text| {
                if re.is_match(text) {
                    if options.line_number {
                        writeln!(output, "{display}:{number}:{text}")?;
                    } else {
                        writeln!(output, "{display}:{text}")?;
                    }
                }
                Ok(())
            })?;
            anyhow::ensure!(valid, "{display} changed during search");
        }
    }
    output.flush()?;
    Ok(())
}
