use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::TempDir;

/// A repository that is used through the command line only.
pub struct Project {
    temp:   TempDir,
    /// Folder in which commands run, relative to the top.
    folder: String,
}

/// What a command printed, and whether it succeeded.
pub struct Output {
    pub success: bool,
    pub text:    String,
}

impl Project {
    pub fn new() -> Self {
        let project = Self { temp: TempDir::new().unwrap(), folder: String::new() };
        project.ok(&["init"]);
        project
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.temp.path().join(path)
    }

    /// Run the following commands in a folder of the repository.
    pub fn enter(&mut self, folder: &str) {
        fs::create_dir_all(self.path(folder)).unwrap();
        self.folder = folder.to_string();
    }

    pub fn write(&self, path: &str, content: impl AsRef<[u8]>) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    pub fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    pub fn exists(&self, path: &str) -> bool {
        self.path(path).symlink_metadata().is_ok()
    }

    pub fn run(&self, arguments: &[&str]) -> Output {
        run_in(&self.path(&self.folder), arguments)
    }

    /// Run a command that has to succeed.
    #[track_caller]
    pub fn ok(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments);
        assert!(output.success, "dits {arguments:?} failed:\n{}", output.text);
        output.text
    }

    /// Run a command that has to fail.
    #[track_caller]
    pub fn fails(&self, arguments: &[&str]) -> String {
        let output = self.run(arguments);
        assert!(!output.success, "dits {arguments:?} succeeded:\n{}", output.text);
        assert!(!output.text.contains("panicked"), "{}", output.text);
        output.text
    }

    pub fn commit_file(&self, path: &str, content: &str, message: &str) {
        self.write(path, content);
        self.ok(&["add", self.path(path).to_str().unwrap()]);
        self.ok(&["commit", "-m", message]);
    }

    /// The stored form of `HEAD`.
    pub fn head(&self) -> String {
        self.read(".dits/HEAD").trim().to_string()
    }

    /// The full hash of a commit.
    pub fn hash(&self, revision: &str) -> String {
        let shown = self.ok(&["show", "--no-patch", revision]);
        let hash = shown.split_whitespace().nth(1).unwrap().to_string();
        assert_eq!(hash.len(), 64, "{shown}");
        hash
    }

    #[track_caller]
    pub fn assert_clean(&self) {
        let status = self.ok(&["status"]);
        assert!(status.contains("nothing to commit, working tree clean"), "{status}");
    }
}

pub fn run_in(folder: &Path, arguments: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_dits"))
        .args(arguments)
        .current_dir(folder)
        .output()
        .unwrap();
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Output { success: output.status.success(), text }
}
