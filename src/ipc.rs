//! The control socket between `aule run` and the other commands (SPEC §6):
//! one JSON request line, one JSON response line, then the connection closes.

use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Status,
    /// Stop slots: idle ones now, busy ones after their job (or now, with `force`).
    Drain {
        pool: Option<String>,
        force: bool,
    },
    /// Start drained pools again.
    Resume {
        pool: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Status(StatusReport),
    Ok { message: String },
    Error { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    pub version: String,
    pub host_id: String,
    pub pools: Vec<PoolStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStatus {
    pub name: String,
    /// `running`, `draining` or `drained`.
    pub state: String,
    /// `up`, `degraded` or `down`.
    pub health: String,
    pub reasons: Vec<String>,
    pub jobs: u64,
    pub crashes: u64,
    pub errors: u64,
    pub slots: Vec<SlotStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotStatus {
    pub index: u32,
    /// `preparing`, `registering`, `idle`, `busy`, `cleaning-up` or `stopped`.
    pub phase: String,
    pub runner: Option<String>,
    pub job: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "can't reach aulë at {path}: {source} (is `aule run` running, and can you read the socket?)"
    )]
    Connect {
        path: String,
        source: std::io::Error,
    },
    #[error("control socket: {0}")]
    Io(#[from] std::io::Error),
    #[error("bad message on the control socket: {0}")]
    Protocol(String),
}

/// Sends one request to the daemon and returns its response.
pub async fn call(socket: &Path, req: &Request) -> Result<Response, Error> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|source| Error::Connect {
            path: socket.display().to_string(),
            source,
        })?;
    let (r, mut w) = stream.into_split();
    let mut line = serde_json::to_string(req).map_err(|e| Error::Protocol(e.to_string()))?;
    line.push('\n');
    w.write_all(line.as_bytes()).await?;
    w.shutdown().await?;
    let mut reply = String::new();
    BufReader::new(r).read_line(&mut reply).await?;
    serde_json::from_str(&reply).map_err(|e| Error::Protocol(format!("{e}: {reply:?}")))
}

/// Reads one request from `stream`, answers it with `handle`, and closes.
pub async fn serve_one<F, Fut>(stream: UnixStream, handle: F) -> Result<(), Error>
where
    F: FnOnce(Request) -> Fut,
    Fut: std::future::Future<Output = Response>,
{
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    // A request is tiny; refuse anything that isn't.
    let n = BufReader::new(r)
        .take(64 * 1024)
        .read_line(&mut line)
        .await?;
    let resp = if n == 0 {
        Response::Error {
            message: "empty request".into(),
        }
    } else {
        match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req).await,
            Err(e) => Response::Error {
                message: format!("bad request: {e}"),
            },
        }
    };
    let mut out = serde_json::to_string(&resp).map_err(|e| Error::Protocol(e.to_string()))?;
    out.push('\n');
    w.write_all(out.as_bytes()).await?;
    w.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_have_a_stable_wire_format() {
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"cmd":"status"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Drain {
                pool: Some("skeptic".into()),
                force: false
            })
            .unwrap(),
            r#"{"cmd":"drain","pool":"skeptic","force":false}"#
        );
    }

    #[tokio::test]
    async fn round_trips_over_a_socket() {
        let dir = std::env::temp_dir().join(format!("aule-ipc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (s, _) = listener.accept().await.unwrap();
                serve_one(s, |req| async move {
                    match req {
                        Request::Drain { pool, force } => Response::Ok {
                            message: format!("{pool:?} {force}"),
                        },
                        _ => Response::Error {
                            message: "nope".into(),
                        },
                    }
                })
                .await
                .unwrap();
            }
        });
        let a = call(
            &sock,
            &Request::Drain {
                pool: None,
                force: true,
            },
        )
        .await
        .unwrap();
        let b = call(&sock, &Request::Status).await.unwrap();
        server.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            a,
            Response::Ok {
                message: "None true".into()
            }
        );
        assert_eq!(
            b,
            Response::Error {
                message: "nope".into()
            }
        );
    }

    #[tokio::test]
    async fn a_missing_daemon_is_a_clear_error() {
        let e = call(Path::new("/nonexistent/aule.sock"), &Request::Status)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("is `aule run` running"), "{e}");
    }
}
