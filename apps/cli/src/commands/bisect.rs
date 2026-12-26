//! Find the first affected revision along the first-parent history.
//! Virtual searches let reviewers inspect a frame with "cat" or "view"
//! without a checkout of the whole movie.

use anyhow::{ensure, Context, Result};

use super::workspace::Workspace;
use crate::store::BisectStatus;

fn describe(status: BisectStatus) {
    if let Some(hash) = status.result() {
        println!("{hash} is the first bad commit on the first-parent path.");
        println!("Run 'dits bisect reset' to finish.");
    } else if let Some(next) = status.next {
        let steps = usize::BITS - (status.candidates - 1).leading_zeros();
        println!("{} candidates remain. At most {steps} more tests.", status.candidates);
        println!("Test {next}");
        if status.no_checkout {
            println!(
                "Use 'dits bisect current' as the source revision for 'dits cat' or 'dits view'."
            );
        }
        println!("Then run 'dits bisect good' or 'dits bisect bad'.");
    } else if status.good.is_some() {
        println!("Mark a failing revision with 'dits bisect bad <commit>'.");
    } else if status.bad.is_some() {
        println!("Mark an earlier working revision with 'dits bisect good <commit>'.");
    } else {
        println!(
            "Mark both endpoints with 'dits bisect bad <commit>' and 'dits bisect good <commit>'."
        );
    }
}

pub fn bisect(action: Option<&str>, commit: Option<&str>, no_checkout: bool) -> Result<()> {
    let action = action.unwrap_or("status");
    ensure!(!no_checkout || action == "start", "use --no-checkout with 'bisect start'");
    ensure!(
        commit.is_none() || matches!(action, "good" | "bad"),
        "only good and bad take a revision"
    );
    let work = if matches!(action, "status" | "current") {
        Workspace::open_read_only()?
    } else {
        Workspace::open()?
    };
    let repo = &work.repo;
    match action {
        "start" => {
            repo.bisect_start(no_checkout)?;
            println!("Bisect session started on the first-parent path.");
            if no_checkout {
                println!("No files will be checked out.");
            }
            describe(repo.bisect_status()?.context("missing new session")?);
        },
        "good" | "bad" => describe(repo.bisect_mark(action == "good", commit)?),
        "status" => match repo.bisect_status()? {
            Some(status) => describe(status),
            None => println!("No bisect session in progress."),
        },
        "current" => {
            let status = repo.bisect_status()?.context("no bisect session")?;
            let revision = status
                .next
                .or_else(|| status.result())
                .context("mark a good and a bad revision first")?;
            println!("{revision}");
        },
        "resume" => describe(repo.bisect_resume()?),
        "reset" => match repo.bisect_reset()? {
            Some(hash) => println!("Bisect ended at {hash}."),
            None => println!("No bisect session in progress. Working files are unchanged."),
        },
        _ => anyhow::bail!("expected start, good, bad, current, status, resume or reset"),
    }
    Ok(())
}
