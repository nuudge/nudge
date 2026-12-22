use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::wire::{FrameReader, FrameWriter, LineReader, LineWriter};

// One request per connection, after a Hello each way that carries the versions. New
// requests are added as variants, so an older client still speaks to a newer spawner.
#[derive(Debug, Serialize, Deserialize)]
pub enum SpawnerRequest {
    Hello { version: String },
    Ensure(EnsureRequest),
    Stop,
}

// Make the session at `socket` available: started with these if nothing listens there.
// `env` is the caller's whole environment: the session gets exactly it, nothing of the
// spawner's own.
#[derive(Debug, Serialize, Deserialize)]
pub struct EnsureRequest {
    pub exe: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub socket: PathBuf,
    pub log: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum SpawnerReply {
    Hello { version: String },
    // The session listens. `started` = this request started it. The session's slot stays
    // held for this caller until it closes the connection.
    Running { started: bool },
    Failed { error: String },
    Stopping,
}

pub struct SpawnerConn {
    reader: LineReader<BufReader<OwnedReadHalf>>,
    writer: LineWriter<OwnedWriteHalf>,
    pub version: String,
}

impl SpawnerConn {
    pub async fn open(socket: &Path, version: &str) -> Result<Self> {
        let stream = UnixStream::connect(socket)
            .await
            .with_context(|| format!("connecting to the spawner at {}", socket.display()))?;
        let (read_half, write_half) = stream.into_split();
        let mut conn = Self {
            reader: LineReader::new(BufReader::new(read_half)),
            writer: LineWriter(write_half),
            version: String::new(),
        };
        conn.writer
            .send(&SpawnerRequest::Hello {
                version: version.into(),
            })
            .await?;
        match conn.reader.recv().await? {
            Some(SpawnerReply::Hello { version }) => conn.version = version,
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
    version: &str,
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
    writer
        .send(&SpawnerReply::Hello {
            version: version.into(),
        })
        .await?;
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
