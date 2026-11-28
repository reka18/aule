//! Installing runner releases from a mock download server.

use std::collections::BTreeMap;
use std::io::Write;

use aule::github::RunnerRelease;
use aule::runner::dist::{Error, Store};
use sha2::{Digest, Sha256};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PLATFORM: &str = "linux-x64";

/// A gzipped tarball holding `files` (path, contents, mode).
fn tarball(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    {
        let mut b = tar::Builder::new(&mut gz);
        for (p, data, mode) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            b.append_data(&mut h, p, *data).unwrap();
        }
        b.finish().unwrap();
    }
    gz.finish().unwrap()
}

fn runner_tarball() -> Vec<u8> {
    tarball(&[
        ("run.sh", b"#!/bin/bash\necho fake runner\n", 0o755),
        ("bin/Runner.Listener", b"\x7fELF fake", 0o755),
        ("config.sh", b"#!/bin/bash\n", 0o755),
    ])
}

fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn release(version: &str, checksum: Option<String>) -> RunnerRelease {
    let mut sha256 = BTreeMap::new();
    if let Some(c) = checksum {
        sha256.insert(PLATFORM.to_owned(), c);
    }
    RunnerRelease {
        version: version.to_owned(),
        sha256,
    }
}

async fn serve(server: &MockServer, version: &str, body: Vec<u8>, times: u64) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/v{version}/actions-runner-{PLATFORM}-{version}.tar.gz"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
        .expect(times)
        .mount(server)
        .await;
}

#[tokio::test]
async fn installs_a_verified_release_once() {
    let server = MockServer::start().await;
    let body = runner_tarball();
    serve(&server, "2.338.2", body.clone(), 1).await; // a second ensure must not download
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(dir.path().join("runner"), PLATFORM, &server.uri());
    let rel = release("2.338.2", Some(sha(&body)));

    let a = store.ensure(&rel).await.unwrap();
    assert_eq!(a.version, "2.338.2");
    assert!(a.run_script().is_file());
    assert!(a.dir.join("bin/Runner.Listener").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(a.run_script())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "run.sh lost its execute bits");
    }
    let b = store.ensure(&rel).await.unwrap();
    assert_eq!(a, b);
    assert_eq!(store.installed().unwrap(), vec![a]);
    // Nothing left in staging, and no tarball left behind.
    let names: Vec<_> = std::fs::read_dir(store.root())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["2.338.2"]);
}

#[tokio::test]
async fn rejects_a_checksum_mismatch_and_installs_nothing() {
    let server = MockServer::start().await;
    serve(&server, "2.338.2", runner_tarball(), 1).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(dir.path(), PLATFORM, &server.uri());
    let err = store
        .ensure(&release("2.338.2", Some("0".repeat(64))))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::ChecksumMismatch { .. }), "{err}");
    assert!(store.get("2.338.2").is_none());
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "staging not cleaned up"
    );
}

#[tokio::test]
async fn refuses_a_release_without_a_published_checksum() {
    let server = MockServer::start().await;
    serve(&server, "2.338.2", runner_tarball(), 0).await; // never downloaded
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(dir.path(), PLATFORM, &server.uri());
    let err = store.ensure(&release("2.338.2", None)).await.unwrap_err();
    assert!(matches!(err, Error::NoChecksum { .. }), "{err}");
}

#[tokio::test]
async fn rejects_an_archive_that_is_not_a_runner() {
    let server = MockServer::start().await;
    let body = tarball(&[("README", b"hello", 0o644)]);
    serve(&server, "2.338.2", body.clone(), 1).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(dir.path(), PLATFORM, &server.uri());
    let err = store
        .ensure(&release("2.338.2", Some(sha(&body))))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::BadArchive { reason, .. } if reason.contains("run.sh")),
        "{err}"
    );
    assert!(store.get("2.338.2").is_none());
}

#[tokio::test]
async fn an_entry_escaping_the_install_dir_is_not_written_outside_it() {
    // tar::Builder refuses `..`, so write the hostile header by hand.
    let mut raw = Vec::new();
    {
        let mut b = tar::Builder::new(&mut raw);
        for (p, data) in [
            ("run.sh", &b"#!/bin/sh\n"[..]),
            ("bin/Runner.Listener", b"x"),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, p, data).unwrap();
        }
        let evil = b"owned";
        let mut h = tar::Header::new_old();
        h.as_old_mut().name[..10].copy_from_slice(b"../escaped");
        h.set_size(evil.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        b.append(&h, &evil[..]).unwrap();
        b.finish().unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&raw).unwrap();
    let body = gz.finish().unwrap();

    let server = MockServer::start().await;
    serve(&server, "2.338.2", body.clone(), 1).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("runner");
    let store = Store::with(&root, PLATFORM, &server.uri());
    // tar skips the escaping entry and installs the rest.
    let installed = store
        .ensure(&release("2.338.2", Some(sha(&body))))
        .await
        .unwrap();
    assert!(installed.run_script().is_file());

    // Nothing may appear outside the version directory.
    for p in [dir.path().join("escaped"), root.join("escaped")] {
        assert!(
            !p.exists(),
            "archive wrote outside its directory: {}",
            p.display()
        );
    }
}

#[tokio::test]
async fn prune_keeps_the_newest_and_versions_in_use() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(dir.path(), PLATFORM, &server.uri());
    for v in ["2.336.0", "2.337.1", "2.338.2", "2.99.0"] {
        let body = runner_tarball();
        serve(&server, v, body.clone(), 1).await;
        store.ensure(&release(v, Some(sha(&body)))).await.unwrap();
    }
    std::fs::create_dir(dir.path().join(".staging-1-0")).unwrap(); // abandoned
    let removed = store.prune(1, &["2.337.1"]).unwrap();
    assert_eq!(removed, ["2.99.0", "2.336.0"]);
    let left: Vec<_> = store
        .installed()
        .unwrap()
        .into_iter()
        .map(|i| i.version)
        .collect();
    assert_eq!(left, ["2.337.1", "2.338.2"]);
    assert!(!dir.path().join(".staging-1-0").exists());
}

#[tokio::test]
async fn ignores_a_half_finished_install() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("2.338.2/bin")).unwrap();
    std::fs::write(dir.path().join("2.338.2/run.sh"), "x").unwrap(); // no .aule-verified
    let store = Store::with(dir.path(), PLATFORM, "http://unused");
    assert!(store.get("2.338.2").is_none());
    assert_eq!(
        store.installed().unwrap(),
        [] as [aule::runner::dist::Installed; 0]
    );
}

#[tokio::test]
async fn prune_never_removes_an_install_still_in_progress() {
    // Regression: two slots installing at once; the first to finish pruned
    // the other's staging directory mid-extract ("missing run.sh").
    let server = MockServer::start().await;
    let (fast, slow) = (runner_tarball(), runner_tarball());
    serve(&server, "2.338.2", fast.clone(), 1).await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/v2.339.0/actions-runner-{PLATFORM}-2.339.0.tar.gz"
        )))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(slow.clone())
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::with(dir.path(), PLATFORM, &server.uri());

    let slow_install = tokio::spawn({
        let store = store.clone();
        let rel = release("2.339.0", Some(sha(&slow)));
        async move { store.ensure(&rel).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await; // slow one is staging now
    store
        .ensure(&release("2.338.2", Some(sha(&fast))))
        .await
        .unwrap();
    store.prune(1, &[]).unwrap();

    let installed = slow_install
        .await
        .unwrap()
        .expect("in-progress install was pruned");
    assert_eq!(installed.version, "2.339.0");
    assert!(installed.run_script().is_file());
}
