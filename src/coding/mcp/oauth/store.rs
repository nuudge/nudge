use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rmcp::transport::auth::{AuthError, CredentialStore, StoredCredentials};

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

pub(super) async fn token_store(name: &str) -> Result<TokenStore> {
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
pub(super) struct TokenStore {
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
