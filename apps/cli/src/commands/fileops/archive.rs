//! Archive command - Create archives from repository content.

use std::{
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;

use crate::{
    store::Repository,
    util::{normalize_repo_input_path, validate_repo_relative_path},
};

/// Archive format
#[derive(Debug, Clone, Copy)]
pub enum ArchiveFormat {
    Tar,
    TarGz,
    Zip,
}

impl ArchiveFormat {
    pub fn from_str(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "tar" => Some(Self::Tar),
            "tar.gz" | "tgz" => Some(Self::TarGz),
            "zip" => Some(Self::Zip),
            _ => None,
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            Self::Tar => ".tar",
            Self::TarGz => ".tar.gz",
            Self::Zip => ".zip",
        }
    }
}

/// Options for archive command
pub struct ArchiveOptions {
    /// Output format
    pub format:   ArchiveFormat,
    /// Commit/branch/tag to archive
    pub tree_ish: String,
    /// Prefix to add to all paths
    pub prefix:   Option<String>,
    /// Output file (None = stdout, except for binary formats)
    pub output:   Option<PathBuf>,
    /// Specific paths to include
    pub paths:    Vec<String>,
}

/// Validated archive member naming and selection options.
///
/// Archive readers commonly extract paths verbatim, so both user-controlled
/// prefixes and selectors are normalized before the output file is created.
struct ArchivePaths {
    prefix:    Option<String>,
    selectors: Vec<String>,
}

impl ArchivePaths {
    fn from_options(options: &ArchiveOptions) -> Result<Self> {
        let prefix = options
            .prefix
            .as_deref()
            .map(|prefix| {
                normalize_repo_input_path(prefix).map_err(|reason| {
                    anyhow::anyhow!("Invalid archive prefix '{}': {}", prefix, reason)
                })
            })
            .transpose()?
            .filter(|prefix| prefix != ".");

        let selectors = options
            .paths
            .iter()
            .map(|selector| {
                normalize_repo_input_path(selector).map_err(|reason| {
                    anyhow::anyhow!("Invalid archive path '{}': {}", selector, reason)
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Self { prefix, selectors })
    }

    fn includes(&self, path: &str) -> bool {
        self.selectors.is_empty()
            || self.selectors.iter().any(|selector| {
                selector == "."
                    || path == selector
                    || matches!(
                        path.strip_prefix(selector),
                        Some(remainder) if remainder.starts_with('/')
                    )
            })
    }

    fn member_path(&self, path: &str) -> Result<String> {
        let member = match &self.prefix {
            Some(prefix) => format!("{prefix}/{path}"),
            None => path.to_string(),
        };
        validate_repo_relative_path(&member).map_err(|reason| {
            anyhow::anyhow!("Unsafe archive member path '{}': {}", member, reason)
        })?;
        anyhow::ensure!(
            crate::util::metadata_component(&member).is_none(),
            "unsafe archive path: {member}"
        );
        Ok(member)
    }
}

/// Stream a recorded snapshot. The output is never a source, and no partial
/// or unverified archive becomes visible under the requested name.
pub fn archive(options: &ArchiveOptions) -> Result<PathBuf> {
    let workspace = crate::commands::workspace::Workspace::open_read_only()?;
    let repo = &workspace.repo;
    let mut selected = ArchivePaths::from_options(options)?;
    selected.selectors = workspace.paths(&options.paths)?;
    let tree = repo.manifest_of(&repo.find_revision(&options.tree_ish)?)?;
    let output = options.output.clone().unwrap_or_else(|| {
        PathBuf::from(format!(
            "{}{}",
            options.tree_ish.replace('/', "-"),
            options.format.extension()
        ))
    });
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    anyhow::ensure!(
        !parent.starts_with(repo.dits_dir()),
        "cannot create an archive inside repository metadata"
    );
    anyhow::ensure!(output.symlink_metadata().is_err(), "refusing to replace {}", output.display());
    for selector in &selected.selectors {
        anyhow::ensure!(
            tree.paths()
                .any(|p| crate::util::path_is_within(p, selector)),
            "no recorded files match '{selector}'"
        );
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut file = BufWriter::new(temp.as_file_mut());
    match options.format {
        ArchiveFormat::Zip => {
            use zip::{write::SimpleFileOptions, ZipWriter};
            let mut zip = ZipWriter::new(&mut file);
            for (path, entry) in tree.iter().filter(|(p, _)| selected.includes(p)) {
                let options = SimpleFileOptions::default()
                    .large_file(entry.size >= u32::MAX as u64)
                    .unix_permissions(mode(entry));
                zip.start_file(selected.member_path(path)?, options)?;
                let mut reader = repo.open_entry(entry)?;
                std::io::copy(&mut reader, &mut zip)?;
                reader.verify_to_end()?;
            }
            zip.finish()?;
        },
        ArchiveFormat::Tar => write_tar(repo, &tree, &selected, &mut file)?,
        ArchiveFormat::TarGz => {
            let mut encoder =
                flate2::write::GzEncoder::new(&mut file, flate2::Compression::default());
            write_tar(repo, &tree, &selected, &mut encoder)?;
            encoder.finish()?;
        },
    }
    file.flush()?;
    drop(file);
    temp.as_file().sync_all()?;
    temp.persist_noclobber(&output).map_err(|e| e.error)?;
    println!("Created archive: {}", output.display());
    Ok(output)
}

fn mode(entry: &crate::core::ManifestEntry) -> u32 {
    if entry.mode == crate::core::FileMode::Executable {
        0o755
    } else {
        0o644
    }
}

fn write_tar<W: Write>(
    repo: &Repository,
    tree: &crate::core::Manifest,
    selected: &ArchivePaths,
    writer: W,
) -> Result<()> {
    let mut tar = tar::Builder::new(writer);
    for (path, entry) in tree.iter().filter(|(p, _)| selected.includes(p)) {
        let mut header = tar::Header::new_gnu();
        header.set_size(entry.size);
        header.set_mode(mode(entry));
        let mut reader = repo.open_entry(entry)?;
        tar.append_data(&mut header, selected.member_path(path)?, &mut reader)?;
        reader.verify_to_end()?;
    }
    tar.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_archive_format_parsing() {
        assert!(matches!(ArchiveFormat::from_str("zip"), Some(ArchiveFormat::Zip)));
        assert!(matches!(ArchiveFormat::from_str("tar"), Some(ArchiveFormat::Tar)));
        assert!(matches!(ArchiveFormat::from_str("tar.gz"), Some(ArchiveFormat::TarGz)));
        assert!(ArchiveFormat::from_str("unknown").is_none());
    }

    #[test]
    fn test_archive_extension() {
        assert_eq!(ArchiveFormat::Zip.extension(), ".zip");
        assert_eq!(ArchiveFormat::TarGz.extension(), ".tar.gz");
    }

    #[test]
    fn archive_paths_are_confined_and_component_aware() {
        let options = ArchiveOptions {
            format:   ArchiveFormat::Zip,
            tree_ish: "HEAD".to_string(),
            prefix:   Some("./release/".to_string()),
            output:   None,
            paths:    vec!["src".to_string()],
        };
        let paths = ArchivePaths::from_options(&options).unwrap();

        assert!(paths.includes("src/main.rs"));
        assert!(!paths.includes("src-old/main.rs"));
        assert_eq!(paths.member_path("src/main.rs").unwrap(), "release/src/main.rs");

        for prefix in ["../escape", "/absolute", "safe/../../escape"] {
            let options = ArchiveOptions {
                format:   ArchiveFormat::Tar,
                tree_ish: "HEAD".to_string(),
                prefix:   Some(prefix.to_string()),
                output:   None,
                paths:    Vec::new(),
            };
            assert!(ArchivePaths::from_options(&options).is_err());
        }

        for selector in ["../escape", "/absolute", "safe/../../escape"] {
            let options = ArchiveOptions {
                format:   ArchiveFormat::Tar,
                tree_ish: "HEAD".to_string(),
                prefix:   None,
                output:   None,
                paths:    vec![selector.to_string()],
            };
            assert!(ArchivePaths::from_options(&options).is_err());
        }
    }
}
