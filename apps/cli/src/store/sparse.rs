//! Which tracked files a sparse checkout keeps in the working tree.
//!
//! Patterns live in `info/sparse-checkout` and use `.gitignore` syntax with the
//! meaning reversed: a matching file is *included*. As in Git, the last
//! matching pattern decides and `!` excludes again.
//!
//! An excluded file that is absent from the working tree is not a deletion. All
//! commands treat it as unchanged, so `add` cannot stage its removal by
//! accident. If an excluded file does exist, it is handled like any other.

use std::{fs, io, path::Path};

use crate::core::IgnoreMatcher;

/// Location of the pattern file relative to the checkout's state directory.
pub(crate) const SPARSE_FILE: &str = "info/sparse-checkout";

/// Selects the tracked files that belong in the working tree.
#[derive(Debug)]
pub(crate) struct SparseSelection {
    included: IgnoreMatcher,
}

impl SparseSelection {
    /// Load the selection, or `None` if every tracked file is checked out.
    pub(crate) fn load(state_dir: &Path) -> io::Result<Option<Self>> {
        let patterns = match fs::read_to_string(state_dir.join(SPARSE_FILE)) {
            Ok(patterns) => patterns,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Self::parse(&patterns))
    }

    /// A file without any pattern does not restrict anything.
    pub(crate) fn parse(patterns: &str) -> Option<Self> {
        patterns
            .lines()
            .map(str::trim)
            .any(|line| !line.is_empty() && !line.starts_with('#'))
            .then(|| Self { included: IgnoreMatcher::from_patterns(patterns) })
    }

    pub(crate) fn includes(&self, path: &str) -> bool {
        self.included.is_ignored_str(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_are_included_recursively() {
        let selection = SparseSelection::parse("/src/\n/media/scene 1/\n").unwrap();
        for path in ["src/main.rs", "src/deep/er/file", "media/scene 1/take.mov"] {
            assert!(selection.includes(path), "{path}");
        }
        for path in ["README", "srcs/a", "other/src/a", "media/scene 2/take.mov"] {
            assert!(!selection.includes(path), "{path}");
        }
    }

    #[test]
    fn the_last_matching_pattern_decides() {
        let selection = SparseSelection::parse("*\n!*.mov\n/hero.mov\n").unwrap();
        assert!(selection.includes("notes.txt"));
        assert!(!selection.includes("day1/a.mov"));
        assert!(selection.includes("hero.mov"));
    }

    #[test]
    fn an_empty_pattern_file_selects_everything() {
        assert!(SparseSelection::parse("\n# nothing here\n").is_none());
    }
}
