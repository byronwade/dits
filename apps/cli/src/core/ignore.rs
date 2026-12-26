//! .ditsignore file parsing and pattern matching.
//!
//! Implements gitignore-style pattern matching for excluding files from version
//! control.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// What a pattern does to the paths it matches.
#[derive(Clone, Copy, Debug)]
struct IgnoreRule {
    is_negation:      bool,
    directories_only: bool,
}

/// Ignore pattern matcher for filtering files.
///
/// Patterns follow gitignore: a pattern without a slash matches at any depth,
/// one with a slash is relative to the repository root, `*` stays within one
/// folder, and the last matching pattern decides. Unlike Git, a later pattern
/// can include a file again even though its folder is ignored.
#[derive(Debug)]
pub struct IgnoreMatcher {
    /// User-provided patterns in source order.
    patterns: GlobSet,
    /// The effect of the pattern with the same position.
    rules:    Vec<IgnoreRule>,
    /// Root directory for relative pattern matching.
    root:     PathBuf,
}

impl IgnoreMatcher {
    /// Create a new ignore matcher for the given repository root.
    ///
    /// Problems in `.ditsignore` are reported on standard error, because files
    /// that should have been ignored would otherwise be recorded silently.
    pub fn new(root: &Path) -> Self {
        let content = match Self::read_file(root) {
            Ok(content) => content,
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!(
                        "Warning: .ditsignore cannot be read, so nothing is ignored: {error}"
                    );
                }
                Vec::new()
            },
        };
        // Editors on Windows may put a byte order mark in front.
        let text =
            String::from_utf8_lossy(content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&content));
        let (matcher, problems) = Self::parse(&text, root);
        for problem in problems {
            eprintln!("Warning: .ditsignore {problem}");
        }
        matcher
    }

    fn read_file(root: &Path) -> io::Result<Vec<u8>> {
        let path = root.join(".ditsignore");
        if !path.symlink_metadata()?.is_file() {
            return Err(io::Error::other(".ditsignore must be a regular file"));
        }
        fs::read(path)
    }

    /// Destructive operations cannot guess which files an unreadable rule
    /// might have protected.
    pub(crate) fn checked(root: &Path) -> io::Result<Self> {
        let content = match Self::read_file(root) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let text = std::str::from_utf8(content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&content))
            .map_err(|_| io::Error::other("invalid UTF-8 in .ditsignore"))?;
        let (matcher, problems) = Self::parse(text, root);
        if !problems.is_empty() {
            return Err(io::Error::other(format!(".ditsignore {}", problems.join(", "))));
        }
        Ok(matcher)
    }

    pub(crate) fn checked_patterns(patterns: &str) -> io::Result<Self> {
        let (matcher, problems) = Self::parse(patterns, Path::new(""));
        if !problems.is_empty() {
            return Err(io::Error::other(format!(
                "invalid sparse patterns: {}",
                problems.join(", ")
            )));
        }
        Ok(matcher)
    }

    /// Create a matcher from pattern text that does not come from
    /// `.ditsignore`. Paths are interpreted relative to the repository root.
    pub(crate) fn from_patterns(patterns: &str) -> Self {
        Self::parse(patterns, Path::new("")).0
    }

    /// Parse patterns, also returning a description of every unusable line.
    fn parse(text: &str, root: &Path) -> (Self, Vec<String>) {
        let mut patterns = GlobSetBuilder::new();
        let mut rules = Vec::new();
        let mut problems = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let Some((pattern, rule)) = parse_line(line) else {
                continue;
            };
            match GlobBuilder::new(&pattern)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
            {
                Ok(glob) => {
                    patterns.add(glob);
                    rules.push(rule);
                },
                Err(error) => {
                    problems.push(format!("line {} has no effect: {}", number + 1, error.kind()));
                },
            }
        }
        let patterns = patterns.build().unwrap_or_else(|error| {
            rules.clear();
            problems.push(format!("cannot be used: {error}"));
            GlobSet::empty()
        });
        (Self { patterns, rules, root: root.to_path_buf() }, problems)
    }

    /// Check if a file should be ignored.
    pub fn is_ignored(&self, path: &Path) -> bool {
        // Get path relative to root
        let relative = path.strip_prefix(&self.root).unwrap_or(path);
        self.decide(&crate::util::normalize_separators(&relative.to_string_lossy()), false)
    }

    /// Check if a file should be ignored (accepts string).
    pub fn is_ignored_str(&self, path: &str) -> bool {
        self.decide(path, false)
    }

    /// Check if a directory, and with it everything inside, should be ignored.
    pub(crate) fn is_directory_ignored(&self, path: &str) -> bool {
        self.decide(path, true)
    }

    fn decide(&self, path: &str, is_directory: bool) -> bool {
        // Repository metadata and Dits' own temporary files are never eligible
        // for re-inclusion.
        let name = path.rsplit('/').next().unwrap_or(path);
        if crate::util::metadata_component(path).is_some() || crate::store::is_temporary_name(name)
        {
            return true;
        }

        // Folders are considered from the root down. Each one, and finally the
        // path itself, either has a pattern of its own or shares the fate of
        // the folder it is in.
        let mut ignored = false;
        let ends = path.match_indices('/').map(|(slash, _)| (slash, true));
        for (end, is_directory) in ends.chain([(path.len(), is_directory)]) {
            let deciding = self
                .patterns
                .matches(&path[..end])
                .into_iter()
                .map(|position| self.rules[position])
                .rfind(|rule| is_directory || !rule.directories_only);
            if let Some(rule) = deciding {
                ignored = !rule.is_negation;
            }
        }
        ignored
    }

    /// Return whether a directory walker should descend into `path`.
    ///
    /// Repository metadata is always pruned. Other ignored directories are
    /// pruned only when the ignore file has no negations; otherwise a child
    /// may be explicitly re-included and the walker must inspect it.
    pub(crate) fn should_descend_into(&self, path: &str) -> bool {
        crate::util::metadata_component(path).is_none()
            && (self.rules.iter().any(|rule| rule.is_negation) || !self.is_directory_ignored(path))
    }

    /// Filter a list of paths, returning only non-ignored ones.
    pub fn filter_paths<'a>(&self, paths: impl Iterator<Item = &'a Path>) -> Vec<&'a Path> {
        paths.filter(|p| !self.is_ignored(p)).collect()
    }
}

/// Translate one gitignore line into a glob for repository-relative paths.
fn parse_line(line: &str) -> Option<(String, IgnoreRule)> {
    // Trailing spaces do not count unless the last one is escaped.
    let line = line.trim_start();
    let trimmed = line.trim_end();
    let line = if trimmed.ends_with('\\') && trimmed.len() < line.len() {
        &line[..trimmed.len() + 1]
    } else {
        trimmed
    };
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (pattern, is_negation) = match line.strip_prefix('!') {
        Some(pattern) => (pattern.trim_start(), true),
        None => (line, false),
    };
    let directories_only = pattern.ends_with('/');
    let pattern = pattern.trim_end_matches('/');
    if pattern.is_empty() {
        return None;
    }
    let glob = match pattern.strip_prefix('/') {
        Some(rooted) => rooted.to_string(),
        None if pattern.contains('/') => pattern.to_string(),
        None => format!("**/{pattern}"),
    };
    Some((glob, IgnoreRule { is_negation, directories_only }))
}

impl Default for IgnoreMatcher {
    fn default() -> Self {
        Self::new(Path::new("."))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tempfile::TempDir;

    use super::*;

    fn create_test_ignore(dir: &Path, content: &str) {
        let ignore_file = dir.join(".ditsignore");
        let mut file = fs::File::create(&ignore_file).unwrap();
        file.write_all(content.as_bytes()).unwrap();
    }

    #[test]
    fn test_always_ignores_dits_directory() {
        let dir = TempDir::new().unwrap();
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str(".dits/objects/test"));
        assert!(matcher.is_ignored_str(".dits/HEAD"));
    }

    #[test]
    fn git_metadata_and_temporary_files_are_always_ignored() {
        let matcher = IgnoreMatcher::from_patterns("!.git/**\n!*.tmp");
        for path in [
            ".git/config",
            "nested/.git/hooks/post-checkout",
            ".GIT/config",
            ".git./config",
            "git~1/config",
            "a/.0123456789abcdef0123456789abcdef.dits.tmp",
        ] {
            assert!(matcher.is_ignored_str(path), "{path}");
        }
        for path in [".gitignore", ".github/workflows/ci.yml", "git/config", "x.dits.tmp"] {
            assert!(!matcher.is_ignored_str(path), "{path}");
        }
    }

    #[test]
    fn a_star_stays_within_one_folder() {
        let matcher = IgnoreMatcher::from_patterns("renders/*.mov\n/cache*\n");
        assert!(matcher.is_ignored_str("renders/final.mov"));
        assert!(!matcher.is_ignored_str("renders/approved/final.mov"));
        assert!(matcher.is_ignored_str("cache-1/frame.exr"));
        assert!(!matcher.is_ignored_str("shots/cache-1/frame.exr"));
    }

    #[test]
    fn a_pattern_with_a_slash_is_relative_to_the_root() {
        let matcher = IgnoreMatcher::from_patterns("shots/old\n");
        assert!(matcher.is_ignored_str("shots/old/a.mov"));
        assert!(!matcher.is_ignored_str("project/shots/old/a.mov"));
        assert!(!matcher.is_ignored_str("shots/older/a.mov"));
    }

    #[test]
    fn a_trailing_slash_only_matches_folders() {
        let matcher = IgnoreMatcher::from_patterns("proxies/\n");
        assert!(matcher.is_ignored_str("a/proxies/clip.mov"));
        assert!(!matcher.is_ignored_str("a/proxies"));
        assert!(matcher.is_directory_ignored("a/proxies"));
        assert!(!matcher.should_descend_into("a/proxies"));
    }

    #[test]
    fn including_a_folder_does_not_include_files_with_their_own_pattern() {
        let matcher = IgnoreMatcher::from_patterns("*.log\n!logs/\n");
        assert!(matcher.is_ignored_str("logs/today.log"));
        assert!(!matcher.is_ignored_str("logs/today.txt"));
    }

    #[test]
    fn special_first_characters_can_be_escaped() {
        let matcher = IgnoreMatcher::from_patterns("\\#notes\n\\!urgent.txt\n# comment\nend\\ \n");
        for path in ["#notes", "!urgent.txt", "end "] {
            assert!(matcher.is_ignored_str(path), "{path:?}");
        }
        assert!(!matcher.is_ignored_str("comment"));
        assert!(!matcher.is_ignored_str("end"));
    }

    #[test]
    fn files_saved_by_windows_editors_are_understood() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join(".ditsignore"),
            b"\xef\xbb\xbf*.tmp\r\nr\xe9sum\xe9\r\n*.log\r\n",
        )
        .unwrap();
        let matcher = IgnoreMatcher::new(dir.path());
        assert!(matcher.is_ignored_str("a.tmp"));
        assert!(matcher.is_ignored_str("a.log"));
    }

    #[test]
    fn unusable_patterns_are_reported_and_do_not_disable_the_others() {
        let (matcher, problems) = IgnoreMatcher::parse("*.a\n[z-a]\n*.b", Path::new(""));
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("line 2"), "{problems:?}");
        assert!(matcher.is_ignored_str("x.a") && matcher.is_ignored_str("x.b"));
    }

    #[test]
    fn test_simple_pattern() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "*.tmp\n*.log");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("test.tmp"));
        assert!(matcher.is_ignored_str("debug.log"));
        assert!(!matcher.is_ignored_str("test.txt"));
    }

    #[test]
    fn test_directory_pattern() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "target/\nnode_modules/");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("target/debug/test"));
        assert!(matcher.is_ignored_str("node_modules/package/index.js"));
        assert!(!matcher.is_ignored_str("src/target.rs"));
    }

    #[test]
    fn test_wildcard_patterns() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "*.o\nbuild/**/*.bin");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("main.o"));
        assert!(matcher.is_ignored_str("lib/util.o"));
    }

    #[test]
    fn test_negation_pattern() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "*.mp4\n!important.mp4");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("video.mp4"));
        assert!(!matcher.is_ignored_str("important.mp4"));
    }

    #[test]
    fn test_last_matching_rule_wins() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "*.log\n!important.log\nimportant.log\n");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("important.log"));

        create_test_ignore(dir.path(), "*.log\nimportant.log\n!important.log\n");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(!matcher.is_ignored_str("important.log"));
    }

    #[test]
    fn test_dits_metadata_cannot_be_reincluded() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "!.dits/HEAD\n!.dits/**\n");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str(".dits/HEAD"));
        assert!(matcher.is_ignored_str(".dits/objects/test"));
        assert!(matcher.is_ignored_str("nested/.dits/HEAD"));
    }

    #[test]
    fn test_directory_pruning_preserves_negated_descendants() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "ignored/\n!ignored/keep.txt\n");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.should_descend_into("ignored"));
        assert!(!matcher.is_ignored_str("ignored/keep.txt"));
        assert!(!matcher.should_descend_into(".dits"));
    }

    #[test]
    fn test_ignored_directory_without_negations_can_be_pruned() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "ignored/\n");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(!matcher.should_descend_into("ignored"));
        assert!(matcher.should_descend_into("src"));
    }

    #[test]
    fn test_comment_and_empty_lines() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "# This is a comment\n\n*.tmp\n   # Another comment\n*.log");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("test.tmp"));
        assert!(matcher.is_ignored_str("test.log"));
    }

    #[test]
    fn test_rooted_pattern() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "/build\n/dist");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("build/output.bin"));
        assert!(matcher.is_ignored_str("dist/app.js"));
        // Nested directories should NOT be ignored with rooted pattern
        // (though our simplified implementation might match them)
    }

    #[test]
    fn test_nested_directory_pattern() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(dir.path(), "**/cache/**");
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("cache/data.bin"));
        assert!(matcher.is_ignored_str("src/cache/temp.bin"));
        assert!(matcher.is_ignored_str("a/b/cache/c/d.bin"));
    }

    #[test]
    fn test_common_media_patterns() {
        let dir = TempDir::new().unwrap();
        create_test_ignore(
            dir.path(),
            r#"
# Build artifacts
*.o
*.a
target/

# OS files
.DS_Store
Thumbs.db

# Temp files
*.tmp
*.swp
*~

# Generated renders
renders/
exports/
"#,
        );
        let matcher = IgnoreMatcher::new(dir.path());

        assert!(matcher.is_ignored_str("main.o"));
        assert!(matcher.is_ignored_str(".DS_Store"));
        assert!(matcher.is_ignored_str("renders/output.mp4"));
        assert!(matcher.is_ignored_str("exports/final.mov"));
        assert!(!matcher.is_ignored_str("src/main.rs"));
        assert!(!matcher.is_ignored_str("video.mp4"));
    }
}
