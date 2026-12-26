//! Proxy variant storage.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use super::variant::{ProxyVariant, VariantType};
use crate::{
    core::Hash,
    store::{hash_file, replace_file},
    util::safe_join_repo_path,
};

/// Storage for proxy variants.
pub struct ProxyStore {
    /// Base directory for proxy storage (.dits/proxies).
    base_dir: PathBuf,
}

impl ProxyStore {
    /// Create a new proxy store.
    pub fn new(dits_dir: &Path) -> Self {
        Self { base_dir: dits_dir.join("proxies") }
    }

    /// Initialize the proxy store directory structure.
    pub fn init(&self) -> std::io::Result<()> {
        for name in ["variants", "data"] {
            fs::create_dir_all(self.checked(&self.base_dir.join(name))?)?;
        }
        Ok(())
    }

    /// Copy cached renditions to a fresh directory excluded from all working
    /// trees. A view never moves HEAD or substitutes a rendition for a master.
    pub fn export_view(&self, tree: &crate::Manifest) -> io::Result<(PathBuf, usize)> {
        let directory = self.checked(&self.base_dir.join("views"))?;
        fs::create_dir_all(&directory)?;
        let view = tempfile::Builder::new()
            .prefix("view-")
            .tempdir_in(directory)?;
        let mut count = 0;
        for (path, entry) in tree.iter() {
            for kind in [
                VariantType::Proxy1080p,
                VariantType::Proxy720p,
                VariantType::Proxy540p,
                VariantType::ProxyHalf,
                VariantType::ProxyQuarter,
            ] {
                let Some(variant) = self.load(&entry.content_hash, kind)? else {
                    continue;
                };
                let source = self.checked(&self.data_path(&variant.content_hash))?;
                if !source.symlink_metadata()?.is_file() {
                    return Err(io::Error::other("expected a regular proxy file"));
                }
                let ext = match variant.codec.as_deref() {
                    Some("dnxhd") => "mxf",
                    Some("prores_ks") => "mov",
                    _ => "mp4",
                };
                let target = safe_join_repo_path(view.path(), &format!("{path}.proxy.{ext}"))?;
                fs::create_dir_all(target.parent().unwrap())?;
                let mut out = fs::File::create_new(&target)?;
                io::copy(&mut fs::File::open(source)?, &mut out)?;
                drop(out);
                if hash_file(&target)? != (variant.content_hash, variant.size) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the cached proxy for '{path}' is corrupt"),
                    ));
                }
                count += 1;
                break;
            }
        }
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no cached proxies for this revision. Run 'dits proxy-generate' on the matching \
                 sources first",
            ));
        }
        Ok((view.keep(), count))
    }

    fn checked(&self, path: &Path) -> io::Result<PathBuf> {
        let root = self.base_dir.parent().expect("proxies has a parent");
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        safe_join_repo_path(root, &crate::util::normalize_separators(&relative.to_string_lossy()))
    }

    /// Import only verified proxy bytes, publishing metadata last. The caller
    /// owns the generated file and removes it with its temporary directory.
    pub fn import(&self, result: &super::ProxyResult) -> io::Result<()> {
        let mut variant = result.variant.clone();
        let path = self.checked(&self.data_path(&variant.content_hash))?;
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        io::copy(&mut fs::File::open(&result.proxy_path)?, &mut staged)?;
        if hash_file(staged.path())? != (variant.content_hash, variant.size) {
            return Err(io::Error::other("generated proxy changed during import"));
        }
        staged.as_file().sync_data()?;
        staged.persist(path).map_err(|error| error.error)?;
        if let Some(thumbnail) = &result.thumbnail_path {
            let data = fs::read(thumbnail)?;
            let hash = crate::Hasher::hash(&data);
            self.store_data(&hash, &data)?;
            variant.thumbnail_hash = Some(hash);
        }
        self.store(&variant)
    }

    /// Get the path to a variant's metadata file.
    fn variant_path(&self, parent_hash: &Hash, variant_type: VariantType) -> PathBuf {
        let hash_hex = parent_hash.to_hex();
        let type_name = format!("{:?}", variant_type).to_lowercase();
        self.base_dir
            .join("variants")
            .join(&hash_hex[..2])
            .join(format!("{}_{}.json", &hash_hex[2..], type_name))
    }

    /// Get the path to proxy data storage.
    fn data_path(&self, content_hash: &Hash) -> PathBuf {
        let hash_hex = content_hash.to_hex();
        self.base_dir
            .join("data")
            .join(&hash_hex[..2])
            .join(&hash_hex[2..])
    }

    /// Store a proxy variant.
    pub fn store(&self, variant: &ProxyVariant) -> std::io::Result<()> {
        let path = self.checked(&self.variant_path(&variant.parent_hash, variant.variant_type))?;

        // Create parent directory
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Write variant metadata
        let json = variant.to_json();
        replace_file(path.parent().unwrap(), &path, json.as_bytes())?;

        Ok(())
    }

    /// Store proxy data (the actual proxy file content).
    pub fn store_data(&self, content_hash: &Hash, data: &[u8]) -> std::io::Result<()> {
        let path = self.checked(&self.data_path(content_hash))?;

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        if crate::Hasher::hash(data) != *content_hash {
            return Err(io::Error::other("proxy content hash mismatch"));
        }
        replace_file(path.parent().unwrap(), &path, data)?;
        Ok(())
    }

    /// Load a proxy variant.
    pub fn load(
        &self,
        parent_hash: &Hash,
        variant_type: VariantType,
    ) -> std::io::Result<Option<ProxyVariant>> {
        let path = self.checked(&self.variant_path(parent_hash, variant_type))?;

        if !path.exists() {
            return Ok(None);
        }

        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() > 32 * 1024 * 1024 {
            return Err(io::Error::other("invalid proxy metadata file"));
        }
        let json = fs::read_to_string(&path)?;
        let variant = ProxyVariant::from_json(&json)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        if variant.parent_hash != *parent_hash || variant.variant_type != variant_type {
            return Err(io::Error::other("proxy does not belong to this source and variant"));
        }
        Ok(Some(variant))
    }

    /// Load proxy data.
    pub fn load_data(&self, content_hash: &Hash) -> std::io::Result<Option<Vec<u8>>> {
        let path = self.checked(&self.data_path(content_hash))?;

        if !path.exists() {
            return Ok(None);
        }

        let data = fs::read(&path)?;
        if crate::Hasher::hash(&data) != *content_hash {
            return Err(io::Error::other("proxy content hash mismatch"));
        }
        Ok(Some(data))
    }

    /// Check if a proxy variant exists.
    pub fn exists(&self, parent_hash: &Hash, variant_type: VariantType) -> bool {
        self.variant_path(parent_hash, variant_type).exists()
    }

    /// List all variants for a parent asset.
    pub fn list_variants(&self, parent_hash: &Hash) -> std::io::Result<Vec<ProxyVariant>> {
        let hash_hex = parent_hash.to_hex();
        let dir = self.checked(&self.base_dir.join("variants").join(&hash_hex[..2]))?;

        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut variants = Vec::new();
        let prefix = &hash_hex[2..];

        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let file_name = entry.file_name().to_string_lossy().to_string();

            if entry.file_type()?.is_file()
                && file_name.starts_with(prefix)
                && file_name.ends_with(".json")
            {
                if let Ok(json) = fs::read_to_string(entry.path()) {
                    if let Ok(variant) = ProxyVariant::from_json(&json) {
                        variants.push(variant);
                    }
                }
            }
        }

        Ok(variants)
    }

    /// List all proxies in the store.
    pub fn list_all(&self) -> std::io::Result<Vec<ProxyVariant>> {
        let variants_dir = self.checked(&self.base_dir.join("variants"))?;

        if !variants_dir.exists() {
            return Ok(Vec::new());
        }

        let mut variants = Vec::new();

        // Walk through fan-out directories
        for dir_entry in fs::read_dir(&variants_dir)? {
            let dir_entry = dir_entry?;
            if !dir_entry.file_type()?.is_dir() {
                continue;
            }

            for file_entry in fs::read_dir(dir_entry.path())? {
                let file_entry = file_entry?;
                let path = file_entry.path();

                if file_entry.file_type()?.is_file()
                    && path.extension().is_some_and(|e| e == "json")
                {
                    if let Ok(json) = fs::read_to_string(&path) {
                        if let Ok(variant) = ProxyVariant::from_json(&json) {
                            variants.push(variant);
                        }
                    }
                }
            }
        }

        Ok(variants)
    }

    /// Delete a proxy variant.
    pub fn delete(&self, parent_hash: &Hash, variant_type: VariantType) -> std::io::Result<bool> {
        let path = self.checked(&self.variant_path(parent_hash, variant_type))?;

        if !path.exists() {
            return Ok(false);
        }

        let Some(variant) = self.load(parent_hash, variant_type)? else {
            return Ok(false);
        };
        let others = self.list_all()?;
        fs::remove_file(&path)?;
        for hash in [Some(variant.content_hash), variant.thumbnail_hash]
            .into_iter()
            .flatten()
        {
            if !others.iter().any(|other| {
                (other.parent_hash != *parent_hash || other.variant_type != variant_type)
                    && (other.content_hash == hash || other.thumbnail_hash == Some(hash))
            }) {
                let _ = fs::remove_file(self.checked(&self.data_path(&hash))?);
            }
        }
        Ok(true)
    }

    /// Get proxy storage statistics.
    pub fn stats(&self) -> std::io::Result<ProxyStoreStats> {
        let mut stats = ProxyStoreStats::default();

        let data_dir = self.checked(&self.base_dir.join("data"))?;
        if data_dir.exists() {
            for dir_entry in fs::read_dir(&data_dir)? {
                let dir_entry = dir_entry?;
                if !dir_entry.file_type()?.is_dir() {
                    continue;
                }

                for file_entry in fs::read_dir(dir_entry.path())? {
                    let file_entry = file_entry?;
                    if let Ok(metadata) = file_entry.metadata() {
                        stats.data_files += 1;
                        stats.data_size += metadata.len();
                    }
                }
            }
        }

        let variants = self.list_all()?;
        stats.variant_count = variants.len();

        // Count by type
        for variant in &variants {
            *stats
                .by_type
                .entry(format!("{:?}", variant.variant_type))
                .or_insert(0) += 1;
        }

        Ok(stats)
    }
}

/// Proxy store statistics.
#[derive(Debug, Default)]
pub struct ProxyStoreStats {
    /// Number of variant metadata files.
    pub variant_count: usize,
    /// Number of proxy data files.
    pub data_files:    usize,
    /// Total size of proxy data in bytes.
    pub data_size:     u64,
    /// Counts by variant type.
    pub by_type:       HashMap<String, usize>,
}

impl ProxyStoreStats {
    /// Get human-readable size string.
    pub fn data_size_human(&self) -> String {
        if self.data_size >= 1024 * 1024 * 1024 {
            format!("{:.2} GB", self.data_size as f64 / (1024.0 * 1024.0 * 1024.0))
        } else if self.data_size >= 1024 * 1024 {
            format!("{:.2} MB", self.data_size as f64 / (1024.0 * 1024.0))
        } else {
            format!("{:.2} KB", self.data_size as f64 / 1024.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::core::Hasher;

    #[test]
    fn test_proxy_store_init() {
        let temp = TempDir::new().unwrap();
        let store = ProxyStore::new(temp.path());

        store.init().unwrap();

        assert!(temp.path().join("proxies").exists());
        assert!(temp.path().join("proxies/variants").exists());
        assert!(temp.path().join("proxies/data").exists());
    }

    #[test]
    fn test_store_and_load_variant() {
        let temp = TempDir::new().unwrap();
        let store = ProxyStore::new(temp.path());
        store.init().unwrap();

        let parent_hash = Hasher::hash(b"test parent content");
        let content_hash = Hasher::hash(b"test proxy content");

        let variant = ProxyVariant::new(
            parent_hash,
            VariantType::Proxy1080p,
            content_hash,
            1024,
            vec![content_hash],
        );

        store.store(&variant).unwrap();

        let loaded = store.load(&parent_hash, VariantType::Proxy1080p).unwrap();
        assert!(loaded.is_some());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.parent_hash, parent_hash);
        assert_eq!(loaded.variant_type, VariantType::Proxy1080p);
    }
}
