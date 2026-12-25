//! Pull one named branch, requiring a fast-forward.
use anyhow::{ensure, Result};

pub async fn pull(remote_name: Option<&str>, branch: Option<&str>, rebase: bool) -> Result<()> {
    ensure!(
        !rebase,
        "pull --rebase is unsupported. Use sync --into and inspect the received branch first"
    );
    super::sync::sync(remote_name.unwrap_or("origin"), branch, None, false, false, None, false)
        .await
}
