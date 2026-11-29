//! Request and response shapes for the endpoints aulë uses.

use serde::{Deserialize, Serialize};

use crate::secret::Secret;

/// Where runners are registered: an organization or a single repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Org(String),
    Repo { owner: String, repo: String },
}

impl Scope {
    /// The API path prefix: `orgs/{org}` or `repos/{owner}/{repo}`.
    #[must_use]
    pub fn path(&self) -> String {
        match self {
            Scope::Org(org) => format!("orgs/{org}"),
            Scope::Repo { owner, repo } => format!("repos/{owner}/{repo}"),
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Runner {
    pub id: u64,
    pub name: String,
    pub os: Option<String>,
    /// `"online"` or `"offline"`.
    pub status: String,
    pub busy: bool,
    #[serde(default)]
    pub labels: Vec<Label>,
    pub runner_group_id: Option<u64>,
}

impl Runner {
    #[must_use]
    pub fn online(&self) -> bool {
        self.status == "online"
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RunnerList {
    pub total_count: u64,
    pub runners: Vec<Runner>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RunnerGroup {
    pub id: u64,
    pub name: String,
    /// `"all"`, `"selected"` or `"private"`.
    pub visibility: String,
    #[serde(default)]
    pub allows_public_repositories: bool,
    #[serde(default)]
    pub restricted_to_workflows: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RunnerGroupList {
    pub runner_groups: Vec<RunnerGroup>,
}

/// Body of `POST …/actions/runners/generate-jitconfig`.
///
/// A JIT runner gets exactly `labels` and no defaults (SPEC §5.2), so
/// `self-hosted`, the OS and the arch are in it unless the pool sets
/// `generic_labels = false`.
#[derive(Debug, Clone, Serialize)]
pub struct JitRequest {
    pub name: String,
    pub runner_group_id: u64,
    pub labels: Vec<String>,
    pub work_folder: String,
}

/// A single-use runner configuration. `encoded_jit_config` holds the
/// runner's credentials, so it is a [`Secret`].
#[derive(Debug, Deserialize)]
pub struct JitConfig {
    pub runner: Runner,
    pub encoded_jit_config: Secret,
}

/// What the configured credential is and what it can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenInfo {
    pub login: String,
    pub kind: TokenKind,
    /// Classic-token scopes from `x-oauth-scopes`; empty for other kinds.
    pub scopes: Vec<String>,
    /// From `github-authentication-token-expiration`, as GitHub prints it.
    pub expires: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// `ghp_…`: has `x-oauth-scopes`.
    Classic,
    /// `github_pat_…`: permissions aren't reported, only tested by use.
    FineGrained,
    Other,
}
