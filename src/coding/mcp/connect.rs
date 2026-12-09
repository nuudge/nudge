use std::process::Stdio;

use anyhow::Result;
use rmcp::{
    ServiceExt,
    model::{ContentBlock, Tool},
    transport::{
        ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::config::{HttpAuth, ServerSpec, Transport};
use super::oauth;
use super::registry::Client;
use crate::core::AgentEvent;

pub(super) async fn connect_one(
    spec: &ServerSpec,
    notify: &mpsc::Sender<AgentEvent>,
) -> Result<(Client, Vec<Tool>)> {
    let client = match &spec.transport {
        Transport::Stdio { command, args, env } => {
            let cmd = Command::new(command).configure(|c| {
                for a in args {
                    c.arg(a);
                }
                for (k, v) in env {
                    c.env(k, v);
                }
            });
            // Inherited stderr would draw over the TUI.
            let (proc, stderr) = TokioChildProcess::builder(cmd)
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(stderr) = stderr {
                let name = spec.name.clone();
                tokio::spawn(async move { forward_stderr(&name, stderr).await });
            }
            ().serve(proc).await?
        }
        Transport::Http { url, auth, headers } => match auth {
            HttpAuth::Static(auth_header) => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(headers.clone());
                config.auth_header = auth_header.clone();
                ().serve(StreamableHttpClientTransport::from_config(config))
                    .await?
            }
            HttpAuth::OAuth {
                scopes,
                client_id,
                client_secret,
            } => {
                let transport = oauth::authorized_transport(
                    &spec.name,
                    url,
                    headers,
                    scopes,
                    client_id.as_deref(),
                    client_secret.as_deref(),
                    notify,
                )
                .await?;
                ().serve(transport).await?
            }
        },
    };
    let tools = client.list_all_tools().await?;
    Ok((client, tools))
}

/// Drains to EOF so a chatty server never blocks on a full pipe; bytes, not
/// `lines()`, so non-UTF-8 output can't stop the drain.
async fn forward_stderr(server: &str, stderr: impl AsyncRead + Unpin) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(n) = reader.read_until(b'\n', &mut line).await
        && n > 0
    {
        let text = String::from_utf8_lossy(&line);
        tracing::info!(server, "stderr: {}", text.trim_end());
        line.clear();
    }
}

pub(super) fn tool_to_schema(namespaced: &str, tool: &Tool) -> Value {
    json!({
        "name": namespaced,
        "description": tool.description.as_deref().unwrap_or(""),
        "input_schema": Value::Object((*tool.input_schema).clone()),
    })
}

pub(super) fn flatten_content(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn forward_stderr_drains_a_full_pipe_into_the_log() {
        let captured = Captured::default();
        let writer = captured.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        );
        // ~120 KB overflows the pipe buffer, so the child only exits if it is drained.
        let script = r#"printf 'bad \377 byte\n' >&2
            i=0; while [ $i -lt 2000 ]; do
              echo "line $i padding padding padding padding padding" >&2; i=$((i+1))
            done
            printf 'no newline' >&2"#;
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            forward_stderr("srv", stderr).await;
            child.wait().await.unwrap();
        })
        .await
        .expect("stderr was not drained");

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("server=\"srv\"").count(), 2002, "{log}");
        assert!(log.contains("stderr: bad \u{FFFD} byte"));
        assert!(log.contains("stderr: line 1999 padding"));
        assert!(log.contains("stderr: no newline"));
    }
}
