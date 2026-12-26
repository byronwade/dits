//! First-parent provenance at the same path. Text follows equal lines
//! through insertions. Media attribution compares actual logical bytes at
//! the selected offsets, never the bytes of a recipe or an MP4 chunk list.

use std::{
    collections::HashSet,
    io::{Read, Seek, SeekFrom, Write},
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use similar::{capture_diff_slices_deadline, Algorithm, DiffOp};

use super::workspace::Workspace;
use crate::{
    core::{Commit, FileType, Hash, ManifestEntry},
    store::Repository,
};

const TEXT_LIMIT: u64 = 16 << 20;
const LINE_LIMIT: usize = 250_000;
const WINDOW: u64 = 4 << 20;
const OPEN: usize = usize::MAX;

fn author(commit: &Commit) -> String {
    let mut name = commit.author.name.chars().filter(|ch| !ch.is_control());
    let mut part = name.by_ref().take(20).collect::<String>();
    if name.next().is_some() {
        part.push('…');
    }
    format!("{} ({} {})", commit.hash.short(), part, commit.timestamp.format("%Y-%m-%d"))
}

fn parse_lines(range: Option<&str>, count: usize) -> Result<std::ops::Range<usize>> {
    let Some(s) = range else { return Ok(0..count) };
    let (a, b) = s.split_once(',').unwrap_or((s, s));
    ensure!(!a.is_empty() || !b.is_empty(), "expected a one-based line or range");
    let first = if a.is_empty() { 1 } else { a.parse::<usize>()? };
    let last = if b.is_empty() {
        count
    } else {
        b.parse::<usize>()?
    };
    ensure!(first > 0 && first <= count && first <= last, "invalid or empty line range");
    Ok(first - 1..last.min(count))
}

struct History<'a> {
    repo:   &'a Repository,
    file:   &'a str,
    commit: Commit,
    seen:   HashSet<Hash>,
}

impl History<'_> {
    fn prior(&mut self) -> Result<Option<(Commit, ManifestEntry)>> {
        let Some(id) = self.commit.parent else {
            return Ok(None);
        };
        ensure!(self.seen.insert(id), "cyclic history");
        let parent = self.repo.load_commit(&id)?;
        let Some(entry) = self.repo.load_manifest(&parent.manifest)?.remove(self.file) else {
            return Ok(None);
        };
        if entry.file_type != FileType::Regular {
            return Ok(None);
        }
        Ok(Some((parent, entry)))
    }

    fn summary(mut self, entry: &ManifestEntry) -> Result<()> {
        while let Some((parent, before)) = self.prior()? {
            if (before.content_hash, before.size) != (entry.content_hash, entry.size) {
                break;
            }
            self.commit = parent;
        }
        println!("{} bytes, BLAKE3 {}", entry.size, entry.content_hash);
        println!("Last content change along the first parent   {}", author(&self.commit));
        println!("Select logical offsets with --bytes OFFSET:LENGTH (up to 4 MiB).");
        Ok(())
    }

    fn bytes(mut self, entry: &ManifestEntry, range: &str) -> Result<()> {
        let (a, n) = range.split_once(':').context("expected OFFSET:LENGTH")?;
        let at = a.parse::<u64>()?;
        let length = n.parse::<u64>()?;
        ensure!(
            (1..=WINDOW).contains(&length)
                && at.checked_add(length).is_some_and(|end| end <= entry.size),
            "select up to 4 MiB within the file"
        );
        let read = |repo: &Repository, item: &ManifestEntry| -> Result<Vec<u8>> {
            let mut data = vec![0; length.min(item.size.saturating_sub(at)) as usize];
            if !data.is_empty() {
                let mut reader = repo.open_entry(item)?;
                reader.seek(SeekFrom::Start(at))?;
                reader.read_exact(&mut data)?;
                if at == 0 && length >= item.size {
                    reader.verify_to_end()?;
                }
            }
            Ok(data)
        };
        let current = read(self.repo, entry)?;
        let mut owners = vec![OPEN; current.len()];
        let mut unresolved = owners.len();
        let mut labels = vec![];
        let mut id = (entry.content_hash, entry.size);
        while unresolved > 0 {
            let Some((parent, before)) = self.prior()? else {
                break;
            };
            if id != (before.content_hash, before.size) {
                let old = read(self.repo, &before)?;
                let mut recorded = false;
                for (i, owner) in owners.iter_mut().enumerate() {
                    if *owner == OPEN && old.get(i) != Some(&current[i]) {
                        *owner = labels.len();
                        recorded = true;
                        unresolved -= 1;
                    }
                }
                if recorded {
                    labels.push(author(&self.commit));
                }
                id = (before.content_hash, before.size);
            }
            self.commit = parent;
        }
        let first = author(&self.commit);
        let mut output = std::io::stdout().lock();
        writeln!(output, "Byte offset   Length   Last change at this offset (first parent)")?;
        let mut i = 0;
        while i < owners.len() {
            let start = i;
            while i < owners.len() && owners[start] == owners[i] {
                i += 1;
            }
            writeln!(
                output,
                "{}   {}   {}",
                at + start as u64,
                i - start,
                labels.get(owners[start]).unwrap_or(&first)
            )?;
        }
        Ok(())
    }

    fn lines(mut self, entry: &ManifestEntry, text: String, range: Option<&str>) -> Result<()> {
        let lines = text.lines().take(LINE_LIMIT + 1).collect::<Vec<_>>();
        ensure!(lines.len() <= LINE_LIMIT, "too many lines for text history. Use --bytes");
        let selected = parse_lines(range, lines.len())?;
        let mut owners = vec![OPEN; selected.len()];
        let mut index = selected.clone().collect::<Vec<_>>();
        let mut labels = vec![];
        let mut newer = text.clone();
        let mut id = (entry.content_hash, entry.size);
        while index.iter().any(|v| *v != OPEN) {
            let Some((parent, before)) = self.prior()? else {
                break;
            };
            if id != (before.content_hash, before.size) {
                ensure!(before.size <= TEXT_LIMIT, "earlier text exceeds 16 MiB. Use --bytes");
                let Some(older) = read_text(self.repo, &before)? else {
                    break;
                };
                let old = older.lines().take(LINE_LIMIT + 1).collect::<Vec<_>>();
                ensure!(old.len() <= LINE_LIMIT, "too many lines for text history. Use --bytes");
                let new = newer.lines().collect::<Vec<_>>();
                let mut origins = vec![OPEN; new.len()];
                let deadline = Instant::now() + Duration::from_secs(5);
                let ops =
                    capture_diff_slices_deadline(Algorithm::Patience, &old, &new, Some(deadline));
                ensure!(Instant::now() < deadline, "diff time limit exceeded. Use --bytes");
                for op in ops {
                    if let DiffOp::Equal { old_index, new_index, len } = op {
                        for (i, slot) in origins[new_index..new_index + len].iter_mut().enumerate()
                        {
                            *slot = old_index + i;
                        }
                    }
                }
                let mut recorded = false;
                for (i, position) in index.iter_mut().enumerate() {
                    if *position == OPEN {
                        continue;
                    }
                    *position = origins[*position];
                    if *position == OPEN {
                        owners[i] = labels.len();
                        recorded = true;
                    }
                }
                if recorded {
                    labels.push(author(&self.commit));
                }
                newer = older;
                id = (before.content_hash, before.size);
            }
            self.commit = parent;
        }
        let first = author(&self.commit);
        let mut output = std::io::stdout().lock();
        for (line, idx) in selected.zip(owners) {
            writeln!(
                output,
                "{} {:>4}: {}",
                labels.get(idx).unwrap_or(&first),
                line + 1,
                lines[line]
            )?;
        }
        Ok(())
    }
}

fn read_text(repo: &Repository, entry: &ManifestEntry) -> Result<Option<String>> {
    let data = repo.reconstruct_entry_bytes(entry)?;
    Ok(if data.contains(&0) {
        None
    } else {
        String::from_utf8(data).ok()
    })
}

pub fn blame(file: &str, source: &str, lines: Option<&str>, bytes: Option<&str>) -> Result<()> {
    let work = Workspace::open_read_only()?;
    let file = work.path(file)?;
    let repo = &work.repo;
    let id = repo.find_revision(source)?;
    let commit = repo.load_commit(&id)?;
    let entry = repo
        .load_manifest(&commit.manifest)?
        .remove(&file)
        .context("path is absent from this revision")?;
    ensure!(entry.file_type == FileType::Regular, "expected a regular file");
    let history = History { repo, file: &file, commit, seen: HashSet::from([id]) };
    if let Some(range) = bytes {
        return history.bytes(&entry, range);
    }
    if entry.size <= TEXT_LIMIT
        && (entry.is_git_text()
            || lines.is_some()
            || std::path::Path::new(&file).extension().is_none())
    {
        if let Some(text) = read_text(repo, &entry)? {
            if text.lines().take(LINE_LIMIT + 1).count() <= LINE_LIMIT {
                return history.lines(&entry, text, lines);
            }
        }
    }
    if lines.is_some() {
        bail!("expected UTF-8 text up to 16 MiB and 250000 lines. Use --bytes for media");
    }
    history.summary(&entry)
}
