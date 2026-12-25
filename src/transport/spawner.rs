use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::wire::{FrameReader, FrameWriter, LineReader, LineWriter};

// Bump on ANY change to `SpawnerRequest`, `EnsureRequest` or `SpawnerReply`: a client
// replaces a spawner whose (version, protocol) is older than its own, so a same-version
// build with new requests must still win. Changes must stay additive, since a newer spawner
// keeps serving older clients. A Hello without the field is 0, from before it existed.
pub const PROTOCOL: u32 = 4;

// One request per connection, after a Hello each way that carries the versions.
#[derive(Debug, Serialize, Deserialize)]
pub enum SpawnerRequest {
    Hello {
        version: String,
        #[serde(default)]
        protocol: u32,
    },
    Ensure(EnsureRequest),
    Stop,
    EnsureInDir(EnsureInDirRequest),
}

// Make the session at `socket` available: started with these if nothing listens there.
// `env` is the caller's whole environment: the session gets exactly it, nothing of the
// spawner's own. It runs whatever the caller names, so it is for the local socket only.
#[derive(Debug, Serialize, Deserialize)]
pub struct EnsureRequest {
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub socket: PathBuf,
    pub log: PathBuf,
}

// Make `session` available, started in `cwd` if it isn't running. The spawner picks the
// binary, args and environment itself (a login shell's in `cwd`), so this is the request
// a caller with no shell of its own, such as a relayed one, may send.
#[derive(Debug, Serialize, Deserialize)]
pub struct EnsureInDirRequest {
    pub session: String,
    pub cwd: PathBuf,
    pub host: HostMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HostMode {
    // `--owned`: the caller takes the owner lease once it runs. The options are typed, so
    // the request never carries a command line.
    Owned {
        thinking: Option<ThinkingMode>,
        connect: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ThinkingMode {
    Summarized,
    Omitted,
}

impl HostMode {
    pub fn args(&self, session: &str) -> Result<Vec<String>> {
        match self {
            HostMode::Owned { thinking, connect } => {
                let mut args = vec!["--owned".into(), "--resume".into(), session.into()];
                if let Some(thinking) = thinking {
                    let mode = match thinking {
                        ThinkingMode::Summarized => "summarized",
                        ThinkingMode::Omitted => "omitted",
                    };
                    args.extend(["--thinking".into(), mode.into()]);
                }
                if let Some(target) = connect {
                    anyhow::ensure!(
                        !target.is_empty() && !target.contains(['\0', '\n', '\r']),
                        "not a session reference: {target:?}"
                    );
                    // One argument, so a reference starting with `-` can't read as a flag.
                    args.push(format!("--connect={target}"));
                }
                Ok(args)
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum SpawnerReply {
    // `exe_missing`: the binary this spawner starts hosts with is gone (a removed worktree,
    // `cargo clean`), so a client replaces it as if it were older.
    Hello {
        version: String,
        #[serde(default)]
        protocol: u32,
        #[serde(default)]
        exe_missing: bool,
    },
    // The session listens. `started` = this request started it. The session's slot stays
    // held for this caller until it closes the connection.
    Running {
        started: bool,
    },
    Failed {
        error: String,
    },
    Stopping,
}

pub struct SpawnerConn {
    reader: LineReader<BufReader<OwnedReadHalf>>,
    writer: LineWriter<OwnedWriteHalf>,
    pub version: String,
    pub protocol: u32,
    pub exe_missing: bool,
}

impl SpawnerConn {
    pub async fn open(socket: &Path, version: &str, protocol: u32) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connecting to the spawner at {}", socket.display()))?;
        let (read_half, write_half) = stream.into_split();
        let mut conn = Self {
            reader: LineReader::new(BufReader::new(read_half)),
            writer: LineWriter(write_half),
            version: String::new(),
            protocol: 0,
            exe_missing: false,
        };
        conn.writer
            .send(&SpawnerRequest::Hello {
                version: version.into(),
                protocol,
            })
            .await?;
        match conn.reader.recv().await? {
            Some(SpawnerReply::Hello {
                version,
                protocol,
                exe_missing,
            }) => {
                conn.version = version;
                conn.protocol = protocol;
                conn.exe_missing = exe_missing;
            }
            other => anyhow::bail!("unexpected spawner handshake: {other:?}"),
        }
        Ok(conn)
    }

    // The connection stays open after the reply; dropping `self` closes it.
    pub async fn request(&mut self, request: SpawnerRequest) -> Result<SpawnerReply> {
        self.writer.send(&request).await?;
        self.reader
            .recv()
            .await?
            .context("the spawner closed the connection without replying")
    }
}

// Generic over the codec so a relay leg can drive the same handler later. A `slot` the
// handler returns is held until the client closes the connection, or `hold` passes.
pub async fn serve_spawner_conn<R, W, F, Fut, S>(
    mut reader: R,
    mut writer: W,
    hello: SpawnerReply,
    hold: Duration,
    handle: F,
) -> Result<()>
where
    R: FrameReader<SpawnerRequest>,
    W: FrameWriter<SpawnerReply>,
    F: FnOnce(SpawnerRequest) -> Fut,
    Fut: Future<Output = (SpawnerReply, Option<S>)>,
{
    match reader.recv().await? {
        Some(SpawnerRequest::Hello { .. }) => {}
        // A liveness probe connects and closes without a word.
        None => return Ok(()),
        Some(other) => anyhow::bail!("expected Hello, got {other:?}"),
    }
    writer.send(&hello).await?;
    let Some(request) = reader.recv().await? else {
        return Ok(());
    };
    let (reply, slot) = handle(request).await;
    writer.send(&reply).await?;
    if let Some(slot) = slot {
        let _ = tokio::time::timeout(hold, reader.recv()).await;
        drop(slot);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A spawner from before the protocol number sends a bare version; it must read as 0.
    #[test]
    fn a_hello_without_a_protocol_is_protocol_zero() {
        let old: SpawnerReply = serde_json::from_str(r#"{"Hello":{"version":"0.9.0"}}"#).unwrap();
        assert!(matches!(
            old,
            SpawnerReply::Hello {
                protocol: 0,
                exe_missing: false,
                ..
            }
        ));
        let new = serde_json::to_string(&SpawnerRequest::Hello {
            version: "0.9.0".into(),
            protocol: PROTOCOL,
        })
        .unwrap();
        assert_eq!(
            new,
            format!(r#"{{"Hello":{{"version":"0.9.0","protocol":{PROTOCOL}}}}}"#)
        );
        let reply = serde_json::to_string(&SpawnerReply::Hello {
            version: "0.9.0".into(),
            protocol: PROTOCOL,
            exe_missing: true,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_str(&reply).unwrap(),
            SpawnerReply::Hello {
                exe_missing: true,
                ..
            }
        ));
    }

    // What a relayed caller could send: names and typed options, never a command line.
    #[test]
    fn ensure_in_dir_carries_no_raw_command() {
        let request = SpawnerRequest::EnsureInDir(EnsureInDirRequest {
            session: "s1".into(),
            cwd: "/proj".into(),
            host: HostMode::Owned {
                thinking: Some(ThinkingMode::Omitted),
                connect: Some("worker".into()),
            },
        });
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"EnsureInDir":{"session":"s1","cwd":"/proj","host":{"Owned":{"thinking":"Omitted","connect":"worker"}}}}"#
        );
    }

    #[test]
    fn host_options_become_flags_and_a_bad_reference_is_refused() {
        let owned = |thinking, connect: Option<&str>| HostMode::Owned {
            thinking,
            connect: connect.map(String::from),
        };
        assert_eq!(
            owned(None, None).args("s1").unwrap(),
            ["--owned", "--resume", "s1"]
        );
        assert_eq!(
            owned(Some(ThinkingMode::Summarized), Some("-x y"))
                .args("s1")
                .unwrap(),
            [
                "--owned",
                "--resume",
                "s1",
                "--thinking",
                "summarized",
                "--connect=-x y"
            ]
        );
        for bad in ["", "a\nb", "a\0b"] {
            assert!(owned(None, Some(bad)).args("s1").is_err(), "{bad:?}");
        }
    }
}
