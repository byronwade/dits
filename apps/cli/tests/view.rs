//! Exercise the public localhost reader against a recorded edit.
use std::{
    fs,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};

use dits::store::Repository;
use dits_core::recipe::{Edit, Transform};
use reqwest::{header, StatusCode};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn reads_only_the_pinned_revision_and_validates_ranges_and_etags() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = Repository::init(root).unwrap();
    let file = "camera.raw";
    let master = (0..4096u32).map(|n| (n % 256) as u8).collect::<Vec<_>>();
    fs::write(root.join(file), &master).unwrap();
    repo.add(file).unwrap();
    let base = repo.commit("master").unwrap();
    let mut edit = Edit::source(base.manifest, file.into(), master.len() as u64);
    edit.transform = Transform::Add { delta: 8, period: 4, active: 3 };
    let (_, entry) = repo.commit_edit(base.hash, "grade", edit, "look").unwrap();
    let expected = master
        .iter()
        .enumerate()
        .map(|(i, b)| if i % 4 == 3 { *b } else { b.saturating_add(8) })
        .collect::<Vec<_>>();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_dits"))
            .current_dir(root)
            .args(["view", file, "-s", "grade"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pipe = server.0.stdout.take().unwrap();
    let output = tokio::task::spawn_blocking(move || BufReader::new(pipe).lines().next());
    let url = tokio::time::timeout(Duration::from_secs(12), output)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(url.starts_with("http://127.0.0.1:"));
    assert!(!url.contains("camera"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let resp = client.head(&url).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "4096");
    assert_eq!(resp.headers()[header::ACCEPT_RANGES], "bytes");
    let tag = format!("\"{}\"", entry.content_hash);
    assert_eq!(resp.headers()[header::ETAG], tag);
    assert!(resp.bytes().await.unwrap().is_empty());
    let resp = client
        .get(&url)
        .header(header::RANGE, "bytes=7-15")
        .header(header::IF_RANGE, tag)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 7-15/4096");
    assert_eq!(resp.bytes().await.unwrap()[..], expected[7..16]);
    let resp = client
        .get(&url)
        .header(header::RANGE, "bytes=4096-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes */4096");
    let resp = client
        .get(&url)
        .header(header::RANGE, "bytes=-9")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.bytes().await.unwrap()[..], expected[4087..]);
    let resp = client
        .get(&url)
        .header(header::RANGE, "bytes=-9")
        .header(header::IF_RANGE, "\"stale\"")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.bytes().await.unwrap()[..], expected);
    let other = reqwest::Url::parse(&url)
        .unwrap()
        .join("/.dits/HEAD")
        .unwrap();
    assert_eq!(client.get(other).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    assert_eq!(fs::read(root.join(file)).unwrap(), master);
}

#[tokio::test]
async fn bounded_views_hide_both_sides_and_report_eof_at_the_requested_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let repo = Repository::init(root).unwrap();
    fs::write(root.join("camera.raw"), b"prefixactual framesuffix").unwrap();
    repo.add("camera.raw").unwrap();
    repo.commit("base").unwrap();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_dits"))
            .current_dir(root)
            .args(["view", "camera.raw", "--offset", "6", "--length", "12"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pipe = server.0.stdout.take().unwrap();
    let url = tokio::time::timeout(
        Duration::from_secs(12),
        tokio::task::spawn_blocking(move || BufReader::new(pipe).lines().next()),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap()
    .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let resp = client.get(&url).send().await.unwrap();
    assert_eq!(resp.headers()[header::CONTENT_LENGTH], "12");
    assert!(resp.headers()[header::ETAG]
        .to_str()
        .unwrap()
        .ends_with("-6-12\""));
    assert_eq!(&resp.bytes().await.unwrap()[..], b"actual frame");
    let resp = client
        .get(&url)
        .header(header::RANGE, "bytes=7-196")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes 7-11/12");
    assert_eq!(&resp.bytes().await.unwrap()[..], b"frame");
    let resp = client
        .get(&url)
        .header(header::RANGE, "bytes=12-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(resp.headers()[header::CONTENT_RANGE], "bytes */12");
    for (offset, length) in [("100", "1"), ("1", "0"), ("17", "18446744073709551615")] {
        assert_cmd::Command::cargo_bin("dits")
            .unwrap()
            .current_dir(root)
            .args(["view", "camera.raw", "--offset", offset, "--length", length])
            .timeout(Duration::from_secs(10))
            .assert()
            .failure();
    }
}

#[tokio::test]
async fn virtual_y4m_is_seekable_and_hashes_only_the_underlying_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = Repository::init(root).unwrap();
    let file = "sensor.raw";
    let master = (0..(2 * 1024 * 1024))
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    fs::write(root.join(file), &master).unwrap();
    repo.add(file).unwrap();
    repo.commit("uncompressed").unwrap();
    let args =
        ["view", file, "--y4m", "gray8", "--width", "1024", "--height", "16", "--fps", "25:1"];
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_dits"))
            .current_dir(root)
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pipe = server.0.stdout.take().unwrap();
    let url = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::task::spawn_blocking(move || BufReader::new(pipe).lines().next()),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(url.ends_with(".y4m"));
    let mut expected = b"YUV4MPEG2 W1024 H16 F25:1 Ip A1:1 Cmono\n".to_vec();
    for frame in master.as_chunks::<16384>().0 {
        expected.extend(b"FRAME\n");
        expected.extend(frame);
    }
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(&url)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert!(response.headers()[header::ETAG]
        .to_str()
        .unwrap()
        .contains("-y4m-"));
    assert!(response.bytes().await.unwrap().as_ref() == expected.as_slice());
    for start in [0, 19, 39, 42, 43, 16427, 1_048_572, expected.len() - 19] {
        let res = client
            .get(&url)
            .header(header::RANGE, format!("bytes={start}-{}", start + 18))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(res.bytes().await.unwrap().as_ref(), &expected[start..][..19]);
    }
    let invalid = Command::new(env!("CARGO_BIN_EXE_dits"))
        .current_dir(root)
        .args(args)
        .args(["--length", "300"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(!root.join("sensor.y4m").exists());
}
