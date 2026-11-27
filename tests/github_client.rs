//! The GitHub client against a local mock server.

use aule::github::{Client, Error, JitRequest, Scope, TokenKind};
use aule::secret::Secret;
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn org() -> Scope {
    Scope::Org("SkepticDogSoftware".into())
}

fn client(server: &MockServer, token: &str) -> Client {
    Client::with_base(&server.uri(), Secret::new(token)).unwrap()
}

fn runner_json(id: u64, name: &str, busy: bool) -> serde_json::Value {
    json!({"id": id, "name": name, "os": "Linux", "status": "online", "busy": busy,
           "labels": [{"name": "self-hosted"}, {"name": "skeptic-baremetal"}], "runner_group_id": 1})
}

#[tokio::test]
async fn generates_a_jit_config_and_keeps_it_secret() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/orgs/SkepticDogSoftware/actions/runners/generate-jitconfig",
        ))
        .and(header("authorization", "Bearer t0ken"))
        .and(header("x-github-api-version", "2022-11-28"))
        .and(body_json(json!({
            "name": "baremetal-runner-1-abc123-7", "runner_group_id": 1,
            "labels": ["self-hosted", "Linux", "X64", "skeptic-baremetal"], "work_folder": "_work"
        })))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "runner": runner_json(42, "baremetal-runner-1-abc123-7", false),
            "encoded_jit_config": "c2VjcmV0LWNvbmZpZw=="
        })))
        .expect(1)
        .mount(&server)
        .await;

    let jit = client(&server, "t0ken")
        .generate_jit_config(
            &org(),
            &JitRequest {
                name: "baremetal-runner-1-abc123-7".into(),
                runner_group_id: 1,
                labels: ["self-hosted", "Linux", "X64", "skeptic-baremetal"]
                    .map(String::from)
                    .to_vec(),
                work_folder: "_work".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(jit.runner.id, 42);
    assert_eq!(jit.encoded_jit_config.expose(), "c2VjcmV0LWNvbmZpZw==");
    assert!(
        !format!("{jit:?}").contains("c2VjcmV0"),
        "JIT config leaked through Debug"
    );
}

#[tokio::test]
async fn lists_runners_across_pages() {
    let server = MockServer::start().await;
    let page1: Vec<_> = (1..=100)
        .map(|i| runner_json(i, &format!("r-{i}"), false))
        .collect();
    Mock::given(method("GET"))
        .and(path("/repos/reka18/aule/actions/runners"))
        .and(query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"total_count": 101, "runners": page1})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/reka18/aule/actions/runners"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"total_count": 101, "runners": [runner_json(101, "r-101", true)]}),
        ))
        .mount(&server)
        .await;

    let scope = Scope::Repo {
        owner: "reka18".into(),
        repo: "aule".into(),
    };
    let runners = client(&server, "t").list_runners(&scope).await.unwrap();
    assert_eq!(runners.len(), 101);
    assert!(runners[100].busy && runners[100].online());
    assert_eq!(runners[0].labels[1].name, "skeptic-baremetal");
}

#[tokio::test]
async fn deleting_a_missing_runner_is_ok_but_bad_credentials_are_fatal() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/orgs/SkepticDogSoftware/actions/runners/7"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({"message": "Not Found"})))
        .mount(&server)
        .await;
    let c = client(&server, "t");
    c.delete_runner(&org(), 7).await.unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"message": "Bad credentials"})),
        )
        .mount(&server)
        .await;
    let err = client(&server, "dead")
        .list_runners(&org())
        .await
        .unwrap_err();
    assert!(err.is_fatal(), "{err}");
    assert!(matches!(err, Error::Fatal { status: 401, .. }));
}

#[tokio::test]
async fn reports_token_kind_scopes_and_expiry() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-oauth-scopes", "admin:org, repo")
                .set_body_json(json!({"login": "reka18"})),
        )
        .mount(&server)
        .await;
    let info = client(&server, "ghp_classic").token_info().await.unwrap();
    assert_eq!(info.login, "reka18");
    assert_eq!(info.kind, TokenKind::Classic);
    assert_eq!(info.scopes, ["admin:org", "repo"]);

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "github-authentication-token-expiration",
                    "2027-11-06 06:00:00 UTC",
                )
                .set_body_json(json!({"login": "reka18"})),
        )
        .mount(&server)
        .await;
    let info = client(&server, "github_pat_x").token_info().await.unwrap();
    assert_eq!(info.kind, TokenKind::FineGrained);
    assert_eq!(info.scopes, [] as [std::string::String; 0]);
    assert_eq!(info.expires.as_deref(), Some("2027-11-06 06:00:00 UTC"));
}

#[tokio::test]
async fn reads_runner_release_checksums() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/actions/runner/releases/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": "v2.338.2",
            "body": "- actions-runner-linux-x64-2.338.2.tar.gz <!-- BEGIN SHA linux-x64 -->baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40<!-- END SHA linux-x64 -->"
        })))
        .mount(&server)
        .await;
    let rel = client(&server, "t").latest_runner_release().await.unwrap();
    assert_eq!(rel.version, "2.338.2");
    assert_eq!(
        rel.sha256["linux-x64"],
        "baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40"
    );
}

#[tokio::test]
async fn rate_limits_are_not_fatal() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", "9999999999")
                .set_body_json(json!({"message": "API rate limit exceeded"})),
        )
        .mount(&server)
        .await;
    let err = client(&server, "t").list_runners(&org()).await.unwrap_err();
    assert!(matches!(err, Error::RateLimited { .. }), "{err}");
}
