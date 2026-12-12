//! The pinned engine, downloaded and unpacked for real.
//!
//! Opt-in, because it fetches the genuine llama.cpp release asset from GitHub:
//! set `HERMES_TEST_ENGINE_DOWNLOAD=1`. Unset, it skips, so a clean checkout
//! and the offline gate (`scripts/check.sh`) are unaffected.
//!
//! It drives `RuntimeInstaller::ensure`, the path `hermes serve` takes: the
//! asset is downloaded, checked against the digest pinned in the manifest,
//! unpacked, and the server executable must then be where the supervisor
//! looks for it and must run. On Windows the asset is a zip, which is what
//! proves the `zip` crate against a real archive rather than a fixture.

use std::path::PathBuf;
use std::process::Command;

use lightweight_backend_llamacpp::acquire::RuntimeInstaller;
use lightweight_backend_llamacpp::manifest;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ENABLE_ENV: &str = "HERMES_TEST_ENGINE_DOWNLOAD";

#[tokio::test(flavor = "multi_thread")]
async fn the_pinned_engine_downloads_verifies_unpacks_and_runs() {
    if std::env::var_os(ENABLE_ENV).is_none() {
        eprintln!("skipped: set {ENABLE_ENV}=1 to download the pinned engine");
        return;
    }
    let _ = rustls::crypto::ring::default_provider().install_default();

    let root: PathBuf =
        std::env::temp_dir().join(format!("hermes-engine-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");

    let installer = RuntimeInstaller::new(&root).expect("installer");
    let artifact = installer
        .artifact()
        .expect("a pinned engine for this platform");
    eprintln!("asset: {} (sha256 {})", artifact.asset, artifact.sha256);
    assert!(!installer.is_installed(), "a fresh root has no engine");

    let (progress, mut stages) = mpsc::channel(256);
    let drain = tokio::spawn(async move { while stages.recv().await.is_some() {} });
    let server = installer
        .ensure(&progress, &CancellationToken::new())
        .await
        .expect("the pinned engine downloads, verifies and unpacks");
    drop(progress);
    let _ = drain.await;

    assert!(server.is_file(), "no server at {}", server.display());
    assert!(
        server.ends_with(manifest::server_executable()),
        "{}",
        server.display()
    );
    assert!(
        !root.join(artifact.asset).exists(),
        "the archive is removed once unpacked"
    );
    let unpacked = walk(&root);
    eprintln!("unpacked {} files", unpacked.len());
    assert!(unpacked.len() > 1, "only {unpacked:?}");
    for path in &unpacked {
        assert!(
            path.starts_with(&root),
            "{} escaped the root",
            path.display()
        );
    }

    // It runs: the binary and the libraries beside it came out whole.
    let output = Command::new(&server)
        .arg("--version")
        .output()
        .expect("the server starts");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!("{}", text.trim());
    assert!(output.status.success(), "--version failed: {text}");
    assert!(text.contains("version"), "{text}");

    // A second call is the common case: already installed, nothing fetched.
    let (progress, _stages) = mpsc::channel(8);
    let again = installer
        .ensure(&progress, &CancellationToken::new())
        .await
        .expect("already installed");
    assert_eq!(again, server);

    let _ = std::fs::remove_dir_all(&root);
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}
