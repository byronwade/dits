//! A seekable, read-only localhost view over one pinned file. Never serve
//! directory listings, repository objects, other revisions or received code.

mod linear;

use std::{
    io::{self, Write},
    sync::Arc,
};

use anyhow::{Context, Result};
use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, Response, StatusCode},
    routing::get,
    Router,
};
use clap::Args;
use dits_core::y4m::Y4m;
use futures_util::stream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    commands::workspace::Workspace,
    core::{Hash, Hasher},
    store::{ContentMap, Repository},
};

#[derive(Debug, Args)]
pub struct ViewArgs {
    /// File in the selected revision
    file:        String,
    /// Source branch, commit or tag
    #[arg(short, long, default_value = "HEAD")]
    source:      String,
    /// Expose a window starting at this source byte as a separate resource
    #[arg(long, default_value_t = 0)]
    offset:      u64,
    /// Length of the exposed window (default through EOF)
    #[arg(long)]
    length:      Option<u64>,
    /// Wrap progressive raw frames as seekable YUV4MPEG2 (e.g. yuv422p or
    /// gray8)
    #[arg(long, requires_all=["width","height","fps"], value_name="LAYOUT")]
    y4m:         Option<String>,
    /// Reorder shared HEVC MP4 packets for forward playback. Derived bytes.
    #[arg(long,conflicts_with_all=["offset","length","y4m"])]
    linear_hevc: bool,
    /// Frame width in pixels
    #[arg(long, requires = "y4m")]
    width:       Option<u32>,
    /// Frame height in pixels
    #[arg(long, requires = "y4m")]
    height:      Option<u32>,
    /// Frame rate as NUM:DEN, e.g. 25:1 or 24000:1001
    #[arg(long, requires = "y4m")]
    fps:         Option<String>,
    /// Local TCP port. The default asks the OS for a free port
    #[arg(short, long, default_value_t = 0)]
    port:        u16,
}

enum Layout {
    Original,
    Y4m(Y4m),
    Linear(linear::Linear),
}

impl Layout {
    fn size(&self, size: u64) -> u64 {
        match self {
            Self::Original => size,
            Self::Y4m(y) => y.size(),
            Self::Linear(l) => l.layout.size(),
        }
    }
}

struct FileView {
    repo:     Arc<Repository>,
    map:      ContentMap,
    expected: Hash,
    base:     u64,
    size:     u64,
    kind:     &'static str,
    layout:   Layout,
    full:     bool,
    permits:  Arc<Semaphore>,
}

/// Inclusive HTTP ranges become a half-open interval. Serve one contiguous
/// range per request, including suffixes and end-of-file clamping.
fn interval(range: &str, size: u64) -> Option<(u64, u64)> {
    let (start, end) = range.strip_prefix("bytes=")?.split_once('-')?;
    let number = |text: &str| -> Option<u64> {
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    };
    if size == 0 {
        return None;
    }
    if start.is_empty() {
        let suffix = number(end)?;
        return (suffix > 0).then_some((size.saturating_sub(suffix), size));
    }
    let start = number(start)?;
    let end = if end.is_empty() {
        size
    } else {
        number(end)?.saturating_add(1).min(size)
    };
    (start < end).then_some((start, end))
}

fn content_type(path: &str) -> &'static str {
    match path
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "wav" => "audio/wav",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

struct Cursor {
    view:     Arc<FileView>,
    position: u64,
    end:      u64,
    digest:   Option<Hasher>,
    _permit:  OwnedSemaphorePermit,
}

impl Cursor {
    fn next(mut self) -> io::Result<(Vec<u8>, Self)> {
        let n = (self.end - self.position).min(1 << 20) as usize;
        let mut bytes = vec![0; n];
        let read = |at, dst: &mut [u8]| {
            if !dst.is_empty()
                && self
                    .view
                    .map
                    .read_at(self.view.repo.objects(), self.view.base + at, dst)
                    .map_err(io::Error::other)?
                    != dst.len()
            {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            Ok(())
        };
        if let Layout::Linear(linear) = &self.view.layout {
            let span = linear
                .layout
                .input(self.position, n)
                .map_err(io::Error::other)?;
            let mut raw = vec![0; (span.end - span.start) as usize];
            read(span.start, &mut raw)?;
            if let Some(digest) = &mut self.digest {
                if self.position == 0 {
                    digest.update(&linear.leading);
                }
                digest.update(&raw);
                if self.position + n as u64 == self.end {
                    digest.update(&linear.trailing);
                }
            }
            linear
                .layout
                .fill(self.position, &raw, &mut bytes)
                .map_err(io::Error::other)?;
        } else if let Layout::Y4m(layout) = &self.view.layout {
            let span = layout.input(self.position, n).map_err(io::Error::other)?;
            let mut raw = vec![0; (span.end - span.start) as usize];
            read(span.start, &mut raw)?;
            if let Some(digest) = &mut self.digest {
                digest.update(&raw);
            }
            layout
                .fill(self.position, &raw, &mut bytes)
                .map_err(io::Error::other)?;
        } else {
            read(self.position, &mut bytes)?;
            if let Some(digest) = &mut self.digest {
                digest.update(&bytes);
            }
        }
        self.position += n as u64;
        if self.position == self.end
            && self
                .digest
                .take()
                .is_some_and(|d| d.finalize() != self.view.expected)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "recorded content digest mismatch",
            ));
        }
        Ok((bytes, self))
    }
}

async fn get_file(
    State(view): State<Arc<FileView>>,
    headers: HeaderMap,
) -> Result<Response<Body>, StatusCode> {
    let size = view.size;
    let full = view.full;
    let tag = if let Layout::Linear(_) = &view.layout {
        format!("\"{}-linear-hevc-v1-{size}\"", view.expected)
    } else if let Layout::Y4m(layout) = &view.layout {
        format!(
            "\"{}-{}-{}-y4m-{}\"",
            view.expected,
            view.base,
            size,
            Hasher::hash(layout.header())
        )
    } else if full {
        format!("\"{}\"", view.expected)
    } else {
        format!("\"{}-{}-{}\"", view.expected, view.base, size)
    };
    let mut response = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &tag)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::CONTENT_TYPE, view.kind)
        .header("X-Content-Type-Options", "nosniff")
        .header("Cross-Origin-Resource-Policy", "same-origin");
    let selected = headers.get(header::RANGE).filter(|_| {
        headers
            .get(header::IF_RANGE)
            .is_none_or(|h| h.as_bytes() == tag.as_bytes())
    });
    let (position, end) = if let Some(value) = selected {
        let range = value
            .to_str()
            .ok()
            .and_then(|value| interval(value, size))
            .filter(|_| headers.get_all(header::RANGE).iter().count() == 1);
        let Some((a, b)) = range else {
            return response
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR);
        };
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{}/{size}", b - 1));
        (a, b)
    } else {
        (0, size)
    };
    let permit = view
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let cursor = Cursor {
        view,
        position,
        end,
        digest: (full && position == 0 && end == size).then(Hasher::new),
        _permit: permit,
    };
    let stream = stream::try_unfold(cursor, |cursor| async move {
        if cursor.position == cursor.end {
            return Ok::<_, io::Error>(None);
        }
        let item = tokio::task::spawn_blocking(move || cursor.next())
            .await
            .map_err(io::Error::other)??;
        Ok(Some(item))
    });
    response
        .header(header::CONTENT_LENGTH, end - position)
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub async fn view(args: ViewArgs) -> Result<()> {
    let workspace = Workspace::open_read_only()?;
    let path = workspace.path(&args.file)?;
    let repo = workspace.repo;
    let commit = repo.find_revision(&args.source)?;
    let entry = repo
        .manifest_of(&commit)?
        .remove(&path)
        .context("file not found in selected revision")?;
    let window = args
        .length
        .unwrap_or_else(|| entry.size.saturating_sub(args.offset));
    let layout = match &args.y4m {
        Some(name) => {
            let (n, d) = args
                .fps
                .as_deref()
                .and_then(|s| s.split_once(':'))
                .context("Y4M requires --fps NUM:DEN")?;
            Layout::Y4m(
                Y4m::new(
                    name,
                    args.width.context("missing --width")?,
                    args.height.context("missing --height")?,
                    (n.parse()?, d.parse()?),
                    window,
                )
                .map_err(anyhow::Error::msg)?,
            )
        },
        None if args.linear_hevc => Layout::Linear(linear::Linear::new(&repo, &entry)?),
        None => Layout::Original,
    };
    let delivered = layout.size(window);
    let (socket, router, url) =
        bind_view(Arc::new(repo), &entry, args.port, args.offset, args.length, layout).await?;
    println!("{url}");
    io::stdout().flush()?;
    eprintln!(
        "Read-only view of {commit}, {} bytes. Keep this URL private. Stop with Ctrl+C.",
        delivered
    );
    axum::serve(socket, router).await?;
    Ok(())
}

/// Serve just this pinned record at a fresh unguessable loopback URL.
pub(super) async fn bind(
    repo: Arc<Repository>,
    entry: &crate::core::ManifestEntry,
    port: u16,
    base: u64,
    length: Option<u64>,
) -> Result<(tokio::net::TcpListener, Router, String)> {
    bind_view(repo, entry, port, base, length, Layout::Original).await
}

async fn bind_view(
    repo: Arc<Repository>,
    entry: &crate::core::ManifestEntry,
    port: u16,
    base: u64,
    length: Option<u64>,
    layout: Layout,
) -> Result<(tokio::net::TcpListener, Router, String)> {
    let path = &entry.path;
    let map = repo.content_map(entry)?;
    let remaining = map
        .size()
        .checked_sub(base)
        .context("window starts past end of file")?;
    let size = length.unwrap_or(remaining);
    anyhow::ensure!(size <= remaining && (size != 0 || map.size() == 0), "invalid window length");
    if map.size() == 0 && entry.content_hash != Hasher::hash(&[]) {
        anyhow::bail!("invalid empty file");
    }
    let y4m = matches!(&layout, Layout::Y4m(_));
    let linear = matches!(&layout, Layout::Linear(_));
    let full = size == map.size();
    let view = Arc::new(FileView {
        repo,
        map,
        expected: entry.content_hash,
        base,
        size: layout.size(size),
        full,
        layout,
        kind: if y4m {
            "video/x-yuv4mpeg"
        } else if linear {
            "video/mp4"
        } else {
            content_type(path)
        },
        permits: Arc::new(Semaphore::new(8)),
    });
    // A new unguessable path per invocation. Only a safe extension is echoed
    // in the URL so readers can determine the format without leaking names.
    let extension = path
        .rsplit_once('.')
        .map(|(_, suffix)| suffix)
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 12 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .unwrap_or("bin");
    let extension = if y4m {
        "y4m"
    } else if linear {
        "mp4"
    } else {
        extension
    };
    let route = format!("/{}/media.{extension}", uuid::Uuid::new_v4().simple());
    let router = Router::new().route(&route, get(get_file)).with_state(view);
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let url = format!("http://{}{}", socket.local_addr()?, route);
    Ok((socket, router, url))
}

#[cfg(test)]
mod tests {
    use super::interval;

    #[test]
    fn valid_http_ranges_include_suffixes_and_large_offsets() {
        let size = 1_000_000_000_000;
        assert_eq!(interval("bytes=0-0", size), Some((0, 1)));
        assert_eq!(interval("bytes=999999999990-", size), Some((size - 10, size)));
        assert_eq!(interval("bytes=-17", size), Some((size - 17, size)));
        assert_eq!(interval("bytes=-17", 8), Some((0, 8)));
        assert_eq!(interval("bytes=5-18446744073709551615", 8), Some((5, 8)));
        for bad in [
            "bytes=109-",
            "bytes=-0",
            "bytes=-",
            "bytes=4-3",
            "bytes=1-2,4-5",
            "bytes=+1-",
            "bytes=a-",
            "items=1-2",
        ] {
            assert_eq!(interval(bad, 100), None);
        }
        assert_eq!(interval("bytes=0-", 0), None);
    }
}
