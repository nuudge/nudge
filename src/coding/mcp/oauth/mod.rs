//! OAuth for remote MCP servers. rmcp handles discovery, token exchange and
//! refresh; this module opens the browser, catches the loopback redirect, and
//! persists tokens so the browser flow runs once per server.

mod callback;
mod store;

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::transport::{
    StreamableHttpClientTransport,
    auth::{AuthClient, AuthorizationManager, AuthorizationRequest, OAuthClientConfig, OAuthState},
    streamable_http_client::StreamableHttpClientTransportConfig,
};
use tokio::sync::mpsc;

use crate::core::AgentEvent;
use callback::{prompt_and_capture, redirect_uri};
use store::token_store;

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
