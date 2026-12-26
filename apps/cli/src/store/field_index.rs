//! Local, opt-in cache of authenticated MP4 headers and their enclosing
//! byte ranges. Deleted caches can be rebuilt from the immutable source.
//! Field indexes are never part of a commit, transport or checkout.
use std::{
    fs::{self, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};

use dits_core::{
    assemble::{Assembly, Piece},
    column::Column,
    field_index::{Builder, Checked, Index, Plan, CHUNK, MAX_SIBLINGS, MAX_WINDOWS},
    recipe::Recipe,
};

use super::{atomic::sync_directory, recipe::invalid, ContentSink, RepoError, Repository};
use crate::core::{Hash, ManifestEntry};

const DIRECTORY: &str = "field-index-v1";
const MAGIC: &[u8; 8] = b"DTSFLDI\x01";
const REBUILD: &str =
    "missing or invalid field index. Rebuild it with dits relight FILE --from REV --build-index";

fn directory(repo: &Repository, create: bool) -> Result<PathBuf, RepoError> {
    if repo.objects().encryption_enabled() {
        return Err(invalid(
            "field indexes retain plaintext and cannot be used with encrypted stores",
        ));
    }
    let path = repo.dits_dir().join(DIRECTORY);
    if create {
        match fs::create_dir(&path) {
            Ok(()) => {},
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {},
            Err(e) => return Err(e.into()),
        }
    }
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return Err(invalid(REBUILD));
    }
    Ok(path)
}

struct Sink {
    plan:    Plan,
    builder: Builder,
}

impl ContentSink for Sink {
    fn append(&mut self, data: &[u8]) -> io::Result<()> {
        self.builder.extend(data).map_err(io::Error::other)
    }
    fn restart(&mut self) -> io::Result<()> {
        self.builder = Builder::new(self.plan.clone()).map_err(io::Error::other)?;
        Ok(())
    }
}

fn save(repo: &Repository, id: Hash, cache: &Index) -> Result<u64, RepoError> {
    let dir = directory(repo, true)?;
    let path = dir.join(id.to_hex());
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    let mut out = BufWriter::new(&mut tmp);
    let (data, siblings) = cache.parts();
    let plan = cache.plan();
    out.write_all(MAGIC)?;
    out.write_all(&plan.size().to_le_bytes())?;
    out.write_all(&(plan.windows().len() as u32).to_le_bytes())?;
    out.write_all(&(siblings.len() as u32).to_le_bytes())?;
    for (start, len) in plan.windows() {
        out.write_all(&start.to_le_bytes())?;
        out.write_all(&len.to_le_bytes())?;
    }
    out.write_all(data)?;
    out.write_all(siblings.as_flattened())?;
    out.flush()?;
    drop(out);
    tmp.as_file().sync_all()?;
    let size = tmp.as_file().metadata()?.len();
    tmp.persist(path).map_err(|e| e.error)?;
    sync_directory(&dir);
    Ok(size)
}

fn next<const N: usize>(reader: &mut impl Read) -> Result<[u8; N], RepoError> {
    let mut buf = [0; N];
    reader.read_exact(&mut buf).map_err(|_| invalid(REBUILD))?;
    Ok(buf)
}

fn load(repo: &Repository, root: Hash, size: u64) -> Result<(Checked, u64), RepoError> {
    let path = directory(repo, false)?.join(root.to_hex());
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
        return Err(invalid(REBUILD));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).map_err(|_| invalid(REBUILD))?;
    let length = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    if &next::<8>(&mut reader)? != MAGIC || u64::from_le_bytes(next(&mut reader)?) != size {
        return Err(invalid(REBUILD));
    }
    let windows = u32::from_le_bytes(next(&mut reader)?) as usize;
    let count = u32::from_le_bytes(next(&mut reader)?) as usize;
    if !(1..=MAX_WINDOWS).contains(&windows) || count > MAX_SIBLINGS {
        return Err(invalid(REBUILD));
    }
    let mut plan = Plan::new(size).map_err(invalid)?;
    for _ in 0..windows {
        let start = u64::from_le_bytes(next(&mut reader)?);
        let n = u64::from_le_bytes(next(&mut reader)?);
        plan.include(start, n).map_err(invalid)?;
        if !start.is_multiple_of(CHUNK) || (!n.is_multiple_of(CHUNK) && start + n != size) {
            return Err(invalid(REBUILD));
        }
    }
    if plan.windows().len() != windows
        || length != 24 + 16 * windows as u64 + plan.retained() as u64 + 32 * count as u64
    {
        return Err(invalid(REBUILD));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(plan.retained())
        .map_err(|_| invalid("insufficient memory for field data"))?;
    bytes.resize(plan.retained(), 0);
    reader.read_exact(&mut bytes)?;
    let mut siblings = Vec::new();
    siblings
        .try_reserve_exact(count)
        .map_err(|_| invalid("insufficient memory for field index"))?;
    siblings.resize(count, [0u8; 32]);
    reader.read_exact(siblings.as_flattened_mut())?;
    if reader.read(&mut [0])? != 0 {
        return Err(invalid(REBUILD));
    }
    let checked = Index::from_parts(plan, bytes, siblings)
        .and_then(|cache| cache.authenticate(root))
        .map_err(invalid)?;
    Ok((checked, length))
}

fn column(op: Assembly) -> Result<Column, RepoError> {
    op.output_size().map_err(invalid)?;
    op.column_layout()
        .ok_or_else(|| invalid("indexed assembly must assign a single column"))?;
    op.pieces
        .into_iter()
        .find_map(|piece| match piece {
            Piece::Column(field) => Some(field),
            _ => None,
        })
        .ok_or_else(|| invalid("missing assignment"))
}

/// A reader of the exact authenticated spans. It errors on a gap rather
/// than falling through to a different revision or to the working file.
pub struct FieldReader {
    id:       Hash,
    position: u64,
    bytes:    u64,
    proof:    Checked,
}

impl FieldReader {
    pub fn cache_bytes(&self) -> u64 {
        self.bytes
    }
    pub fn retained_bytes(&self) -> u64 {
        self.proof.index().plan().retained() as u64
    }
    pub(super) fn target(mut self, entry: &ManifestEntry, op: Assembly) -> Result<Hash, RepoError> {
        if self.id != entry.content_hash
            || self.proof.size() != entry.size
            || op.source_size != entry.size
        {
            return Err(invalid("field index source mismatch"));
        }
        self.proof.assign(column(op)?).map_err(invalid)
    }
}

impl Read for FieldReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self
            .proof
            .read_at(self.position, buf)
            .map_err(io::Error::other)?;
        self.position += n as u64;
        Ok(n)
    }
}

impl Seek for FieldReader {
    fn seek(&mut self, offset: SeekFrom) -> io::Result<u64> {
        self.position = match offset {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(n) => self.proof.size().checked_add_signed(n),
            SeekFrom::Current(n) => self.position.checked_add_signed(n),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid field seek"))?;
        Ok(self.position)
    }
}

impl Repository {
    // Repeated assignments use the original immutable table. The cache
    // therefore never grows with revision count. Authenticate the original
    // and the presented version independently.
    fn field_basis(
        &self,
        entry: &ManifestEntry,
    ) -> Result<(ManifestEntry, Option<Column>), RepoError> {
        if let Some(Recipe::Assembly(op)) = self.recipe(entry)? {
            if op.column_layout().is_some() {
                let base = self.pinned_source(&op.manifest, &op.path)?;
                if op.source_size != entry.size || base.size != entry.size {
                    return Err(invalid("invalid field source sizes"));
                }
                return Ok((base, Some(column(op)?)));
            }
        }
        Ok((entry.clone(), None))
    }

    pub fn build_field_index(&self, entry: &ManifestEntry, plan: Plan) -> Result<u64, RepoError> {
        if entry.size != plan.size() {
            return Err(invalid("wrong logical size for field index"));
        }
        let (base, prior) = self.field_basis(entry)?;
        let mut sink = Sink { builder: Builder::new(plan.clone()).map_err(invalid)?, plan };
        self.materialize(&base, &mut sink)?;
        let original = sink
            .builder
            .finish()
            .and_then(|index| index.authenticate(base.content_hash))
            .map_err(invalid)?;
        let bytes = save(self, base.content_hash, original.index())?;
        if let Some(field) = prior {
            let mut copy = original;
            if copy.assign(field).map_err(invalid)? != entry.content_hash {
                return Err(invalid("field source replay mismatch"));
            }
        }
        Ok(bytes)
    }

    pub fn open_field_index(&self, entry: &ManifestEntry) -> Result<FieldReader, RepoError> {
        let (base, prior) = self.field_basis(entry)?;
        let (mut proof, bytes) = load(self, base.content_hash, base.size)?;
        if let Some(field) = prior {
            if proof.assign(field).map_err(invalid)? != entry.content_hash {
                return Err(invalid("indexed field digest mismatch"));
            }
        }
        Ok(FieldReader { id: entry.content_hash, position: 0, bytes, proof })
    }
}
