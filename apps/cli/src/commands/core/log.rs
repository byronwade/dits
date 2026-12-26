//! Show commit history.

use std::collections::HashMap;

use anyhow::Result;
use clap::Args;
use console::style;

use crate::{
    commands::workspace::Workspace,
    core::{Commit, Hash, Manifest, ManifestEntry},
    store::Repository,
    util::path_is_within,
};

/// Arguments of `dits log`.
#[derive(Args, Debug)]
pub struct LogArgs {
    /// Commit, branch, or tag to start from (default: HEAD)
    #[arg(conflicts_with = "all")]
    revision: Option<String>,
    /// Number of commits to show
    #[arg(short = 'n', long, default_value = "10")]
    limit:    usize,
    /// Show each commit on a single line
    #[arg(long)]
    oneline:  bool,
    /// Draw how branches split and join
    #[arg(long, conflicts_with = "paths")]
    graph:    bool,
    /// Start from all branches and tags
    #[arg(long)]
    all:      bool,
    /// Only show commits that change these files or folders
    #[arg(last = true)]
    paths:    Vec<String>,
}

/// Show commit history, newest first.
pub fn log(args: &LogArgs) -> Result<()> {
    let workspace = Workspace::open()?;
    let repo = &workspace.repo;
    let paths = workspace.paths(&args.paths)?;
    let names = names_by_commit(repo)?;
    let starts: Vec<Hash> = match &args.revision {
        Some(revision) => vec![repo.find_revision(revision)?],
        None if args.all => names.keys().copied().collect(),
        None => repo.head()?.into_iter().collect(),
    };

    let mut graph = args.graph.then(Graph::default);
    let mut trees = Trees { repo, recent: None };
    let mut shown = 0;
    for commit in repo.history(&starts)? {
        if shown == args.limit {
            break;
        }
        let commit = commit?;
        if !paths.is_empty() && !trees.changes_any(&commit, &paths)? {
            continue;
        }
        shown += 1;
        let names = match names.get(&commit.hash) {
            Some(names) => format!(" ({})", names.join(", ")),
            None => String::new(),
        };
        let lines = if args.oneline {
            vec![format!(
                "{}{names} {}",
                style(commit.hash.short()).yellow(),
                commit.message.lines().next().unwrap_or("")
            )]
        } else {
            describe(&commit, &names)
        };
        match &mut graph {
            Some(graph) => graph.print(&commit, &lines),
            None => lines.iter().for_each(|line| println!("{line}")),
        }
    }
    if shown == 0 {
        println!(
            "{}",
            if starts.is_empty() {
                "No commits yet"
            } else {
                "No matching commits"
            }
        );
    }
    Ok(())
}

fn describe(commit: &Commit, names: &str) -> Vec<String> {
    let mut lines = vec![format!(
        "{} {}{names}",
        style("commit").yellow(),
        style(commit.hash.to_hex()).yellow()
    )];
    let parents = commit.all_parents();
    if parents.len() > 1 {
        let parents: Vec<String> = parents.iter().map(Hash::short).collect();
        lines.push(format!("Merge:  {}", parents.join(" ")));
    }
    lines.push(format!("Author: {} <{}>", commit.author.name, commit.author.email));
    lines.push(format!("Date:   {}", commit.timestamp.format("%a %b %d %H:%M:%S %Y %z")));
    lines.push(String::new());
    lines.extend(commit.message.lines().map(|line| format!("    {line}")));
    lines.push(String::new());
    lines
}

/// The branches and tags that point at each commit, and `HEAD`.
fn names_by_commit(repo: &Repository) -> Result<HashMap<Hash, Vec<String>>> {
    let mut names: HashMap<Hash, Vec<String>> = HashMap::new();
    let current = repo.current_branch()?;
    if let Some(head) = repo.head()? {
        let name = match &current {
            Some(branch) => format!("{} -> {}", style("HEAD").cyan(), style(branch).green()),
            None => style("HEAD").red().bold().to_string(),
        };
        names.entry(head).or_default().push(name);
    }
    for branch in repo.list_branches()? {
        if Some(&branch) != current.as_ref() {
            if let Some(hash) = repo.refs().get_branch(&branch)? {
                names
                    .entry(hash)
                    .or_default()
                    .push(style(branch).green().to_string());
            }
        }
    }
    for tag in repo.refs().list_tags()? {
        if let Some(hash) = repo.refs().get_tag(&tag)? {
            names
                .entry(hash)
                .or_default()
                .push(format!("tag: {}", style(tag).yellow()));
        }
    }
    Ok(names)
}

/// Compares the trees of neighboring commits.
struct Trees<'a> {
    repo:   &'a Repository,
    /// The parent of the previous commit is usually the next commit.
    recent: Option<(Hash, Manifest)>,
}

impl Trees<'_> {
    /// Whether `commit` differs from each of its parents in one of `paths`.
    fn changes_any(&mut self, commit: &Commit, paths: &[String]) -> Result<bool> {
        let tree = match self.recent.take() {
            Some((hash, tree)) if hash == commit.manifest => tree,
            _ => self.repo.load_manifest(&commit.manifest)?,
        };
        let parents = commit.all_parents();
        if parents.is_empty() {
            return Ok(!selection(&tree, paths).is_empty());
        }
        for parent in parents {
            let parent = self.repo.load_commit(&parent)?.manifest;
            if parent == commit.manifest {
                self.recent = Some((parent, tree));
                return Ok(false);
            }
            let old = self.repo.load_manifest(&parent)?;
            let same = selection(&old, paths) == selection(&tree, paths);
            self.recent = Some((parent, old));
            if same {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The recorded versions of everything below `paths`.
fn selection<'a>(tree: &'a Manifest, paths: &[String]) -> Vec<(&'a str, Hash, bool)> {
    let describe = |entry: &'a ManifestEntry| {
        let executable = entry.mode == crate::core::FileMode::Executable;
        (entry.path.as_str(), entry.content_hash, executable)
    };
    tree.iter()
        .filter(|(path, _)| paths.iter().any(|scope| path_is_within(path, scope)))
        .map(|(_, entry)| describe(entry))
        .collect()
}

/// Draws one column for each line of history that is still open. A column waits
/// for the commit it leads to.
#[derive(Default)]
struct Graph {
    columns: Vec<Hash>,
}

/// The drawing next to one commit.
struct Rows {
    /// Columns that lead to the same commit join above it.
    joins:  Vec<String>,
    commit: String,
    /// Columns that a merge opens below it.
    forks:  Vec<String>,
    /// Next to every further line of text.
    text:   String,
}

impl Graph {
    fn advance(&mut self, hash: Hash, parents: &[Hash]) -> Rows {
        let position = match self.columns.iter().position(|column| *column == hash) {
            Some(position) => position,
            None => {
                self.columns.push(hash);
                self.columns.len() - 1
            },
        };

        let mut joins = Vec::new();
        while let Some(other) = self.columns[position + 1..]
            .iter()
            .rposition(|column| *column == hash)
        {
            let other = position + 1 + other;
            joins.push(format!(
                "{}|{}/{}",
                "| ".repeat(position),
                "_|".repeat(other - position - 1),
                " /".repeat(self.columns.len() - other - 1)
            ));
            self.columns.remove(other);
        }

        let columns = |marker: &str, count: usize| {
            let others = "| ".repeat(count - position - 1);
            format!("{}{marker}{others}", "| ".repeat(position))
        };
        let commit = columns("* ", self.columns.len());
        let mut forks = Vec::new();
        match parents.split_first() {
            None => {
                let text = columns("  ", self.columns.len());
                self.columns.remove(position);
                Rows { joins, commit, forks, text }
            },
            Some((first, others)) => {
                self.columns[position] = *first;
                for (added, parent) in others.iter().enumerate() {
                    let fork = position + added;
                    forks.push(format!(
                        "{}|\\{}",
                        "| ".repeat(fork),
                        " \\".repeat(self.columns.len() - fork - 1)
                    ));
                    self.columns.insert(fork + 1, *parent);
                }
                Rows { joins, commit, forks, text: "| ".repeat(self.columns.len()) }
            },
        }
    }

    fn print(&mut self, commit: &Commit, lines: &[String]) {
        let rows = self.advance(commit.hash, &commit.all_parents());
        for join in &rows.joins {
            println!("{}", style(join).yellow());
        }
        println!("{}{}", style(&rows.commit).yellow(), lines[0]);
        for fork in &rows.forks {
            println!("{}", style(fork).yellow());
        }
        for line in &lines[1..] {
            println!("{}{line}", style(&rows.text).yellow());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draw a history given as `(commit, parents)`, newest first.
    fn draw(history: &[(u8, &[u8])]) -> Vec<String> {
        let hash = |number: &u8| Hash::from_bytes([*number; 32]);
        let mut graph = Graph::default();
        let mut drawing = Vec::new();
        for (commit, parents) in history {
            let parents: Vec<Hash> = parents.iter().map(hash).collect();
            let rows = graph.advance(hash(commit), &parents);
            drawing.extend(rows.joins);
            drawing.push(format!("{}{commit}", rows.commit));
            drawing.extend(rows.forks);
        }
        assert!(graph.columns.is_empty());
        drawing
    }

    #[test]
    fn a_merge_is_drawn_as_a_branch() {
        assert_eq!(
            draw(&[(5, &[4, 3]), (4, &[2]), (3, &[2]), (2, &[1]), (1, &[])]),
            ["* 5", "|\\", "* | 4", "| * 3", "|/", "* 2", "* 1"]
        );
    }

    #[test]
    fn distant_columns_join() {
        assert_eq!(
            draw(&[(7, &[1]), (6, &[2]), (5, &[1]), (4, &[2]), (2, &[1]), (1, &[])]),
            [
                "* 7",
                "| * 6",
                "| | * 5",
                "| | | * 4",
                "| |_|/",
                "| * | 2",
                "| | |",
                "|_|/",
                "|/",
                "* 1"
            ]
            .iter()
            .filter(|row| **row != "| | |")
            .copied()
            .collect::<Vec<_>>()
        );
    }
}
