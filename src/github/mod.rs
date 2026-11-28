//! A small typed client for the GitHub endpoints aulë needs (SPEC §12):
//! JIT runner configs, listing and deleting runners, runner groups, the
//! token's identity, and `actions/runner` releases.

mod error;
mod release;
mod types;

use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::{Method, header};
use serde::de::DeserializeOwned;

pub use error::Error;
pub use release::{DOWNLOAD_BASE, RunnerRelease, parse_checksums};
pub use types::{JitConfig, JitRequest, Label, Runner, RunnerGroup, Scope, TokenInfo, TokenKind};

use crate::secret::Secret;

pub type Result<T> = std::result::Result<T, Error>;

const API_VERSION: &str = "2022-11-28";
const PER_PAGE: u32 = 100;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    token: Secret,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client for `https://api.github.com`.
    pub fn new(token: Secret) -> Result<Self> {
        Self::with_base("https://api.github.com", token)
    }

    /// A client for another API root, e.g. GitHub Enterprise Server or a test server.
    pub fn with_base(base: &str, token: Secret) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("aule/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Client {
            http,
            base: base.trim_end_matches('/').to_owned(),
            token,
        })
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(
                method,
                format!("{}/{}", self.base, path.trim_start_matches('/')),
            )
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .bearer_auth(self.token.expose())
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let resp = req.send().await?;
        if resp.status().is_success() {
            return Ok(resp);
        }
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();
        Err(Error::from_response(status, &headers, &body, now_epoch()))
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self.send(self.request(Method::GET, path)).await?;
        resp.json::<T>()
            .await
            .map_err(|e| Error::Decode(e.to_string()))
    }

    /// `POST {scope}/actions/runners/generate-jitconfig`.
    pub async fn generate_jit_config(&self, scope: &Scope, req: &JitRequest) -> Result<JitConfig> {
        let path = format!("{}/actions/runners/generate-jitconfig", scope.path());
        let resp = self
            .send(self.request(Method::POST, &path).json(req))
            .await?;
        resp.json::<JitConfig>()
            .await
            .map_err(|e| Error::Decode(e.to_string()))
    }

    /// Every runner registered in `scope`, following pagination.
    pub async fn list_runners(&self, scope: &Scope) -> Result<Vec<Runner>> {
        let mut all = Vec::new();
        for page in 1.. {
            let path = format!(
                "{}/actions/runners?per_page={PER_PAGE}&page={page}",
                scope.path()
            );
            let list: types::RunnerList = self.get_json(&path).await?;
            let got = list.runners.len();
            all.extend(list.runners);
            if got < PER_PAGE as usize || all.len() as u64 >= list.total_count {
                break;
            }
        }
        Ok(all)
    }

    /// `DELETE {scope}/actions/runners/{id}`. A runner that's already gone
    /// counts as deleted, since that's the state the caller wanted.
    pub async fn delete_runner(&self, scope: &Scope, id: u64) -> Result<()> {
        let path = format!("{}/actions/runners/{id}", scope.path());
        match self.send(self.request(Method::DELETE, &path)).await {
            Ok(_) | Err(Error::Fatal { status: 404, .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The org's runner groups (orgs only; repo-scoped runners have none).
    pub async fn list_runner_groups(&self, org: &str) -> Result<Vec<RunnerGroup>> {
        let list: types::RunnerGroupList = self
            .get_json(&format!(
                "orgs/{org}/actions/runner-groups?per_page={PER_PAGE}"
            ))
            .await?;
        Ok(list.runner_groups)
    }

    /// The scope as GitHub spells it (`auditramp` → `auditRAMP`). Names are
    /// case-insensitive on GitHub, but configs and logs should match the UI.
    pub async fn canonical_scope(&self, scope: &Scope) -> Result<Scope> {
        #[derive(serde::Deserialize)]
        struct Org {
            login: String,
        }
        #[derive(serde::Deserialize)]
        struct Repo {
            full_name: String,
        }
        Ok(match scope {
            Scope::Org(o) => Scope::Org(self.get_json::<Org>(&format!("orgs/{o}")).await?.login),
            Scope::Repo { owner, repo } => {
                let full = self
                    .get_json::<Repo>(&format!("repos/{owner}/{repo}"))
                    .await?
                    .full_name;
                match full.split_once('/') {
                    Some((o, r)) => Scope::Repo {
                        owner: o.into(),
                        repo: r.into(),
                    },
                    None => scope.clone(),
                }
            }
        })
    }

    /// `GET /user`: who the token belongs to, its type, scopes and expiry.
    pub async fn token_info(&self) -> Result<TokenInfo> {
        let resp = self.send(self.request(Method::GET, "user")).await?;
        let h = resp.headers();
        let header_str = |name: &str| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
        let scopes: Vec<String> = header_str("x-oauth-scopes").map_or_default(|s| {
            s.split(',')
                .map(|x| x.trim().to_owned())
                .filter(|x| !x.is_empty())
                .collect()
        });
        let expires = header_str("github-authentication-token-expiration");
        let raw = self.token.expose();
        let kind = if raw.starts_with("ghp_") || h.contains_key("x-oauth-scopes") {
            TokenKind::Classic
        } else if raw.starts_with("github_pat_") {
            TokenKind::FineGrained
        } else {
            TokenKind::Other
        };
        let user: User = resp
            .json()
            .await
            .map_err(|e| Error::Decode(e.to_string()))?;
        Ok(TokenInfo {
            login: user.login,
            kind,
            scopes,
            expires,
        })
    }

    /// The latest `actions/runner` release and its checksums.
    pub async fn latest_runner_release(&self) -> Result<RunnerRelease> {
        let r: release::ReleaseJson = self
            .get_json("repos/actions/runner/releases/latest")
            .await?;
        Ok(RunnerRelease::from_json(&r))
    }

    /// A specific `actions/runner` release, by version (`2.338.2`).
    pub async fn runner_release(&self, version: &str) -> Result<RunnerRelease> {
        let r: release::ReleaseJson = self
            .get_json(&format!("repos/actions/runner/releases/tags/v{version}"))
            .await?;
        Ok(RunnerRelease::from_json(&r))
    }
}

#[derive(serde::Deserialize)]
struct User {
    login: String,
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
