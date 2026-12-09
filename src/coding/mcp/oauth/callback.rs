use std::process::Stdio;

use anyhow::{Result, anyhow};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::Notify;
use crate::core::AgentEvent;

/// Fixed: dynamic client registration registers this exact redirect URI.
const CALLBACK_PORT: u16 = 8765;

pub(super) fn redirect_uri() -> String {
    format!("http://127.0.0.1:{CALLBACK_PORT}/callback")
}

/// Sent as a `Notice`: loads happen mid-session, where stderr would draw over the TUI.
pub(super) async fn prompt_and_capture(
    name: &str,
    auth_url: &str,
    notify: Notify<'_>,
) -> Result<Callback> {
    tracing::info!(server = name, "oauth authorization started");
    let text = format!(
        "[mcp] Authorize access in your browser:\n  {auth_url}\n  (waiting for the redirect on {} ...)",
        redirect_uri()
    );
    let _ = notify.send(AgentEvent::Notice { log: false, text }).await;
    open_browser(auth_url);
    wait_for_callback(CALLBACK_PORT).await
}

#[derive(Debug, PartialEq)]
pub(super) struct Callback {
    pub(super) code: String,
    pub(super) state: String,
    /// RFC 9207 issuer; rmcp requires it when the server's metadata says it sends one.
    pub(super) iss: Option<String>,
}

async fn wait_for_callback(port: u16) -> Result<Callback> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| anyhow!("oauth: cannot bind callback port {port}: {e}"))?;
    let (mut stream, _) = listener.accept().await?;

    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf).await?;
    let callback = parse_callback(&String::from_utf8_lossy(&buf[..n]));

    let body = "<!doctype html><html><body style=\"font-family:sans-serif\">\
        <h3>Authentication successful</h3><p>You can close this window and return to nudge.</p></body></html>";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;

    callback
}

fn parse_callback(request: &str) -> Result<Callback> {
    // Request line: `GET /callback?code=...&state=...&iss=... HTTP/1.1`
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("");
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");

    let (mut code, mut state, mut iss) = (None, None, None);
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "code" => code = Some(percent_decode(v)),
                "state" => state = Some(percent_decode(v)),
                "iss" => iss = Some(percent_decode(v)),
                _ => {}
            }
        }
    }

    Ok(Callback {
        code: code.ok_or_else(|| anyhow!("oauth callback missing `code`"))?,
        state: state.ok_or_else(|| anyhow!("oauth callback missing `state`"))?,
        iss,
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 3 <= bytes.len() => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(byte) => {
                    out.push(byte);
                    i += 3;
                }
                Err(_) => {
                    out.push(b'%');
                    i += 1;
                }
            },
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_callback_with_iss() {
        let req = "GET /callback?code=abc&state=xyz&iss=https%3A%2F%2Fauth.example.com HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert_eq!(
            parse_callback(req).unwrap(),
            Callback {
                code: "abc".into(),
                state: "xyz".into(),
                iss: Some("https://auth.example.com".into()),
            }
        );
    }

    #[test]
    fn parse_callback_without_iss() {
        let req = "GET /callback?state=xyz&code=abc HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_callback(req).unwrap(),
            Callback {
                code: "abc".into(),
                state: "xyz".into(),
                iss: None,
            }
        );
    }

    #[test]
    fn parse_callback_missing_code() {
        assert!(parse_callback("GET /callback?state=xyz HTTP/1.1\r\n\r\n").is_err());
    }
}
