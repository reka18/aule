//! Installed `actions/runner` versions (SPEC §5.6).
//!
//! Layout under the store root (`{state_dir}/runner`):
//!
//! ```text
//! 2.338.2/              one complete, verified install per version
//!   .aule-verified      marker: written last, so a partial install never counts
//!   run.sh  bin/  externals/ …
//! .staging-<pid>-<n>/   in-progress download + extraction, renamed into place
//! ```
//!
//! JIT runners can't self-update, and GitHub refuses deprecated versions
//! (Q7), so aulë fetches new releases itself. A version is installed once,
//! only after its tarball matches the SHA-256 published in the release notes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::github::{DOWNLOAD_BASE, RunnerRelease};

const VERIFIED: &str = ".aule-verified";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("this platform ({os}/{arch}) has no actions/runner build")]
    UnsupportedPlatform {
        os: &'static str,
        arch: &'static str,
    },
    #[error(
        "release {version} publishes no checksum for {platform}; refusing to install it unverified"
    )]
    NoChecksum { version: String, platform: String },
    #[error("checksum mismatch for {asset}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        asset: String,
        expected: String,
        actual: String,
    },
    #[error("download of {url} failed: {reason}")]
    Download { url: String, reason: String },
    #[error("{asset} doesn't look like a runner release: {reason}")]
    BadArchive { asset: String, reason: String },
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_owned(),
        source,
    }
}

/// The `actions/runner` platform name for the machine aulë is built for.
pub fn current_platform() -> Result<&'static str, Error> {
    platform_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// Maps Rust's OS and arch names to runner release names.
pub fn platform_for(os: &'static str, arch: &'static str) -> Result<&'static str, Error> {
    Ok(match (os, arch) {
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "aarch64") => "osx-arm64",
        ("macos", "x86_64") => "osx-x64",
        _ => return Err(Error::UnsupportedPlatform { os, arch }),
    })
}

/// A directory of verified runner installs.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    platform: String,
    download_base: String,
    http: reqwest::Client,
}

/// One installed, verified runner version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub version: String,
    pub dir: PathBuf,
}

impl Installed {
    /// The script a slot runs: `run.sh --jitconfig <cfg>`.
    #[must_use]
    pub fn run_script(&self) -> PathBuf {
        self.dir.join("run.sh")
    }
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, Error> {
        Ok(Self::with(root, current_platform()?, DOWNLOAD_BASE))
    }

    /// A store for another platform or download mirror (used by tests).
    ///
    /// # Panics
    ///
    /// If the TLS backend can't initialise, which a static config never triggers.
    #[must_use]
    pub fn with(root: impl Into<PathBuf>, platform: &str, download_base: &str) -> Self {
        // No GitHub token here: release assets are public, and the download
        // redirects to object storage, which must never see a credential.
        let http = reqwest::Client::builder()
            .user_agent(concat!("aule/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("static reqwest config");
        Store {
            root: root.into(),
            platform: platform.to_owned(),
            download_base: download_base.to_owned(),
            http,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The install for `version`, if it's present and was fully verified.
    #[must_use]
    pub fn get(&self, version: &str) -> Option<Installed> {
        let dir = self.root.join(version);
        dir.join(VERIFIED).is_file().then(|| Installed {
            version: version.to_owned(),
            dir,
        })
    }

    /// Every verified install, oldest version first.
    pub fn installed(&self) -> Result<Vec<Installed>, Error> {
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&self.root) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(io(&self.root)(e)),
        };
        for entry in entries {
            let entry = entry.map_err(io(&self.root))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.')
                && let Some(i) = self.get(&name)
            {
                out.push(i);
            }
        }
        out.sort_by_key(|a| version_key(&a.version));
        Ok(out)
    }

    /// Installs `release` if it isn't already. Idempotent; safe to call each
    /// time a slot prepares. Concurrent calls for the same version both
    /// succeed: one install wins the rename, the other is discarded.
    pub async fn ensure(&self, release: &RunnerRelease) -> Result<Installed, Error> {
        if let Some(i) = self.get(&release.version) {
            return Ok(i);
        }
        let asset = release.asset_name(&self.platform);
        let expected =
            release
                .sha256
                .get(&self.platform)
                .cloned()
                .ok_or_else(|| Error::NoChecksum {
                    version: release.version.clone(),
                    platform: self.platform.clone(),
                })?;

        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(io(&self.root))?;
        let staging = self.root.join(staging_name());
        tokio::fs::create_dir(&staging)
            .await
            .map_err(io(&staging))?;
        let result = self
            .install_into(release, &asset, &expected, &staging)
            .await;
        if result.is_err() {
            let _ = tokio::fs::remove_dir_all(&staging).await;
        }
        result
    }

    async fn install_into(
        &self,
        release: &RunnerRelease,
        asset: &str,
        expected: &str,
        staging: &Path,
    ) -> Result<Installed, Error> {
        let tarball = staging.join(asset);
        let actual = self
            .download(
                &release.download_url_from(&self.download_base, &self.platform),
                &tarball,
            )
            .await?;
        if actual != expected {
            return Err(Error::ChecksumMismatch {
                asset: asset.to_owned(),
                expected: expected.to_owned(),
                actual,
            });
        }

        let tree = staging.join("tree");
        let (tb, tr, name) = (tarball.clone(), tree.clone(), asset.to_owned());
        tokio::task::spawn_blocking(move || extract(&tb, &tr, &name))
            .await
            .map_err(|e| Error::BadArchive {
                asset: asset.to_owned(),
                reason: e.to_string(),
            })??;
        tokio::fs::remove_file(&tarball)
            .await
            .map_err(io(&tarball))?;
        for required in ["run.sh", "bin/Runner.Listener"] {
            if !tree.join(required).is_file() {
                return Err(Error::BadArchive {
                    asset: asset.to_owned(),
                    reason: format!("missing {required}"),
                });
            }
        }
        let marker = tree.join(VERIFIED);
        tokio::fs::write(&marker, format!("{actual}  {asset}\n"))
            .await
            .map_err(io(&marker))?;

        let dest = self.root.join(&release.version);
        match tokio::fs::rename(&tree, &dest).await {
            Ok(()) => {}
            // Another install of the same version finished first.
            Err(_) if self.get(&release.version).is_some() => {}
            Err(e) => return Err(io(&dest)(e)),
        }
        let _ = tokio::fs::remove_dir_all(staging).await;
        self.get(&release.version).ok_or_else(|| Error::BadArchive {
            asset: asset.to_owned(),
            reason: "install vanished after rename".into(),
        })
    }

    /// Streams `url` to `dest`, returning the lowercase hex SHA-256.
    async fn download(&self, url: &str, dest: &Path) -> Result<String, Error> {
        let fail = |reason: String| Error::Download {
            url: url.to_owned(),
            reason,
        };
        let mut resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| fail(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(fail(format!("HTTP {}", resp.status())));
        }
        let mut file = tokio::fs::File::create(dest).await.map_err(io(dest))?;
        let mut hasher = Sha256::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| fail(e.to_string()))? {
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(io(dest))?;
        }
        file.flush().await.map_err(io(dest))?;
        Ok(format!("{:x}", hasher.finalize()))
    }

    /// Deletes verified installs other than the newest `keep` and any in
    /// `in_use`, plus staging directories abandoned by earlier processes.
    /// This process's own staging directories may be installs in progress
    /// (another slot's `ensure`), so they're never touched. Returns the
    /// versions it removed.
    pub fn prune(&self, keep: usize, in_use: &[&str]) -> Result<Vec<String>, Error> {
        let installed = self.installed()?;
        let cutoff = installed.len().saturating_sub(keep);
        let mut removed = Vec::new();
        for i in &installed[..cutoff] {
            if !in_use.contains(&i.version.as_str()) {
                std::fs::remove_dir_all(&i.dir).map_err(io(&i.dir))?;
                removed.push(i.version.clone());
            }
        }
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for e in entries.flatten() {
                if is_abandoned_staging(&e.file_name().to_string_lossy()) {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        Ok(removed)
    }
}

/// Unpacks a `.tar.gz` into `dest`. `tar::Archive::unpack` refuses entries
/// that would land outside `dest` (`..` or absolute paths).
fn extract(tarball: &Path, dest: &Path, asset: &str) -> Result<(), Error> {
    let file = std::fs::File::open(tarball).map_err(io(tarball))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    archive.set_preserve_permissions(false); // keep the mode bits, never setuid
    archive.set_overwrite(false);
    archive.unpack(dest).map_err(|e| Error::BadArchive {
        asset: asset.to_owned(),
        reason: e.to_string(),
    })
}

/// A `.staging-{pid}-{n}` directory from a process other than this one.
fn is_abandoned_staging(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(".staging-") else {
        return false;
    };
    let pid = rest.split('-').next().and_then(|p| p.parse::<u32>().ok());
    pid != Some(std::process::id())
}

fn staging_name() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        ".staging-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Sort key for dotted versions: `2.338.2` < `2.339.0` < `2.1000.0`.
fn version_key(v: &str) -> Vec<u64> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_platforms() {
        assert_eq!(platform_for("linux", "x86_64").unwrap(), "linux-x64");
        assert_eq!(platform_for("linux", "aarch64").unwrap(), "linux-arm64");
        assert_eq!(platform_for("macos", "aarch64").unwrap(), "osx-arm64");
        assert!(platform_for("windows", "x86_64").is_err());
    }

    #[test]
    fn extract_never_writes_above_its_destination() {
        let mut raw = Vec::new();
        {
            let mut b = tar::Builder::new(&mut raw);
            let mut h = tar::Header::new_old();
            h.as_old_mut().name[..10].copy_from_slice(b"../escaped");
            h.set_size(5);
            h.set_mode(0o644);
            h.set_cksum();
            b.append(&h, &b"owned"[..]).unwrap();
            b.finish().unwrap();
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &raw).unwrap();
        let dir = std::env::temp_dir().join(format!("aule-extract-test-{}", std::process::id()));
        let dest = dir.join("dest");
        std::fs::create_dir_all(&dir).unwrap();
        let tgz = dir.join("evil.tar.gz");
        std::fs::write(&tgz, gz.finish().unwrap()).unwrap();

        let result = extract(&tgz, &dest, "evil.tar.gz");
        let escaped = dir.join("escaped").exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!escaped, "extract wrote above its destination");
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn orders_versions_numerically() {
        let mut v = vec!["2.1000.0", "2.338.2", "2.339.0", "2.99.9"];
        v.sort_by_key(|s| version_key(s));
        assert_eq!(v, ["2.99.9", "2.338.2", "2.339.0", "2.1000.0"]);
    }
}
