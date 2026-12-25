//! Show repository status.

use anyhow::Result;
use console::{style, StyledObject};

use crate::commands::{branching::print_instructions, workspace::Workspace};

/// Show what the next commit would contain and what is not staged yet.
pub fn status() -> Result<()> {
    let workspace = Workspace::open()?;
    let status = workspace.repo.status()?;
    let show = |path: &String| workspace.display(path);
    let moved = |(old, new): &(String, String)| format!("{} -> {}", show(old), show(new));

    match &status.branch {
        Some(branch) => println!("On branch {}", style(branch).cyan().bold()),
        None => {
            let head = workspace.repo.head()?;
            let place = head.map(|head| format!(" at {}", head.short()));
            println!("{}{}", style("HEAD detached").yellow(), place.unwrap_or_default());
        },
    }
    if let Some(kind) = status.operation {
        println!();
        println!("{} A {} is in progress.", style("!").yellow().bold(), kind.command());
        print_instructions(kind);
    }
    println!();

    let mut staged = Section::new(
        "Changes to be committed:",
        "(use \"dits restore --staged <file>...\" to unstage)",
    );
    for path in &status.staged_new {
        staged.add(style("new file").green(), show(path));
    }
    for path in &status.staged_modified {
        staged.add(style("modified").green(), show(path));
    }
    for path in &status.staged_deleted {
        staged.add(style("deleted").green(), show(path));
    }
    for paths in &status.staged_renamed {
        staged.add(style("renamed").green(), moved(paths));
    }
    for path in &status.staged_type_changed {
        staged.add(style("type changed").green(), show(path));
    }
    for path in &status.staged_mode_changed {
        staged.add(style("mode changed").green(), show(path));
    }
    staged.print();

    let mut conflicts = Section::new(
        "Unresolved conflicts:",
        "(use \"dits add <file>...\" to mark a file as resolved)",
    );
    for (path, kind) in &status.conflicts {
        conflicts.add(style(kind.describe()).red(), show(path));
    }
    conflicts.print();

    let mut unstaged = Section::new(
        "Changes not staged for commit:",
        "(use \"dits add <file>...\" to stage, or \"dits restore <file>...\" to discard)",
    );
    for path in &status.modified {
        unstaged.add(style("modified").red(), show(path));
    }
    for path in &status.deleted {
        unstaged.add(style("deleted").red(), show(path));
    }
    for paths in &status.unstaged_renamed {
        unstaged.add(style("renamed").red(), moved(paths));
    }
    unstaged.print();

    if !status.untracked.is_empty() {
        println!("Untracked files:");
        println!("  (use \"dits add <file>...\" to include in what will be committed)");
        println!();
        for path in &status.untracked {
            println!("        {}", style(show(path)).red());
        }
        println!();
    }
    if !status.leftovers.is_empty() {
        println!(
            "{} An interrupted command left {} partial file(s) behind. \"dits clean\" removes \
             them.",
            style("!").yellow().bold(),
            status.leftovers.len()
        );
        println!();
    }

    if !status.has_staged() && status.operation.is_none() {
        if !status.is_clean() {
            println!("no changes added to commit");
        } else if status.untracked.is_empty() {
            println!("nothing to commit, working tree clean");
        } else {
            println!(
                "nothing added to commit but untracked files present (use \"dits add\" to track)"
            );
        }
    }
    Ok(())
}

/// A heading with a list of files. Nothing is printed if there are none.
struct Section {
    title: &'static str,
    hint:  &'static str,
    lines: Vec<String>,
}

impl Section {
    fn new(title: &'static str, hint: &'static str) -> Self {
        Self { title, hint, lines: Vec::new() }
    }

    fn add(&mut self, kind: StyledObject<&str>, path: String) {
        self.lines.push(format!("        {kind}: {path}"));
    }

    fn print(&self) {
        if self.lines.is_empty() {
            return;
        }
        println!("{}", self.title);
        println!("  {}", self.hint);
        println!();
        for line in &self.lines {
            println!("{line}");
        }
        println!();
    }
}
