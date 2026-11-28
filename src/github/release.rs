//! `actions/runner` releases and their published SHA-256 checksums (SPEC §5.6).

use std::collections::BTreeMap;

use serde::Deserialize;

/// A runner release: its version, download URLs and checksums, keyed by
/// platform (`linux-x64`, `linux-arm64`, `osx-arm64`, `osx-x64`, …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerRelease {
    /// Without the leading `v`, e.g. `2.338.2`.
    pub version: String,
    pub sha256: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ReleaseJson {
    pub tag_name: String,
    #[serde(default)]
    pub body: String,
}

impl RunnerRelease {
    pub(crate) fn from_json(r: &ReleaseJson) -> Self {
        RunnerRelease {
            version: r.tag_name.trim_start_matches('v').to_owned(),
            sha256: parse_checksums(&r.body),
        }
    }

    /// The tarball name for a platform, e.g. `actions-runner-linux-x64-2.338.2.tar.gz`.
    #[must_use]
    pub fn asset_name(&self, platform: &str) -> String {
        format!("actions-runner-{platform}-{}.tar.gz", self.version)
    }

    #[must_use]
    pub fn download_url(&self, platform: &str) -> String {
        self.download_url_from(DOWNLOAD_BASE, platform)
    }

    /// The tarball URL under another base, for mirrors and tests.
    #[must_use]
    pub fn download_url_from(&self, base: &str, platform: &str) -> String {
        format!(
            "{}/v{}/{}",
            base.trim_end_matches('/'),
            self.version,
            self.asset_name(platform)
        )
    }
}

/// Where `actions/runner` release tarballs are downloaded from.
pub const DOWNLOAD_BASE: &str = "https://github.com/actions/runner/releases/download";

/// Pulls `<!-- BEGIN SHA {platform} -->{hex}<!-- END SHA {platform} -->`
/// markers out of a release body. Anything that isn't 64 lowercase hex
/// characters is skipped, so a malformed body yields no checksum rather
/// than a wrong one.
#[must_use]
pub fn parse_checksums(body: &str) -> BTreeMap<String, String> {
    const BEGIN: &str = "<!-- BEGIN SHA ";
    let mut out = BTreeMap::new();
    let mut rest = body;
    while let Some(start) = rest.find(BEGIN) {
        rest = &rest[start + BEGIN.len()..];
        let Some(close) = rest.find(" -->") else {
            break;
        };
        let platform = rest[..close].trim().to_owned();
        rest = &rest[close + " -->".len()..];
        let end_marker = format!("<!-- END SHA {platform} -->");
        let Some(end) = rest.find(&end_marker) else {
            continue;
        };
        let hex = rest[..end].trim();
        if hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            out.insert(platform, hex.to_owned());
        }
        rest = &rest[end + end_marker.len()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lines copied from the v2.338.2 release notes.
    const BODY: &str = "## SHA-256 Checksums\n\
- actions-runner-osx-arm64-2.338.2.tar.gz <!-- BEGIN SHA osx-arm64 -->25a065af409ffa317ab4d5a3b614dd15fc9c40f2172bc1b35a1b1258e919a388<!-- END SHA osx-arm64 -->\n\
- actions-runner-linux-x64-2.338.2.tar.gz <!-- BEGIN SHA linux-x64 -->baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40<!-- END SHA linux-x64 -->\n\
- actions-runner-linux-arm64-2.338.2.tar.gz <!-- BEGIN SHA linux-arm64 -->670adb2f268fe21dcbb58b3db0e0aa9d5b3bddfe2c651481336e561ff86de945<!-- END SHA linux-arm64 -->\n";

    #[test]
    fn parses_real_release_notes() {
        let m = parse_checksums(BODY);
        assert_eq!(m.len(), 3);
        assert_eq!(
            m["linux-x64"],
            "baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40"
        );
        assert_eq!(
            m["osx-arm64"],
            "25a065af409ffa317ab4d5a3b614dd15fc9c40f2172bc1b35a1b1258e919a388"
        );
    }

    #[test]
    fn skips_malformed_entries() {
        let m = parse_checksums(
            "<!-- BEGIN SHA linux-x64 -->not-a-hash<!-- END SHA linux-x64 -->\
             <!-- BEGIN SHA osx-x64 -->ABCDEF<!-- END SHA osx-x64 -->\
             <!-- BEGIN SHA win-x64 -->unterminated",
        );
        assert!(m.is_empty());
    }

    #[test]
    fn builds_asset_urls() {
        let r = RunnerRelease::from_json(&ReleaseJson {
            tag_name: "v2.338.2".into(),
            body: BODY.into(),
        });
        assert_eq!(r.version, "2.338.2");
        assert_eq!(
            r.download_url("linux-x64"),
            "https://github.com/actions/runner/releases/download/v2.338.2/actions-runner-linux-x64-2.338.2.tar.gz"
        );
    }
}
