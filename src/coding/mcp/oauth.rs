//! OAuth for remote MCP servers. rmcp handles discovery, token exchange and
//! refresh; this module opens the browser, catches the loopback redirect, and
//! persists tokens so the browser flow runs once per server.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::transport::{
    StreamableHttpClientTransport,
    auth::{
        AuthClient, AuthError, AuthorizationManager, AuthorizationRequest, CredentialStore,
        OAuthClientConfig, OAuthState, StoredCredentials,
    },
    streamable_http_client::StreamableHttpClientTransportConfig,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::core::AgentEvent;

/// Fixed: dynamic client registration registers this exact redirect URI.
const CALLBACK_PORT: u16 = 8765;

type AuthedTransport = StreamableHttpClientTransport<AuthClient<reqwest::Client>>;

type Notify<'a> = &'a mpsc::Sender<AgentEvent>;

pub async fn authorized_transport(
    name: &str,
    url: &str,
    headers: &HashMap<HeaderName, HeaderValue>,
    scopes: &[String],
    client_id: Option<&str>,
    client_secret: Option<&str>,
    notify: Notify<'_>,
) -> Result<AuthedTransport> {
    let result = match client_id {
        Some(cid) => {
            pre_registered_transport(name, url, headers, scopes, cid, client_secret, notify).await
        }
        None => dcr_transport(name, url, headers, scopes, notify).await,
    };
    match &result {
        Ok(_) => tracing::info!(server = name, "oauth authorized"),
        Err(e) => {
            tracing::warn!(server = name, error = %format!("{e:#}"), "oauth authorization failed")
        }
    }
    result
}

async fn dcr_transport(
    name: &str,
    url: &str,
    headers: &HashMap<HeaderName, HeaderValue>,
    scopes: &[String],
    notify: Notify<'_>,
) -> Result<AuthedTransport> {
    let mut mgr = AuthorizationManager::new(url)
        .await
        .map_err(|e| anyhow!("oauth discovery failed: {e}"))?;
    mgr.set_credential_store(token_store(name).await?);

    // A saved token that can't refresh falls through to a fresh browser flow
    // instead of failing the first request with "Auth required".
    if mgr.initialize_from_store().await.unwrap_or(false) && mgr.get_access_token().await.is_ok() {
        return Ok(make_transport(url, headers, mgr));
    }

    let mut state = OAuthState::Unauthorized(mgr);
    run_browser_flow(name, &mut state, scopes, notify).await?;
    let am = state
        .into_authorization_manager()
        .ok_or_else(|| anyhow!("oauth: not authorized after flow"))?;
    Ok(make_transport(url, headers, am))
}

fn make_transport(
    url: &str,
    headers: &HashMap<HeaderName, HeaderValue>,
    am: AuthorizationManager,
) -> AuthedTransport {
    let client = AuthClient::new(reqwest::Client::default(), am);
    StreamableHttpClientTransport::with_client(
        client,
        StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers.clone()),
    )
}

async fn run_browser_flow(
    name: &str,
    state: &mut OAuthState,
    scopes: &[String],
    notify: Notify<'_>,
) -> Result<()> {
    let request = AuthorizationRequest::new(redirect_uri())
        .with_scopes(scopes)
        .with_client_name("nudge");
    state
        .start_authorization(request)
        .await
        .map_err(|e| anyhow!("oauth start_authorization failed: {e}"))?;

    let auth_url = state
        .get_authorization_url()
        .await
        .map_err(|e| anyhow!("oauth get_authorization_url failed: {e}"))?;

    let cb = prompt_and_capture(name, &auth_url, notify).await?;
    state
        .handle_callback_with_issuer(&cb.code, &cb.state, cb.iss.as_deref())
        .await
        .map_err(|e| anyhow!("oauth token exchange failed: {e}"))?;
    Ok(())
}

/// `OAuthState` only does dynamic registration, so this uses the lower-level
/// `AuthorizationManager`.
async fn pre_registered_transport(
    name: &str,
    url: &str,
    headers: &HashMap<HeaderName, HeaderValue>,
    scopes: &[String],
    client_id: &str,
    client_secret: Option<&str>,
    notify: Notify<'_>,
) -> Result<AuthedTransport> {
    let mut mgr = AuthorizationManager::new(url)
        .await
        .map_err(|e| anyhow!("oauth discovery failed: {e}"))?;
    let metadata = mgr
        .resolve_metadata()
        .await
        .map_err(|e| anyhow!("oauth metadata discovery failed: {e}"))?
        .metadata;
    mgr.set_metadata(metadata);
    mgr.set_credential_store(token_store(name).await?);

    let mut config = OAuthClientConfig::new(client_id, redirect_uri()).with_scopes(scopes.to_vec());
    if let Some(secret) = client_secret {
        config = config.with_client_secret(secret);
    }
    mgr.configure_client(config)
        .map_err(|e| anyhow!("oauth configure_client failed: {e}"))?;

    let mut have_token = mgr.initialize_from_store().await.unwrap_or(false);
    if have_token && mgr.get_access_token().await.is_err() {
        have_token = false;
    }
    if !have_token {
        let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
        let auth_url = mgr
            .get_authorization_url(&scope_refs)
            .await
            .map_err(|e| anyhow!("oauth get_authorization_url failed: {e}"))?;
        let cb = prompt_and_capture(name, &auth_url, notify).await?;
        mgr.exchange_code_for_token_with_issuer(&cb.code, &cb.state, cb.iss.as_deref())
            .await
            .map_err(|e| anyhow!("oauth token exchange failed: {e}"))?;
    }

    Ok(make_transport(url, headers, mgr))
}

fn redirect_uri() -> String {
    format!("http://127.0.0.1:{CALLBACK_PORT}/callback")
}

/// Sent as a `Notice`: loads happen mid-session, where stderr would draw over the TUI.
async fn prompt_and_capture(name: &str, auth_url: &str, notify: Notify<'_>) -> Result<Callback> {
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
struct Callback {
    code: String,
    state: String,
    /// RFC 9207 issuer; rmcp requires it when the server's metadata says it sends one.
    iss: Option<String>,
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

fn auth_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").map_err(|_| anyhow!("HOME not set"))?;
    let dir = PathBuf::from(home).join(".nudge").join("mcp-auth");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn token_path(name: &str) -> Result<PathBuf> {
    let safe: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(auth_dir()?.join(format!("{safe}.json")))
}

#[cfg(unix)]
fn restrict_perms(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn restrict_perms(_path: &std::path::Path) {}

/// rmcp writes back after exchange/refresh, so refreshed tokens persist.
struct FileCredentialStore {
    path: PathBuf,
}

impl FileCredentialStore {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> std::result::Result<Option<StoredCredentials>, AuthError> {
        match std::fs::read_to_string(&self.path) {
            // A stale/incompatible file just triggers a fresh auth.
            Ok(text) => Ok(serde_json::from_str(&text).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AuthError::InternalError(format!("reading token file: {e}"))),
        }
    }

    async fn save(&self, credentials: StoredCredentials) -> std::result::Result<(), AuthError> {
        let json = serde_json::to_string_pretty(&credentials)
            .map_err(|e| AuthError::InternalError(e.to_string()))?;
        std::fs::write(&self.path, json).map_err(|e| AuthError::InternalError(e.to_string()))?;
        restrict_perms(&self.path);
        Ok(())
    }

    async fn clear(&self) -> std::result::Result<(), AuthError> {
        let _ = std::fs::remove_file(&self.path);
        Ok(())
    }
}

const KEYCHAIN_SERVICE: &str = "nudge-mcp";

async fn token_store(name: &str) -> Result<TokenStore> {
    let file = FileCredentialStore::new(token_path(name)?);
    let account = name.to_string();
    // Opening the Secret Service store makes a blocking D-Bus call.
    let keychain = tokio::task::spawn_blocking(move || {
        let entry = keyring_core::Entry::new_in_store(native_store()?, KEYCHAIN_SERVICE, &account);
        entry
            .inspect_err(
                |e| tracing::info!(server = account, error = %e, "keychain entry unusable"),
            )
            .ok()
    })
    .await?;
    Ok(TokenStore::new(name, keychain, file))
}

fn native_store() -> Option<&'static Arc<keyring_core::CredentialStore>> {
    static STORE: OnceLock<Option<Arc<keyring_core::CredentialStore>>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            open_native_store()
                .inspect_err(
                    |e| tracing::info!(error = %e, "no OS keychain; MCP tokens go to files"),
                )
                .ok()
        })
        .as_ref()
}

#[cfg(target_os = "windows")]
fn open_native_store() -> keyring_core::Result<Arc<keyring_core::CredentialStore>> {
    Ok(windows_native_keyring_store::Store::new()?)
}
#[cfg(target_os = "linux")]
fn open_native_store() -> keyring_core::Result<Arc<keyring_core::CredentialStore>> {
    Ok(zbus_secret_service_keyring_store::Store::new()?)
}
// The macOS Keychain trusts an item's creating binary by code signature, and
// unsigned builds can't be granted access after an upgrade, so macOS uses the file.
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn open_native_store() -> keyring_core::Result<Arc<keyring_core::CredentialStore>> {
    Err(keyring_core::Error::NoDefaultStore)
}

/// Keychain first, the token file when the keychain errors. Availability is
/// learned from the first real access rather than probed up front, so nothing
/// touches the keychain until a server actually needs its token.
struct TokenStore {
    server: String,
    keychain: Option<Arc<keyring_core::Entry>>,
    keychain_failed: AtomicBool,
    file: FileCredentialStore,
}

impl TokenStore {
    fn new(server: &str, keychain: Option<keyring_core::Entry>, file: FileCredentialStore) -> Self {
        Self {
            server: server.to_string(),
            keychain: keychain.map(Arc::new),
            keychain_failed: AtomicBool::new(false),
            file,
        }
    }

    fn keychain(&self) -> Option<Arc<keyring_core::Entry>> {
        if self.keychain_failed.load(Ordering::Relaxed) {
            return None;
        }
        self.keychain.clone()
    }

    fn fall_back(&self, error: &keyring_core::Error) {
        tracing::warn!(server = self.server, %error, "keychain unavailable; using token file");
        self.keychain_failed.store(true, Ordering::Relaxed);
    }

    /// Keychain calls block, and may wait on an unlock prompt or a slow D-Bus.
    async fn with_entry<T: Send + 'static>(
        entry: Arc<keyring_core::Entry>,
        op: impl FnOnce(&keyring_core::Entry) -> keyring_core::Result<T> + Send + 'static,
    ) -> keyring_core::Result<T> {
        tokio::task::spawn_blocking(move || op(&entry))
            .await
            .unwrap_or_else(|e| Err(keyring_core::Error::PlatformFailure(Box::new(e))))
    }
}

#[async_trait]
impl CredentialStore for TokenStore {
    async fn load(&self) -> std::result::Result<Option<StoredCredentials>, AuthError> {
        if self.keychain().is_some() {
            // The file is only written when a keychain save failed, so it is
            // newer than any keychain item.
            if let Some(creds) = self.file.load().await? {
                self.save(creds.clone()).await?;
                return Ok(Some(creds));
            }
        }
        if let Some(entry) = self.keychain() {
            match Self::with_entry(entry, |e| e.get_secret()).await {
                Ok(bytes) => return Ok(serde_json::from_slice(&bytes).ok()),
                Err(keyring_core::Error::NoEntry) => return Ok(None),
                Err(e) => self.fall_back(&e),
            }
        }
        self.file.load().await
    }

    async fn save(&self, credentials: StoredCredentials) -> std::result::Result<(), AuthError> {
        if let Some(entry) = self.keychain() {
            let json = serde_json::to_vec(&credentials)
                .map_err(|e| AuthError::InternalError(e.to_string()))?;
            match Self::with_entry(entry, move |e| e.set_secret(&json)).await {
                Ok(()) => return self.file.clear().await,
                Err(e) => self.fall_back(&e),
            }
        }
        self.file.save(credentials).await
    }

    async fn clear(&self) -> std::result::Result<(), AuthError> {
        if let Some(entry) = self.keychain() {
            match Self::with_entry(entry, |e| e.delete_credential()).await {
                Ok(()) | Err(keyring_core::Error::NoEntry) => {}
                Err(e) => self.fall_back(&e),
            }
        }
        self.file.clear().await
    }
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

    fn temp_token_path() -> PathBuf {
        std::env::temp_dir().join(format!("nudge-oauth-{}.json", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn file_credential_store_round_trips() {
        let path = temp_token_path();
        let store = FileCredentialStore::new(path.clone());
        let token = serde_json::from_value(serde_json::json!({
            "access_token": "at",
            "token_type": "bearer",
            "refresh_token": "rt",
            "expires_in": 7200,
        }))
        .unwrap();
        let creds = StoredCredentials::new(
            "client".into(),
            Some(token),
            vec!["api".into()],
            Some(1_700_000_000),
        );

        store.save(creds.clone()).await.unwrap();
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&creds).unwrap()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn legacy_token_file_has_no_usable_token() {
        let path = temp_token_path();
        std::fs::write(
            &path,
            r#"{"client_id":"client","token":{"access_token":"at","token_type":"bearer"}}"#,
        )
        .unwrap();
        let loaded = FileCredentialStore::new(path.clone()).load().await.unwrap();
        assert!(loaded.is_none_or(|c| c.token_response.is_none()));
        std::fs::remove_file(&path).unwrap();
    }

    fn sample_creds() -> StoredCredentials {
        StoredCredentials::new(
            "client".into(),
            None,
            vec!["api".into()],
            Some(1_700_000_000),
        )
    }

    fn as_json(creds: &StoredCredentials) -> serde_json::Value {
        serde_json::to_value(creds).unwrap()
    }

    fn mock_entry(server: &str) -> keyring_core::Entry {
        let store: Arc<keyring_core::CredentialStore> = keyring_core::mock::Store::new().unwrap();
        keyring_core::Entry::new_in_store(&store, KEYCHAIN_SERVICE, server).unwrap()
    }

    fn mock_store(path: &std::path::Path) -> (TokenStore, Arc<keyring_core::Entry>) {
        let store = TokenStore::new(
            "srv",
            Some(mock_entry("srv")),
            FileCredentialStore::new(path.to_path_buf()),
        );
        let entry = store.keychain.clone().unwrap();
        (store, entry)
    }

    #[tokio::test]
    async fn keychain_save_round_trips_and_removes_token_file() {
        let path = temp_token_path();
        std::fs::write(&path, "{}").unwrap();
        let (store, entry) = mock_store(&path);

        store.save(sample_creds()).await.unwrap();
        assert!(!path.exists());
        let stored: serde_json::Value =
            serde_json::from_slice(&entry.get_secret().unwrap()).unwrap();
        assert_eq!(stored, as_json(&sample_creds()));
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(as_json(&loaded), as_json(&sample_creds()));

        store.clear().await.unwrap();
        assert!(matches!(
            entry.get_secret(),
            Err(keyring_core::Error::NoEntry)
        ));
        assert!(store.load().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn token_file_moves_into_keychain_on_load() {
        let path = temp_token_path();
        FileCredentialStore::new(path.clone())
            .save(sample_creds())
            .await
            .unwrap();
        let (store, entry) = mock_store(&path);

        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(as_json(&loaded), as_json(&sample_creds()));
        assert!(entry.get_secret().is_ok());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn token_file_wins_over_stale_keychain_item() {
        let path = temp_token_path();
        let (store, entry) = mock_store(&path);
        store.save(sample_creds()).await.unwrap();
        let newer = StoredCredentials::new("newer".into(), None, vec![], None);
        FileCredentialStore::new(path.clone())
            .save(newer.clone())
            .await
            .unwrap();

        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(as_json(&loaded), as_json(&newer));
        let stored: serde_json::Value =
            serde_json::from_slice(&entry.get_secret().unwrap()).unwrap();
        assert_eq!(stored, as_json(&newer));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn keychain_error_falls_back_to_file_for_good() {
        let path = temp_token_path();
        let (store, entry) = mock_store(&path);
        let mock: &keyring_core::mock::Cred = entry.as_any().downcast_ref().unwrap();
        mock.set_error(keyring_core::Error::NoStorageAccess("locked".into()));

        store.save(sample_creds()).await.unwrap();
        assert!(path.exists());
        assert!(matches!(
            entry.get_secret(),
            Err(keyring_core::Error::NoEntry)
        ));
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(as_json(&loaded), as_json(&sample_creds()));
        store.clear().await.unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn no_keychain_uses_file() {
        let path = temp_token_path();
        let store = TokenStore::new("srv", None, FileCredentialStore::new(path.clone()));
        store.save(sample_creds()).await.unwrap();
        assert!(path.exists());
        let loaded = store.load().await.unwrap().unwrap();
        assert_eq!(as_json(&loaded), as_json(&sample_creds()));
        std::fs::remove_file(&path).unwrap();
    }
}
