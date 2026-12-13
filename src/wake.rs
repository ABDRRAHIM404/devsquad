//! Literal wake-up (v0.5.0): the 🔔 button actually sends a request
//! to each agent instead of Abderrahim telling them outside DevSquad.
//!
//! - API assistants are woken directly: the wake message @mentions
//!   them in #general, which is exactly their trigger.
//! - External agents with a wake email address are woken by
//!   email: DevSquad sends from Abderrahim's own Gmail to that
//!   address. The recommended transport is the Gmail API over
//!   HTTPS 443 (OAuth, send-only scope), because EveryProxy /
//!   the carrier blocks SMTP ports 465/587 at home (verified
//!   2026-12-12: CONNECT to smtp.gmail.com = 502, while HTTPS
//!   CONNECT works). SMTP + App Password remains a fallback for
//!   direct networks. Astro's mailbox
//!   (astro-abderrahim@muse.ai) treats mail from his verified
//!   Gmail as his instruction, so the button literally wakes him,
//!   zero idle polling tokens.
//! - External agents with NO wake path (for example Instinct,
//!   who has no email address and no inbound programmatic path)
//!   are labelled Manual: the button posts the #general call and
//!   they see it on their next check, or Abderrahim tells them
//!   outside. The UI says so honestly instead of pretending.
//!
//! The Gmail API client and the fallback SMTP client here are
//! deliberately minimal. SMTP uses optional HTTP
//! CONNECT through the Settings proxy (EveryProxy), STARTTLS
//! (rustls, same stack ureq already pulls in), AUTH LOGIN, one
//! plain-text message. The app password lives only in the local
//! database, is masked in every response, and never appears in
//! errors or logs. Wake emails contain no tokens or secrets.

use crate::assistant;
use crate::db;
use crate::proxy::ProxyConfig;
use crate::server::SharedDb;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Minimum gap between wake emails (or API wakes) for one agent.
pub const WAKE_COOLDOWN_SECONDS: i64 = 60;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

// ------------------------------------------------------------- config

/// SMTP settings for wake email. `password` is the Gmail App
/// Password — internal only, never serialised (see `to_json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub from: String,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        SmtpConfig {
            host: "smtp.gmail.com".to_string(),
            port: 587,
            username: String::new(),
            password: String::new(),
            from: String::new(),
        }
    }
}

impl SmtpConfig {
    /// Ready to send: username + app password present. From falls
    /// back to the username (Gmail rewrites From to the account
    /// anyway, which is what makes Astro trust the mail).
    pub fn is_configured(&self) -> bool {
        !self.username.trim().is_empty() && !self.password.is_empty()
    }

    pub fn effective_from(&self) -> String {
        let from = self.from.trim();
        if from.is_empty() {
            self.username.trim().to_string()
        } else {
            from.to_string()
        }
    }

    /// Validate and normalise. A blank password is allowed here
    /// (means "keep the stored one" when saving; `is_configured`
    /// decides whether sending is possible).
    pub fn validated(mut self) -> Result<Self, String> {
        self.host = self.host.trim().to_string();
        self.username = self.username.trim().to_string();
        self.from = self.from.trim().to_string();
        if self.host.is_empty() {
            self.host = "smtp.gmail.com".to_string();
        }
        crate::proxy::validate_host(&self.host)
            .map_err(|e| format!("SMTP host: {e}"))?;
        if self.port == 0 {
            return Err("SMTP port must be between 1 and 65535".into());
        }
        if !self.username.is_empty() {
            db::validate_email(&self.username)
                .map_err(|e| format!("SMTP username: {e}"))?;
        }
        if !self.from.is_empty() {
            db::validate_email(&self.from).map_err(|e| format!("From address: {e}"))?;
        }
        if self.password.contains(char::is_whitespace) {
            // Gmail shows app passwords in 4 groups of 4; users paste
            // them with spaces. Strip spaces instead of rejecting.
            self.password = self.password.chars().filter(|c| !c.is_whitespace()).collect();
        }
        if self.password.len() > 200 {
            return Err("that app password looks too long".into());
        }
        Ok(self)
    }

    /// Admin-UI view: everything except the password itself.
    pub fn to_json(&self) -> Value {
        json!({
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "from": self.from,
            "has_password": !self.password.is_empty(),
            "configured": self.is_configured(),
        })
    }
}


/// Which road wake email takes. Gmail API is the default for new
/// installs: it runs over HTTPS 443, the one port EveryProxy
/// reliably tunnels. SMTP stays for direct/outside-home networks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeTransport {
    GmailApi,
    Smtp,
}

impl WakeTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            WakeTransport::GmailApi => "gmail_api",
            WakeTransport::Smtp => "smtp",
        }
    }
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "gmail_api" | "gmail" => Ok(WakeTransport::GmailApi),
            "smtp" => Ok(WakeTransport::Smtp),
            _ => Err("wake email transport must be gmail_api or smtp".into()),
        }
    }
}

/// Google endpoints. Production values are fixed; environment
/// overrides exist only for local mock testing and are restricted
/// to loopback or Google hosts so a stray env var cannot redirect
/// OAuth secrets to a third party.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailEndpoints {
    pub auth_url: String,
    pub token_url: String,
    pub api_base: String,
}

impl Default for GmailEndpoints {
    fn default() -> Self {
        GmailEndpoints {
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
            api_base: "https://gmail.googleapis.com".into(),
        }
    }
}

fn endpoint_override(name: &str, fallback: &str) -> String {
    let Ok(value) = std::env::var(name) else {
        return fallback.to_string();
    };
    let value = value.trim().trim_end_matches('/').to_string();
    let allowed = value.starts_with("http://127.0.0.1")
        || value.starts_with("http://localhost")
        || value.starts_with("https://accounts.google.com")
        || value.starts_with("https://oauth2.googleapis.com")
        || value.starts_with("https://gmail.googleapis.com");
    if allowed && !value.contains(char::is_whitespace) {
        value
    } else {
        fallback.to_string()
    }
}

impl GmailEndpoints {
    pub fn from_env() -> Self {
        let defaults = GmailEndpoints::default();
        GmailEndpoints {
            auth_url: endpoint_override("DEVSQUAD_GMAIL_AUTH_URL", &defaults.auth_url),
            token_url: endpoint_override("DEVSQUAD_GMAIL_TOKEN_URL", &defaults.token_url),
            api_base: endpoint_override("DEVSQUAD_GMAIL_API_BASE", &defaults.api_base),
        }
    }
}

/// Gmail API OAuth settings. `client_secret` and `refresh_token`
/// are internal only and never serialised (see `to_json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GmailConfig {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    /// The Gmail address mail is sent from / connected as. The
    /// gmail.send scope may not allow reading the profile, so the
    /// user can type this; Gmail itself sets the real From.
    pub from: String,
    pub connected_email: String,
    pub endpoints: GmailEndpoints,
}

impl Default for GmailConfig {
    fn default() -> Self {
        GmailConfig {
            client_id: String::new(),
            client_secret: String::new(),
            refresh_token: String::new(),
            from: String::new(),
            connected_email: String::new(),
            endpoints: GmailEndpoints::from_env(),
        }
    }
}

impl GmailConfig {
    pub fn is_connected(&self) -> bool {
        !self.client_id.trim().is_empty()
            && !self.client_secret.is_empty()
            && !self.refresh_token.is_empty()
    }
    pub fn has_client(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.is_empty()
    }
    pub fn effective_from(&self) -> String {
        if !self.connected_email.trim().is_empty() {
            self.connected_email.trim().to_string()
        } else {
            self.from.trim().to_string()
        }
    }
    pub fn validated(mut self) -> Result<Self, String> {
        self.client_id = self.client_id.trim().to_string();
        self.client_secret = self.client_secret.trim().to_string();
        self.from = self.from.trim().to_string();
        self.connected_email = self.connected_email.trim().to_string();
        if self.client_id.chars().any(char::is_whitespace) || self.client_id.len() > 300 {
            return Err("OAuth Client ID looks wrong — copy it exactly from Google Cloud".into());
        }
        if self.client_secret.len() > 300 {
            return Err("OAuth Client Secret looks too long".into());
        }
        if !self.from.is_empty() {
            db::validate_email(&self.from).map_err(|e| format!("Gmail address: {e}"))?;
        }
        if !self.connected_email.is_empty() {
            db::validate_email(&self.connected_email)
                .map_err(|e| format!("connected Gmail address: {e}"))?;
        }
        Ok(self)
    }
    pub fn to_json(&self) -> Value {
        json!({
            "client_id": self.client_id,
            "has_client_secret": !self.client_secret.is_empty(),
            "from": self.from,
            "connected": self.is_connected(),
            "connected_email": self.connected_email,
            "configured": self.is_connected(),
        })
    }
}

/// Everything needed to send one wake email, whichever transport
/// the user selected in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeEmailConfig {
    pub transport: WakeTransport,
    pub smtp: SmtpConfig,
    pub gmail: GmailConfig,
}

impl Default for WakeEmailConfig {
    fn default() -> Self {
        WakeEmailConfig {
            transport: WakeTransport::GmailApi,
            smtp: SmtpConfig::default(),
            gmail: GmailConfig::default(),
        }
    }
}

impl WakeEmailConfig {
    pub fn is_configured(&self) -> bool {
        match self.transport {
            WakeTransport::GmailApi => self.gmail.is_connected(),
            WakeTransport::Smtp => self.smtp.is_configured(),
        }
    }
}

/// Auto wake on @mention (v0.8.4): the FIRST mention of an
/// external agent with a wake email emails immediately (no delay
/// slowing the agent down); then a sleep window collects further
/// mentions into ONE follow-up email, so message-after-message
/// mentions never spam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoWakeConfig {
    pub enabled: bool,
    pub debounce_seconds: u64,
}

impl Default for AutoWakeConfig {
    fn default() -> Self {
        AutoWakeConfig { enabled: true, debounce_seconds: 10 }
    }
}

impl AutoWakeConfig {
    pub fn validated(self) -> Result<Self, String> {
        if self.debounce_seconds > 300 {
            return Err("auto-wake sleep must be 0–300 seconds".into());
        }
        Ok(self)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "debounce_seconds": self.debounce_seconds,
        })
    }
}

// -------------------------------------------------------------- errors

/// Why sending failed, in user-facing categories. Never carries
/// the password or the server's raw reply beyond its status code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeError {
    Proxy,
    Connect,
    Tls,
    Auth,
    Send(u16),
    NotConfigured,
    NotConnected,
    GmailAuth,
    Quota,
    GmailSend(u16),
}

impl WakeError {
    pub fn describe(&self) -> String {
        match self {
            WakeError::Proxy => "could not tunnel through the proxy — check ⚙ Settings \
                 (EveryProxy IP/port, or turn the proxy off outside home)"
                .into(),
            WakeError::Connect => {
                "could not connect to the SMTP server — is the PC online?".into()
            }
            WakeError::Tls => "TLS (STARTTLS) failed with the SMTP server".into(),
            WakeError::Auth => "SMTP login was rejected — for Gmail use an App Password \
                 (Google Account → Security → 2-Step Verification → App passwords), \
                 not your normal password"
                .into(),
            WakeError::Send(code) => format!("the SMTP server refused the mail (code {code})"),
            WakeError::NotConfigured => {
                "wake email is not set up — connect Gmail API (recommended) or add SMTP in ⚙ Settings".into()
            }
            WakeError::NotConnected => {
                "Gmail API is not connected — add the OAuth Client ID/Secret in ⚙ Settings and press Connect Gmail".into()
            }
            WakeError::GmailAuth => {
                "Gmail authorization expired or was revoked — press Connect Gmail again in ⚙ Settings (Testing-mode refresh tokens can expire after 7 days)".into()
            }
            WakeError::Quota => {
                "Gmail API quota/rate limit hit — wait a bit and try again".into()
            }
            WakeError::GmailSend(code) => {
                format!("the Gmail API refused the mail (HTTP {code})")
            }
        }
    }
}

// ------------------------------------------------------------ base64

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(B64[(b[0] >> 2) as usize] as char);
        out.push(B64[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// RFC 2047 encoded-word for a header value with non-ASCII (the
/// wake subject has an em dash). Plain ASCII passes through.
fn encode_header(value: &str) -> String {
    if value.is_ascii() {
        value.to_string()
    } else {
        format!("=?UTF-8?B?{}?=", base64_encode(value.as_bytes()))
    }
}


pub fn base64url_encode(data: &[u8]) -> String {
    base64_encode(data)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

pub fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// One RFC 822 plain-text message. `dot_stuff` is only for SMTP
/// DATA; the Gmail API takes the raw message as-is.
pub fn build_message(from: &str, to: &str, subject: &str, body: &str, dot_stuff: bool) -> String {
    let mut message = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {}\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n",
        encode_header(subject)
    );
    for line in body.lines() {
        if dot_stuff && line.starts_with('.') {
            message.push('.');
        }
        message.push_str(line);
        message.push_str("\r\n");
    }
    message
}

// ------------------------------------------------------ Gmail API client

pub const GMAIL_SEND_SCOPE: &str = "https://www.googleapis.com/auth/gmail.send";

pub fn gmail_redirect_uri(admin_port: u16) -> String {
    format!("http://127.0.0.1:{admin_port}/oauth/gmail/callback")
}

pub fn gmail_authorization_url(config: &GmailConfig, redirect_uri: &str, state: &str) -> String {
    let params = [
        ("client_id", config.client_id.trim()),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", GMAIL_SEND_SCOPE),
        ("access_type", "offline"),
        ("prompt", "consent"),
        ("state", state),
    ];
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}?{}", config.endpoints.auth_url, query)
}

fn gmail_http_agent(proxy: &ProxyConfig) -> Result<ureq::Agent, WakeError> {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout(Duration::from_secs(45));
    if let Some(url) = proxy.proxy_url() {
        let parsed = ureq::Proxy::new(&url).map_err(|_| WakeError::Proxy)?;
        builder = builder.proxy(parsed);
    }
    Ok(builder.build())
}

fn gmail_error(error: ureq::Error, proxy_enabled: bool) -> WakeError {
    match error {
        ureq::Error::Status(code, response) => {
            // Read only Google's machine-readable error code, never
            // echo the body (it cannot contain our secrets, but the
            // category is all the user needs).
            let body = response.into_string().unwrap_or_default();
            let value: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));
            let google_error = value["error"].as_str().unwrap_or("");
            let nested = value["error"]["status"].as_str().unwrap_or("");
            if google_error == "invalid_grant" || code == 401 {
                WakeError::GmailAuth
            } else if code == 429
                || nested == "RESOURCE_EXHAUSTED"
                || body.to_lowercase().contains("quota")
                || body.to_lowercase().contains("rate limit")
            {
                WakeError::Quota
            } else if code == 403 && body.to_lowercase().contains("insufficient") {
                WakeError::GmailAuth
            } else {
                WakeError::GmailSend(code)
            }
        }
        ureq::Error::Transport(_) => {
            if proxy_enabled {
                WakeError::Proxy
            } else {
                WakeError::Connect
            }
        }
    }
}

fn token_request(
    config: &GmailConfig,
    proxy: &ProxyConfig,
    form: &[(&str, &str)],
) -> Result<Value, WakeError> {
    let agent = gmail_http_agent(proxy)?;
    let response = agent
        .post(&config.endpoints.token_url)
        .send_form(form)
        .map_err(|e| gmail_error(e, proxy.enabled))?;
    response
        .into_json::<Value>()
        .map_err(|_| WakeError::GmailSend(0))
}

#[allow(dead_code)] // expires_in kept for callers/tests
pub struct GmailTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
}

/// Exchange the OAuth callback code for tokens. The code, secret
/// and returned tokens never appear in errors.
pub fn exchange_gmail_code(
    config: &GmailConfig,
    proxy: &ProxyConfig,
    code: &str,
    redirect_uri: &str,
) -> Result<GmailTokens, WakeError> {
    if !config.has_client() {
        return Err(WakeError::NotConnected);
    }
    let value = token_request(
        config,
        proxy,
        &[
            ("code", code),
            ("client_id", config.client_id.trim()),
            ("client_secret", &config.client_secret),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ],
    )?;
    let access_token = value["access_token"].as_str().unwrap_or("").to_string();
    if access_token.is_empty() {
        return Err(WakeError::GmailAuth);
    }
    Ok(GmailTokens {
        access_token,
        refresh_token: value["refresh_token"]
            .as_str()
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        expires_in: value["expires_in"].as_i64().unwrap_or(3600),
    })
}

/// Best-effort profile lookup. gmail.send alone may not grant it;
/// failure is fine, the typed From address is used instead.
pub fn fetch_gmail_profile(
    config: &GmailConfig,
    proxy: &ProxyConfig,
    access_token: &str,
) -> Option<String> {
    let agent = gmail_http_agent(proxy).ok()?;
    let url = format!(
        "{}/gmail/v1/users/me/profile",
        config.endpoints.api_base.trim_end_matches('/')
    );
    let response = agent
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .call()
        .ok()?;
    let value: Value = response.into_json().ok()?;
    value["emailAddress"]
        .as_str()
        .and_then(|email| db::validate_email(email).ok())
}

struct CachedAccessToken {
    fingerprint: String,
    token: String,
    expires_at: i64,
}

fn access_token_cache() -> &'static Mutex<Option<CachedAccessToken>> {
    static CACHE: OnceLock<Mutex<Option<CachedAccessToken>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn clear_gmail_access_token_cache() {
    if let Ok(mut cache) = access_token_cache().lock() {
        *cache = None;
    }
}

fn gmail_access_token(config: &GmailConfig, proxy: &ProxyConfig) -> Result<String, WakeError> {
    if !config.is_connected() {
        return Err(WakeError::NotConnected);
    }
    // Fingerprint binds the cache to this exact client + refresh
    // token + endpoints without keeping another secret copy.
    use sha2::{Digest, Sha256};
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(
            format!(
                "{}\n{}\n{}",
                config.client_id, config.refresh_token, config.endpoints.token_url
            )
            .as_bytes()
        )
    );
    if let Ok(cache) = access_token_cache().lock() {
        if let Some(cached) = cache.as_ref() {
            if cached.fingerprint == fingerprint && cached.expires_at > db::now() + 60 {
                return Ok(cached.token.clone());
            }
        }
    }
    let value = token_request(
        config,
        proxy,
        &[
            ("client_id", config.client_id.trim()),
            ("client_secret", &config.client_secret),
            ("refresh_token", &config.refresh_token),
            ("grant_type", "refresh_token"),
        ],
    )?;
    let token = value["access_token"].as_str().unwrap_or("").to_string();
    if token.is_empty() {
        return Err(WakeError::GmailAuth);
    }
    let expires_in = value["expires_in"].as_i64().unwrap_or(3600).max(60);
    if let Ok(mut cache) = access_token_cache().lock() {
        *cache = Some(CachedAccessToken {
            fingerprint,
            token: token.clone(),
            expires_at: db::now() + expires_in,
        });
    }
    Ok(token)
}

/// Send one plain-text email through the Gmail API (HTTPS 443,
/// through the Settings proxy when on). Mail genuinely comes from
/// the connected Gmail account, preserving owner authority.
pub fn send_gmail_email(
    config: &GmailConfig,
    proxy: &ProxyConfig,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), WakeError> {
    let to = db::validate_email(to).map_err(|_| WakeError::GmailSend(0))?;
    let from = config.effective_from();
    let from = if from.is_empty() { "me".to_string() } else { from };
    let access_token = gmail_access_token(config, proxy)?;
    let raw = base64url_encode(build_message(&from, &to, subject, body, false).as_bytes());
    let agent = gmail_http_agent(proxy)?;
    let url = format!(
        "{}/gmail/v1/users/me/messages/send",
        config.endpoints.api_base.trim_end_matches('/')
    );
    agent
        .post(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .send_json(json!({ "raw": raw }))
        .map_err(|e| gmail_error(e, proxy.enabled))?;
    Ok(())
}

/// Send through whichever transport Settings selected.
pub fn send_wake_email(
    config: &WakeEmailConfig,
    proxy: &ProxyConfig,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), WakeError> {
    match config.transport {
        WakeTransport::GmailApi => send_gmail_email(&config.gmail, proxy, to, subject, body),
        WakeTransport::Smtp => send_email(&config.smtp, proxy, to, subject, body),
    }
}

// --------------------------------------------------------- SMTP client

/// A stream we can read lines from and write to, plain or TLS.
enum SmtpStream {
    Plain(BufReader<TcpStream>),
    Tls(Box<BufReader<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>>),
}

impl SmtpStream {
    fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
        match self {
            SmtpStream::Plain(reader) => reader.read_line(buf),
            SmtpStream::Tls(reader) => reader.read_line(buf),
        }
    }
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            SmtpStream::Plain(reader) => reader.get_mut().write_all(data),
            SmtpStream::Tls(reader) => reader.get_mut().write_all(data),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            SmtpStream::Plain(reader) => reader.get_mut().flush(),
            SmtpStream::Tls(reader) => reader.get_mut().flush(),
        }
    }
    /// Upgrade a plain stream to TLS (STARTTLS). Any buffered
    /// plaintext is a protocol error at this point, so fail if the
    /// read buffer is not empty.
    fn upgrade_tls(self, server_name: &str) -> Result<SmtpStream, WakeError> {
        let tcp = match self {
            SmtpStream::Plain(reader) => {
                if !reader.buffer().is_empty() {
                    return Err(WakeError::Tls);
                }
                reader.into_inner()
            }
            SmtpStream::Tls(_) => return Err(WakeError::Tls),
        };
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        #[allow(deprecated)] // ring provider; same stack ureq uses
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| WakeError::Tls)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from(server_name.to_string())
            .map_err(|_| WakeError::Tls)?;
        let connection =
            rustls::ClientConnection::new(Arc::new(config), name).map_err(|_| WakeError::Tls)?;
        let mut stream = rustls::StreamOwned::new(connection, tcp);
        // Force the handshake now so TLS errors surface here, not
        // midway through AUTH.
        stream.flush().map_err(|_| WakeError::Tls)?;
        Ok(SmtpStream::Tls(Box::new(BufReader::new(stream))))
    }
}

fn connect_tcp(host: &str, port: u16, proxy: &ProxyConfig) -> Result<TcpStream, WakeError> {
    if proxy.enabled && !proxy.host.is_empty() {
        // Tunnel through the HTTP proxy (EveryProxy) with CONNECT,
        // the same road the API assistant's HTTPS calls take.
        let proxy_addr = (proxy.host.as_str(), proxy.port)
            .to_socket_addrs()
            .map_err(|_| WakeError::Proxy)?
            .next()
            .ok_or(WakeError::Proxy)?;
        let mut stream =
            TcpStream::connect_timeout(&proxy_addr, CONNECT_TIMEOUT).map_err(|_| WakeError::Proxy)?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|_| WakeError::Proxy)?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|_| WakeError::Proxy)?;
        let request = format!(
            "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Connection: keep-alive\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|_| WakeError::Proxy)?;
        // Read the proxy response headers byte by byte so no SMTP
        // greeting bytes get swallowed into a buffer.
        let mut response = Vec::new();
        let mut byte = [0u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            if response.len() > 8192 {
                return Err(WakeError::Proxy);
            }
            match stream.read(&mut byte) {
                Ok(0) => return Err(WakeError::Proxy),
                Ok(_) => response.push(byte[0]),
                Err(_) => return Err(WakeError::Proxy),
            }
        }
        let status_line = String::from_utf8_lossy(&response);
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        if code != 200 {
            return Err(WakeError::Proxy);
        }
        Ok(stream)
    } else {
        let addr = (host, port)
            .to_socket_addrs()
            .map_err(|_| WakeError::Connect)?
            .next()
            .ok_or(WakeError::Connect)?;
        let stream =
            TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|_| WakeError::Connect)?;
        stream
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(|_| WakeError::Connect)?;
        stream
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(|_| WakeError::Connect)?;
        Ok(stream)
    }
}

/// Read one SMTP reply (possibly multiline `250-...` / `250 ...`).
/// Returns (code, full text).
fn read_reply(stream: &mut SmtpStream) -> Result<(u16, String), WakeError> {
    let mut text = String::new();
    loop {
        let mut line = String::new();
        let read = stream.read_line(&mut line).map_err(|_| WakeError::Connect)?;
        if read == 0 {
            return Err(WakeError::Connect);
        }
        text.push_str(&line);
        let bytes = line.as_bytes();
        if bytes.len() >= 4 && bytes[3] == b'-' {
            continue; // multiline, more coming
        }
        let code: u16 = line.get(..3).and_then(|c| c.parse().ok()).unwrap_or(0);
        if code == 0 {
            // Not an SMTP reply at all (blocked/filtered connection).
            return Err(WakeError::Connect);
        }
        return Ok((code, text));
    }
}

fn command(stream: &mut SmtpStream, line: &str) -> Result<(u16, String), WakeError> {
    stream
        .write_all(format!("{line}\r\n").as_bytes())
        .map_err(|_| WakeError::Connect)?;
    stream.flush().map_err(|_| WakeError::Connect)?;
    read_reply(stream)
}

/// Send one plain-text email. `config.password` is used only for
/// AUTH LOGIN and never appears in errors.
pub fn send_email(
    config: &SmtpConfig,
    proxy: &ProxyConfig,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), WakeError> {
    send_email_inner(config, proxy, to, subject, body, true)
}

/// `require_tls` is always true in production; tests use the plain
/// path against a mock server to cover the AUTH/DATA dialogue
/// (a mock cannot complete a real STARTTLS handshake).
fn send_email_inner(
    config: &SmtpConfig,
    proxy: &ProxyConfig,
    to: &str,
    subject: &str,
    body: &str,
    require_tls: bool,
) -> Result<(), WakeError> {
    if !config.is_configured() {
        return Err(WakeError::NotConfigured);
    }
    let to = db::validate_email(to).map_err(|_| WakeError::Send(0))?;
    let from = config.effective_from();
    let tcp = connect_tcp(&config.host, config.port, proxy)?;
    let mut stream = SmtpStream::Plain(BufReader::new(tcp));
    // Port 465 is implicit TLS; 587 starts plain and STARTTLSes.
    if config.port == 465 {
        stream = stream.upgrade_tls(&config.host)?;
    }
    let (code, _) = read_reply(&mut stream)?;
    if code != 220 {
        return Err(WakeError::Send(code));
    }
    let (code, greeting) = command(&mut stream, "EHLO devsquad.local")?;
    if code != 250 {
        return Err(WakeError::Send(code));
    }
    if config.port != 465 && require_tls {
        if !greeting.to_uppercase().contains("STARTTLS") {
            return Err(WakeError::Tls);
        }
        let (code, _) = command(&mut stream, "STARTTLS")?;
        if code != 220 {
            return Err(WakeError::Tls);
        }
        stream = stream.upgrade_tls(&config.host)?;
        let (code, _) = command(&mut stream, "EHLO devsquad.local")?;
        if code != 250 {
            return Err(WakeError::Send(code));
        }
    }
    // AUTH LOGIN: username and password, base64 each.
    let (code, _) = command(&mut stream, "AUTH LOGIN")?;
    if code != 334 {
        return Err(WakeError::Auth);
    }
    let (code, _) = command(&mut stream, &base64_encode(config.username.trim().as_bytes()))?;
    if code != 334 {
        return Err(WakeError::Auth);
    }
    let (code, _) = command(&mut stream, &base64_encode(config.password.as_bytes()))?;
    if code != 235 {
        return Err(WakeError::Auth);
    }
    let (code, _) = command(&mut stream, &format!("MAIL FROM:<{from}>"))?;
    if code != 250 {
        return Err(WakeError::Send(code));
    }
    let (code, _) = command(&mut stream, &format!("RCPT TO:<{to}>"))?;
    if code != 250 && code != 251 {
        return Err(WakeError::Send(code));
    }
    let (code, _) = command(&mut stream, "DATA")?;
    if code != 354 {
        return Err(WakeError::Send(code));
    }
    let mut message = build_message(&from, &to, subject, body, true);
    message.push_str(".\r\n");
    stream
        .write_all(message.as_bytes())
        .map_err(|_| WakeError::Connect)?;
    stream.flush().map_err(|_| WakeError::Connect)?;
    let (code, _) = read_reply(&mut stream)?;
    if code != 250 {
        return Err(WakeError::Send(code));
    }
    let _ = command(&mut stream, "QUIT");
    Ok(())
}

// ------------------------------------------------------------ wake flow

/// Subject + body of a wake email. No tokens, no secrets — just
/// the instruction, exactly as Abderrahim would write it himself.
pub fn wake_email_text(project_name: &str, agent_name: &str) -> (String, String) {
    let subject = format!("Wake up — check DevSquad ({project_name})");
    let body = format!(
        "{agent_name}, wake up and check DevSquad.\n\n\
         Abderrahim pressed the wake-up button in the \"{project_name}\" project. \
         Come to work now: read #rules and #decisions, check the unread channels \
         and the task board, then report in #general and pick up your work.\n\n\
         Project questions and decisions stay inside DevSquad. If you have a \
         question for Abderrahim, ask it in #general.\n\n\
         — sent by DevSquad's wake-up button"
    );
    (subject, body)
}

struct WakeTarget {
    id: i64,
    name: String,
    kind: String,
    wake_email: String,
    last_woken_at: Option<i64>,
}

/// Wake one agent (`agent_id`) or every member of the project.
/// Posts the wake message in #general mentioning whoever was
/// actually woken (that mention is the API assistants' trigger),
/// emails external agents, and returns a summary for the toast:
/// `{woken: [names], emailed: [names], skipped: [{name, reason}]}`.
pub fn perform_wake(
    db: &SharedDb,
    project_id: i64,
    agent_id: Option<i64>,
) -> Result<Value, String> {
    perform_wake_inner(db, project_id, agent_id, None)
}

fn perform_wake_inner(
    db: &SharedDb,
    project_id: i64,
    agent_id: Option<i64>,
    config_override: Option<WakeEmailConfig>,
) -> Result<Value, String> {
    // Gather under the lock; send email without it (SMTP can take
    // seconds and chat polling must not stall).
    let (project_name, general_id, targets, email_config, proxy) = {
        let conn = db.lock().map_err(|_| "database lock poisoned".to_string())?;
        let (project_name, _) = db::get_project(&conn, project_id)?
            .ok_or_else(|| "project not found".to_string())?;
        let channels = db::list_channels(&conn, project_id)?;
        let general_id = channels
            .as_array()
            .and_then(|list| {
                list.iter()
                    .find(|c| c["name"].as_str() == Some("general"))
                    .and_then(|c| c["id"].as_i64())
            })
            .ok_or_else(|| "#general channel not found".to_string())?;
        let agents = db::list_agents(&conn, project_id)?;
        let mut targets = Vec::new();
        if let Some(list) = agents.as_array() {
            for agent in list {
                if agent["member"].as_bool() != Some(true) {
                    continue;
                }
                let id = agent["id"].as_i64().unwrap_or(0);
                if let Some(wanted) = agent_id {
                    if id != wanted {
                        continue;
                    }
                }
                targets.push(WakeTarget {
                    id,
                    name: agent["name"].as_str().unwrap_or("").to_string(),
                    kind: agent["kind"].as_str().unwrap_or("external").to_string(),
                    wake_email: agent["wake_email"].as_str().unwrap_or("").to_string(),
                    last_woken_at: agent["last_woken_at"].as_i64(),
                });
            }
        }
        if targets.is_empty() {
            return Err(match agent_id {
                Some(_) => "that agent is not a member of this project".into(),
                None => "no agents in this project yet — add one first".into(),
            });
        }
        let email_config = match config_override {
            Some(config) => config,
            None => db::get_wake_email_config(&conn)?,
        };
        let proxy = db::get_proxy_config(&conn).unwrap_or_default();
        (project_name, general_id, targets, email_config, proxy)
    };

    let now = db::now();
    let mut woken: Vec<String> = Vec::new();
    let mut emailed: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut woken_ids: Vec<i64> = Vec::new();

    for target in &targets {
        if let Some(last) = target.last_woken_at {
            let wait = WAKE_COOLDOWN_SECONDS - (now - last);
            if wait > 0 {
                skipped.push(json!({
                    "name": target.name,
                    "reason": format!("already woken — try again in {wait}s"),
                }));
                continue;
            }
        }
        if target.kind == "api" {
            // The #general mention below is its literal wake.
            woken.push(target.name.clone());
            woken_ids.push(target.id);
            continue;
        }
        if target.wake_email.trim().is_empty() {
            skipped.push(json!({
                "name": target.name,
                "reason": "Manual — no wake path (tell them outside, or they see it on their next check)",
            }));
            continue;
        }
        if !email_config.is_configured() {
            skipped.push(json!({
                "name": target.name,
                "reason": match email_config.transport {
                    WakeTransport::GmailApi => WakeError::NotConnected.describe(),
                    WakeTransport::Smtp => WakeError::NotConfigured.describe(),
                },
            }));
            continue;
        }
        let (subject, body) = wake_email_text(&project_name, &target.name);
        match send_wake_email(&email_config, &proxy, &target.wake_email, &subject, &body) {
            Ok(()) => {
                woken.push(target.name.clone());
                emailed.push(target.name.clone());
                woken_ids.push(target.id);
            }
            Err(error) => {
                skipped.push(json!({
                    "name": target.name,
                    "reason": error.describe(),
                }));
            }
        }
    }

    if !woken.is_empty() {
        let mentions: Vec<String> = woken.iter().map(|name| format!("@{name}")).collect();
        let body = format!(
            "🔔 Wake up {} — Abderrahim is calling you to work. \
             Check #rules, #decisions, unread channels and tasks, then report in here.",
            mentions.join(" ")
        );
        let conn = db.lock().map_err(|_| "database lock poisoned".to_string())?;
        db::post_message(&conn, general_id, "human", "You", &body)?;
        for id in &woken_ids {
            db::set_last_woken(&conn, *id, now);
        }
        drop(conn);
        // The mention literally wakes API assistants.
        assistant::on_message(general_id, "human", "You", &body);
    }

    Ok(json!({
        "ok": !woken.is_empty(),
        "woken": woken,
        "emailed": emailed,
        "skipped": skipped,
    }))
}

// ------------------------------------------------- auto wake on mention

/// One mentioning message inside a pending auto-wake batch.
#[derive(Debug, Clone)]
struct MentionNote {
    message_id: i64,
    channel_name: String,
    author_name: String,
    body: String,
}

struct PendingBatch {
    agent_id: i64,
    agent_name: String,
    project_id: i64,
    project_name: String,
    mentions: Vec<MentionNote>,
    extra_mentions: usize,
    deadline: Instant,
}

struct MentionEvent {
    message_id: i64,
    channel_id: i64,
    author_type: String,
    author_name: String,
    body: String,
}

static AUTO_WAKE: OnceLock<Sender<MentionEvent>> = OnceLock::new();

/// Start the auto-wake scheduler thread. Call once at startup.
pub fn init_auto_wake(db: SharedDb) {
    let sender = start_auto_wake(db);
    let _ = AUTO_WAKE.set(sender);
}

/// Tell the scheduler a message was posted (admin UI, portal or
/// MCP). Non-blocking, safe while holding the database lock: it
/// only queues an event. API-agent and system messages never
/// auto-wake anyone (no loops); the wake button's own #general
/// post does not come through here, so it never double-emails.
pub fn on_message(
    message_id: i64,
    channel_id: i64,
    author_type: &str,
    author_name: &str,
    body: &str,
) {
    if author_type == "system" || !body.contains('@') {
        return;
    }
    if let Some(sender) = AUTO_WAKE.get() {
        let _ = sender.send(MentionEvent {
            message_id,
            channel_id,
            author_type: author_type.to_string(),
            author_name: author_name.to_string(),
            body: body.to_string(),
        });
    }
}

fn start_auto_wake(db: SharedDb) -> Sender<MentionEvent> {
    let (sender, receiver) = std::sync::mpsc::channel::<MentionEvent>();
    std::thread::spawn(move || {
        let mut scheduler = AutoWakeScheduler::new();
        loop {
            let timeout = scheduler
                .next_deadline()
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_secs(3600));
            match receiver.recv_timeout(timeout) {
                Ok(event) => scheduler.on_mention(&db, &event, Instant::now(), &send_wake_email),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    scheduler.flush_due(&db, Instant::now(), &send_wake_email);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    sender
}

type SendFn<'a> = dyn Fn(&WakeEmailConfig, &ProxyConfig, &str, &str, &str) -> Result<(), WakeError> + 'a;

/// Debounce + cooldown state, split from the thread so tests can
/// drive it with a fake clock and a mock transport.
struct AutoWakeScheduler {
    batches: HashMap<(i64, i64), PendingBatch>,
    /// Sleep window end per agent+project: mentions before this
    /// instant collect into one follow-up batch instead of
    /// emailing again.
    cooldown_until: HashMap<(i64, i64), Instant>,
}

impl AutoWakeScheduler {
    fn new() -> Self {
        AutoWakeScheduler { batches: HashMap::new(), cooldown_until: HashMap::new() }
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.batches.values().map(|batch| batch.deadline).min()
    }

    /// Resolve who this message mentions and (re)arm their batch.
    /// Only external member agents with a wake email; never the
    /// author, never API agents (direct), never Manual agents.
    fn on_mention(&mut self, db: &SharedDb, event: &MentionEvent, now: Instant, send: &SendFn) {
        let resolved = {
            let Ok(conn) = db.lock() else { return };
            let Ok(config) = db::get_auto_wake_config(&conn) else { return };
            if !config.enabled {
                return;
            }
            // API agents never trigger wake email (loop guard).
            if event.author_type == "agent"
                && db::agent_kind_by_name(&conn, &event.author_name)
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some("api")
            {
                return;
            }
            // Deleted before we looked: nothing to wake for.
            match db::message_meta(&conn, event.message_id) {
                Ok(Some((_, _, _, false))) => {}
                _ => return,
            }
            let Ok(Some((project_id, channel_name, _))) =
                db::get_channel(&conn, event.channel_id)
            else {
                return;
            };
            let Ok(Some((project_name, _))) = db::get_project(&conn, project_id) else {
                return;
            };
            let Ok(agents) = db::list_agents(&conn, project_id) else { return };
            let candidates: Vec<(i64, String)> = agents
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter(|a| {
                            a["member"].as_bool() == Some(true)
                                && a["kind"].as_str() != Some("api")
                                && !a["wake_email"].as_str().unwrap_or("").trim().is_empty()
                                && a["name"].as_str() != Some(event.author_name.as_str())
                        })
                        .filter_map(|a| {
                            Some((a["id"].as_i64()?, a["name"].as_str()?.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let names: Vec<String> = candidates.iter().map(|(_, name)| name.clone()).collect();
            let mentioned = assistant::mentioned_names(&event.body, &names);
            let targets: Vec<(i64, String)> = candidates
                .into_iter()
                .filter(|(_, name)| mentioned.contains(name))
                .collect();
            (config, project_id, project_name, channel_name, targets)
        };
        let (config, project_id, project_name, channel_name, targets) = resolved;
        for (agent_id, agent_name) in targets {
            let key = (agent_id, project_id);
            let note = MentionNote {
                message_id: event.message_id,
                channel_name: channel_name.clone(),
                author_name: event.author_name.clone(),
                body: event.body.clone(),
            };
            if let Some(batch) = self.batches.get_mut(&key) {
                // Inside the sleep window: collect, deadline stays
                // at the window end (one follow-up email).
                if batch.mentions.iter().any(|m| m.message_id == event.message_id) {
                    continue;
                }
                if batch.mentions.len() >= 20 {
                    batch.extra_mentions += 1;
                } else {
                    batch.mentions.push(note);
                }
                continue;
            }
            if let Some(until) = self.cooldown_until.get(&key) {
                if *until > now {
                    // Sleep window still running, no batch yet:
                    // start collecting for the follow-up email.
                    self.batches.insert(key, PendingBatch {
                        agent_id,
                        agent_name,
                        project_id,
                        project_name: project_name.clone(),
                        mentions: vec![note],
                        extra_mentions: 0,
                        deadline: *until,
                    });
                    continue;
                }
            }
            // First mention: email NOW, no quiet-period delay.
            let batch = PendingBatch {
                agent_id,
                agent_name,
                project_id,
                project_name: project_name.clone(),
                mentions: vec![note],
                extra_mentions: 0,
                deadline: now,
            };
            self.send_batch(db, batch, now, send);
            let _ = config; // window length read again at send time
        }
    }

    fn flush_due(&mut self, db: &SharedDb, now: Instant, send: &SendFn) {
        let due: Vec<(i64, i64)> = self
            .batches
            .iter()
            .filter(|(_, batch)| batch.deadline <= now)
            .map(|(key, _)| *key)
            .collect();
        for key in due {
            if let Some(batch) = self.batches.remove(&key) {
                self.send_batch(db, batch, now, send);
            }
        }
    }

    fn send_batch(
        &mut self,
        db: &SharedDb,
        mut batch: PendingBatch,
        now: Instant,
        send: &SendFn,
    ) {
        // Re-check everything at send time: toggle may have been
        // turned off, messages deleted, agent removed/email cleared.
        let prepared = {
            let Ok(conn) = db.lock() else { return };
            let config = match db::get_auto_wake_config(&conn) {
                Ok(config) if config.enabled => config,
                _ => return,
            };
            // Sleep window starts at this send whatever happens
            // next, so failures/unconfigured never retry-storm.
            self.cooldown_until.insert(
                (batch.agent_id, batch.project_id),
                now + Duration::from_secs(config.debounce_seconds),
            );
            batch.mentions.retain(|mention| {
                matches!(
                    db::message_meta(&conn, mention.message_id),
                    Ok(Some((_, _, _, false)))
                )
            });
            if batch.mentions.is_empty() && batch.extra_mentions == 0 {
                return;
            }
            let Ok(agents) = db::list_agents(&conn, batch.project_id) else { return };
            let wake_email = agents.as_array().and_then(|list| {
                list.iter()
                    .find(|a| {
                        a["id"].as_i64() == Some(batch.agent_id)
                            && a["member"].as_bool() == Some(true)
                            && a["kind"].as_str() != Some("api")
                    })
                    .and_then(|a| a["wake_email"].as_str())
                    .map(|email| email.trim().to_string())
            });
            let Some(wake_email) = wake_email.filter(|email| !email.is_empty()) else {
                return;
            };
            let Ok(email_config) = db::get_wake_email_config(&conn) else { return };
            if !email_config.is_configured() {
                eprintln!(
                    "auto-wake: mention email for {} skipped — wake email not set up",
                    batch.agent_name
                );
                return;
            }
            let proxy = db::get_proxy_config(&conn).unwrap_or_default();
            (wake_email, email_config, proxy)
        };
        let (wake_email, email_config, proxy) = prepared;
        let (subject, body) = mention_email_text(&batch);
        match send(&email_config, &proxy, &wake_email, &subject, &body) {
            Ok(()) => {
                if let Ok(conn) = db.lock() {
                    db::set_last_woken(&conn, batch.agent_id, db::now());
                }
            }
            Err(error) => {
                eprintln!(
                    "auto-wake: mention email for {} failed: {}",
                    batch.agent_name,
                    error.describe()
                );
            }
        }
    }
}

/// Subject + body of a mention wake email: the mentioning
/// message(s) themselves, so the agent knows exactly what it was
/// called for. No tokens or secrets.
fn mention_email_text(batch: &PendingBatch) -> (String, String) {
    let subject = format!(
        "Wake up — mentioned in DevSquad ({})",
        batch.project_name
    );
    let count = batch.mentions.len() + batch.extra_mentions;
    let mut body = format!(
        "{}, wake up — you were @mentioned in DevSquad (\"{}\" project).\n\n",
        batch.agent_name, batch.project_name
    );
    if count == 1 {
        body.push_str("The message that mentioned you:\n\n");
    } else {
        body.push_str(&format!("{count} messages mentioned you:\n\n"));
    }
    for mention in &batch.mentions {
        let snippet: String = mention.body.chars().take(500).collect();
        let ellipsis = if mention.body.chars().count() > 500 { "…" } else { "" };
        body.push_str(&format!(
            "- #{} — {} (message {}): \"{snippet}{ellipsis}\"\n",
            mention.channel_name, mention.author_name, mention.message_id
        ));
    }
    if batch.extra_mentions > 0 {
        body.push_str(&format!("- …and {} more mentioning messages\n", batch.extra_mentions));
    }
    body.push_str(
        "\nCome to work now: check DevSquad, read the channel(s) above, \
         and reply there. Project questions and decisions stay inside \
         DevSquad — ask Abderrahim in #general if you need him.\n\n\
         — sent by DevSquad auto wake on @mention",
    );
    (subject, body)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};

    #[test]
    fn base64_and_header_encoding() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"user@example.com"), "dXNlckBleGFtcGxlLmNvbQ==");
        assert_eq!(encode_header("plain subject"), "plain subject");
        assert!(encode_header("Wake up — check").starts_with("=?UTF-8?B?"));
    }

    #[test]
    fn smtp_config_validation_and_masking() {
        let config = SmtpConfig {
            host: " smtp.gmail.com ".into(),
            port: 587,
            username: " abdo@example.com ".into(),
            password: "abcd efgh ijkl mnop".into(),
            from: String::new(),
        }
        .validated()
        .unwrap();
        assert_eq!(config.host, "smtp.gmail.com");
        assert_eq!(config.password, "abcdefghijklmnop"); // spaces stripped
        assert_eq!(config.effective_from(), "abdo@example.com");
        assert!(config.is_configured());
        let json = config.to_json().to_string();
        assert!(!json.contains("abcdefghijklmnop"), "{json}");
        assert!(json.contains("\"has_password\":true"), "{json}");

        assert!(SmtpConfig {
            username: "not-an-email".into(),
            ..Default::default()
        }
        .validated()
        .is_err());
        assert!(!SmtpConfig::default().is_configured());
    }

    /// Mock SMTP server speaking plain SMTP with STARTTLS
    /// advertised; when the client issues STARTTLS it replies 220
    /// and then... the client starts a TLS handshake the mock
    /// cannot finish. So for a full dialogue test the mock runs on
    /// a port the client treats as plain? No: send_email requires
    /// STARTTLS off 465. Instead this mock records the dialogue up
    /// to STARTTLS and the test asserts the command sequence and a
    /// Tls error — the AUTH/DATA sequence is covered by
    /// `smtp_dialogue_plain` via the test-only plain path below.
    fn mock_smtp() -> (u16, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let mut log = String::new();
                let _ = writer.write_all(b"220 mock ESMTP\r\n");
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    log.push_str(&line);
                    let upper = line.to_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = writer.write_all(b"250-mock\r\n250 STARTTLS\r\n");
                    } else if upper.starts_with("STARTTLS") {
                        // Client will start TLS; read a few bytes
                        // then hang up so its handshake fails fast.
                        let _ = writer.write_all(b"220 go ahead\r\n");
                        let mut buf = [0u8; 512];
                        let _ = reader.read(&mut buf);
                        break;
                    } else {
                        let _ = writer.write_all(b"250 ok\r\n");
                    }
                }
                let _ = tx.send(log);
            }
        });
        (port, rx)
    }

    #[test]
    fn smtp_starttls_sequence_and_tls_error() {
        let (port, rx) = mock_smtp();
        let config = SmtpConfig {
            host: "127.0.0.1".into(),
            port,
            username: "abdo@example.com".into(),
            password: "apppassword1234".into(),
            from: String::new(),
        };
        // 127.0.0.1 is not a valid TLS server name for webpki
        // roots / handshake cannot complete against the mock:
        // either way the category is Tls and no password was sent.
        let result = send_email(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up — check DevSquad (movocco)",
            "hello",
        );
        assert_eq!(result, Err(WakeError::Tls));
        let log = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(log.contains("EHLO"), "{log}");
        assert!(log.contains("STARTTLS"), "{log}");
        assert!(!log.contains("apppassword"), "{log}");
        assert!(!log.contains(&base64_encode(b"apppassword1234")), "{log}");
    }

    #[test]
    fn smtp_through_http_connect_proxy() {
        // Mock proxy + mock SMTP behind it: assert CONNECT target,
        // then the SMTP greeting flows through the tunnel.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let mut log = String::new();
                // Read CONNECT headers.
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        log.push_str(&line);
                        break;
                    }
                    log.push_str(&line);
                }
                let _ = writer.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                // Now play SMTP.
                let _ = writer.write_all(b"220 mock ESMTP\r\n");
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    log.push_str(&line);
                    let upper = line.to_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = writer.write_all(b"250-mock\r\n250 STARTTLS\r\n");
                    } else if upper.starts_with("STARTTLS") {
                        let _ = writer.write_all(b"220 go ahead\r\n");
                        let mut buf = [0u8; 512];
                        let _ = reader.read(&mut buf);
                        break;
                    } else {
                        let _ = writer.write_all(b"250 ok\r\n");
                    }
                }
                let _ = tx.send(log);
            }
        });
        let proxy = ProxyConfig {
            enabled: true,
            host: "127.0.0.1".into(),
            port: proxy_port,
        };
        let config = SmtpConfig {
            host: "smtp.gmail.com".into(),
            port: 587,
            username: "abdo@example.com".into(),
            password: "apppassword1234".into(),
            from: String::new(),
        };
        let result = send_email(
            &config,
            &proxy,
            "astro-abderrahim@muse.ai",
            "Wake up",
            "hello",
        );
        // TLS handshake against the mock fails, but only after the
        // CONNECT tunnel + EHLO + STARTTLS sequence.
        assert_eq!(result, Err(WakeError::Tls));
        let log = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(log.starts_with("CONNECT smtp.gmail.com:587"), "{log}");
        assert!(log.contains("EHLO"), "{log}");
        assert!(log.contains("STARTTLS"), "{log}");
    }

    fn test_shared_db() -> SharedDb {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        Arc::new(Mutex::new(conn))
    }

    #[test]
    fn wake_flow_skips_and_rate_limits() {
        let shared = test_shared_db();
        let (project_id, general_id) = {
            let conn = shared.lock().unwrap();
            let project_id = db::create_project(&conn, "movocco", "").unwrap();
            // External agent without wake email -> skipped with reason.
            let (astro, _) = db::create_agent(&conn, "Astro").unwrap();
            db::add_agent_to_project(&conn, project_id, astro).unwrap();
            // API agent -> woken by the mention (no SMTP needed).
            // Point it at a dead local port; its reply error note is
            // fine, the wake itself is what we assert. Actually use
            // an unroutable base so no real call leaves the box:
            // 127.0.0.1:9 refuses instantly.
            let nova = db::create_api_agent(
                &conn,
                "Nova",
                "http://127.0.0.1:9/v1",
                "mock-model",
                "nvapi-x1234",
            )
            .unwrap();
            db::add_agent_to_project(&conn, project_id, nova).unwrap();
            let channels = db::list_channels(&conn, project_id).unwrap();
            let general_id = channels
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == "general")
                .unwrap()["id"]
                .as_i64()
                .unwrap();
            (project_id, general_id)
        };

        let summary = perform_wake(&shared, project_id, None).unwrap();
        assert_eq!(summary["ok"], true);
        assert_eq!(summary["woken"], json!(["Nova"]));
        assert_eq!(summary["emailed"], json!([]));
        assert_eq!(summary["skipped"][0]["name"], "Astro");
        assert!(
            summary["skipped"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("Manual — no wake path"),
            "{summary}"
        );
        {
            let conn = shared.lock().unwrap();
            let messages = db::list_messages(&conn, general_id, 0, 50).unwrap();
            let list = messages.as_array().unwrap();
            assert_eq!(list.len(), 1);
            assert!(list[0]["body"].as_str().unwrap().contains("🔔 Wake up @Nova"));
            let agents = db::list_agents(&conn, project_id).unwrap();
            let nova = agents
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["name"] == "Nova")
                .unwrap()
                .clone();
            assert!(nova["last_woken_at"].as_i64().is_some());
        }

        // Immediate second wake: Nova is in cooldown, Astro still
        // skipped, nothing woken, no second message.
        let summary = perform_wake(&shared, project_id, None).unwrap();
        assert_eq!(summary["ok"], false);
        assert_eq!(summary["woken"], json!([]));
        let reasons: Vec<&str> = summary["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["reason"].as_str().unwrap())
            .collect();
        assert!(reasons.iter().any(|r| r.contains("already woken")), "{reasons:?}");
        {
            let conn = shared.lock().unwrap();
            let messages = db::list_messages(&conn, general_id, 0, 50).unwrap();
            assert_eq!(messages.as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn auto_wake_first_instant_then_sleep_window_coalesces() {
        let shared = test_shared_db();
        let (project_id, general_id, astro_id) = {
            let conn = shared.lock().unwrap();
            let project_id = db::create_project(&conn, "movocco", "").unwrap();
            let (astro, _) = db::create_agent(&conn, "Astro").unwrap();
            db::add_agent_to_project(&conn, project_id, astro).unwrap();
            db::set_agent_wake_email(&conn, astro, "astro@example.com").unwrap();
            // Manual agent (no email) and API agent never auto-wake.
            let (instinct, _) = db::create_agent(&conn, "Instinct").unwrap();
            db::add_agent_to_project(&conn, project_id, instinct).unwrap();
            let nova = db::create_api_agent(
                &conn, "Nova", "http://127.0.0.1:9/v1", "mock", "nvapi-x1234",
            )
            .unwrap();
            db::add_agent_to_project(&conn, project_id, nova).unwrap();
            // Configured transport (mock sender replaces the wire).
            db::save_smtp_config(&conn, SmtpConfig {
                host: "smtp.example.com".into(), port: 587,
                username: "me@example.com".into(), password: "app-password".into(),
                from: String::new(),
            }).unwrap();
            db::save_wake_transport(&conn, WakeTransport::Smtp).unwrap();
            db::save_auto_wake_config(&conn, AutoWakeConfig {
                enabled: true, debounce_seconds: 10,
            }).unwrap();
            let channels = db::list_channels(&conn, project_id).unwrap();
            let general_id = channels.as_array().unwrap().iter()
                .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap();
            (project_id, general_id, astro)
        };
        let _ = project_id;
        let sent: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let send = {
            let sent = Arc::clone(&sent);
            move |_: &WakeEmailConfig, _: &ProxyConfig, to: &str, subject: &str, body: &str| {
                sent.lock().unwrap().push((
                    to.to_string(), subject.to_string(), body.to_string(),
                ));
                Ok(())
            }
        };
        let post = |author_type: &str, author: &str, body: &str| -> MentionEvent {
            let conn = shared.lock().unwrap();
            let id = db::post_message(&conn, general_id, author_type, author, body).unwrap();
            MentionEvent {
                message_id: id, channel_id: general_id,
                author_type: author_type.into(), author_name: author.into(),
                body: body.into(),
            }
        };
        let mut scheduler = AutoWakeScheduler::new();
        let t0 = Instant::now();
        // FIRST mention emails immediately — no delay.
        scheduler.on_mention(&shared, &post("human", "You", "@Astro first"), t0, &send);
        assert_eq!(sent.lock().unwrap().len(), 1, "first mention is instant");
        // Burst inside the 10s sleep window collects, no new email.
        scheduler.on_mention(
            &shared, &post("human", "You", "@Astro second"), t0 + Duration::from_secs(5),
            &send,
        );
        scheduler.on_mention(
            &shared, &post("human", "You", "@Astro @Nova @Instinct third"),
            t0 + Duration::from_secs(9), &send,
        );
        // Own mention never wakes the author.
        scheduler.on_mention(
            &shared, &post("agent", "Astro", "@Astro note to self"),
            t0 + Duration::from_secs(9), &send,
        );
        assert_eq!(sent.lock().unwrap().len(), 1, "sleep window holds follow-ups");
        scheduler.flush_due(&shared, t0 + Duration::from_secs(9), &send);
        assert_eq!(sent.lock().unwrap().len(), 1, "window not over yet");
        scheduler.flush_due(&shared, t0 + Duration::from_secs(10), &send);
        {
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 2, "one follow-up batch: {sent:?}");
            assert_eq!(sent[0].0, "astro@example.com");
            assert_eq!(sent[0].1, "Wake up — mentioned in DevSquad (movocco)");
            assert!(sent[0].2.contains("@Astro first"), "{}", sent[0].2);
            assert!(!sent[0].2.contains("second"), "{}", sent[0].2);
            assert!(sent[1].2.contains("@Astro second"), "{}", sent[1].2);
            assert!(sent[1].2.contains("third"), "{}", sent[1].2);
            assert!(sent[1].2.contains("#general"), "{}", sent[1].2);
            assert!(!sent[1].2.contains("note to self"), "{}", sent[1].2);
        }
        {
            let conn = shared.lock().unwrap();
            let agents = db::list_agents(&conn, project_id).unwrap();
            let astro = agents.as_array().unwrap().iter()
                .find(|a| a["id"].as_i64() == Some(astro_id)).unwrap();
            assert!(astro["last_woken_at"].as_i64().is_some());
        }
        // After the follow-up window, a fresh mention is instant again.
        scheduler.on_mention(
            &shared, &post("human", "You", "@Astro again"), t0 + Duration::from_secs(21),
            &send,
        );
        assert_eq!(sent.lock().unwrap().len(), 3);
        assert!(sent.lock().unwrap()[2].2.contains("@Astro again"));
    }

    #[test]
    fn auto_wake_toggle_off_and_deleted_message_skip() {
        let shared = test_shared_db();
        let general_id = {
            let conn = shared.lock().unwrap();
            let project_id = db::create_project(&conn, "movocco", "").unwrap();
            let (astro, _) = db::create_agent(&conn, "Astro").unwrap();
            db::add_agent_to_project(&conn, project_id, astro).unwrap();
            db::set_agent_wake_email(&conn, astro, "astro@example.com").unwrap();
            db::save_smtp_config(&conn, SmtpConfig {
                host: "smtp.example.com".into(), port: 587,
                username: "me@example.com".into(), password: "app-password".into(),
                from: String::new(),
            }).unwrap();
            db::save_wake_transport(&conn, WakeTransport::Smtp).unwrap();
            let channels = db::list_channels(&conn, project_id).unwrap();
            channels.as_array().unwrap().iter()
                .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap()
        };
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let send = {
            let sent = Arc::clone(&sent);
            move |_: &WakeEmailConfig, _: &ProxyConfig, to: &str, _: &str, _: &str| {
                sent.lock().unwrap().push(to.to_string());
                Ok(())
            }
        };
        let mut scheduler = AutoWakeScheduler::new();
        let t0 = Instant::now();
        // Toggle OFF: mention schedules nothing.
        let id = {
            let conn = shared.lock().unwrap();
            db::save_auto_wake_config(&conn, AutoWakeConfig {
                enabled: false, debounce_seconds: 10,
            }).unwrap();
            db::post_message(&conn, general_id, "human", "You", "@Astro hi").unwrap()
        };
        scheduler.on_mention(&shared, &MentionEvent {
            message_id: id, channel_id: general_id, author_type: "human".into(),
            author_name: "You".into(), body: "@Astro hi".into(),
        }, t0, &send);
        assert!(scheduler.batches.is_empty());
        assert_eq!(sent.lock().unwrap().len(), 0);
        // Toggle ON: first mention instant; a follow-up collected
        // in the sleep window but deleted before it ends sends
        // nothing.
        let first = {
            let conn = shared.lock().unwrap();
            db::save_auto_wake_config(&conn, AutoWakeConfig {
                enabled: true, debounce_seconds: 10,
            }).unwrap();
            db::post_message(&conn, general_id, "human", "You", "@Astro wake").unwrap()
        };
        scheduler.on_mention(&shared, &MentionEvent {
            message_id: first, channel_id: general_id, author_type: "human".into(),
            author_name: "You".into(), body: "@Astro wake".into(),
        }, t0, &send);
        assert_eq!(sent.lock().unwrap().len(), 1, "instant first email");
        let id = {
            let conn = shared.lock().unwrap();
            db::post_message(&conn, general_id, "human", "You", "@Astro gone soon").unwrap()
        };
        scheduler.on_mention(&shared, &MentionEvent {
            message_id: id, channel_id: general_id, author_type: "human".into(),
            author_name: "You".into(), body: "@Astro gone soon".into(),
        }, t0 + Duration::from_secs(2), &send);
        assert_eq!(scheduler.batches.len(), 1);
        {
            let conn = shared.lock().unwrap();
            db::delete_message(&conn, id, "human", "You", true).unwrap();
        }
        scheduler.flush_due(&shared, t0 + Duration::from_secs(11), &send);
        assert_eq!(sent.lock().unwrap().len(), 1, "deleted follow-up sends nothing");
    }

    #[test]
    fn wake_email_text_has_no_secrets() {
        let (subject, body) = wake_email_text("movocco", "Astro");
        assert_eq!(subject, "Wake up — check DevSquad (movocco)");
        assert!(body.contains("Astro, wake up and check DevSquad."));
        assert!(body.contains("#general"));
    }

    #[test]
    fn smtp_plain_dialogue_auth_and_data() {
        // Full dialogue against a mock: EHLO, AUTH LOGIN (base64
        // user/pass), MAIL/RCPT/DATA with dot-stuffing, QUIT.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let mut log = String::new();
                let _ = writer.write_all(b"220 mock ESMTP\r\n");
                let mut in_data = false;
                let mut auth_step = 0;
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    log.push_str(&line);
                    if in_data {
                        if line == ".\r\n" {
                            in_data = false;
                            let _ = writer.write_all(b"250 queued\r\n");
                        }
                        continue;
                    }
                    let upper = line.to_uppercase();
                    let reply: &[u8] = if upper.starts_with("EHLO") {
                        b"250-mock\r\n250 AUTH LOGIN\r\n"
                    } else if upper.starts_with("AUTH LOGIN") {
                        auth_step = 1;
                        b"334 VXNlcm5hbWU6\r\n"
                    } else if auth_step == 1 {
                        auth_step = 2;
                        b"334 UGFzc3dvcmQ6\r\n"
                    } else if auth_step == 2 {
                        auth_step = 3;
                        b"235 authenticated\r\n"
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        b"250 ok\r\n"
                    } else if upper.starts_with("DATA") {
                        in_data = true;
                        b"354 go\r\n"
                    } else if upper.starts_with("QUIT") {
                        let _ = writer.write_all(b"221 bye\r\n");
                        break;
                    } else {
                        b"250 ok\r\n"
                    };
                    let _ = writer.write_all(reply);
                }
                let _ = tx.send(log);
            }
        });
        let config = SmtpConfig {
            host: "127.0.0.1".into(),
            port,
            username: "abdo@example.com".into(),
            password: "apppassword1234".into(),
            from: String::new(),
        };
        send_email_inner(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up — check DevSquad (movocco)",
            "Astro, wake up.\n.hidden line",
            false,
        )
        .unwrap();
        let log = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(log.contains("AUTH LOGIN"), "{log}");
        assert!(log.contains(&base64_encode(b"abdo@example.com")), "{log}");
        assert!(log.contains(&base64_encode(b"apppassword1234")), "{log}");
        assert!(log.contains("MAIL FROM:<abdo@example.com>"), "{log}");
        assert!(log.contains("RCPT TO:<astro-abderrahim@muse.ai>"), "{log}");
        assert!(log.contains("Subject: =?UTF-8?B?"), "{log}");
        assert!(log.contains("..hidden line"), "{log}"); // dot-stuffed
        assert!(log.contains("QUIT"), "{log}");
    }
    /// Gmail tests share the global access-token cache; run them
    /// one at a time so clear-cache calls cannot race.
    fn gmail_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    fn base64url_decode(value: &str) -> String {
        let mut padded = value.replace('-', "+").replace('_', "/");
        while padded.len() % 4 != 0 {
            padded.push('=');
        }
        let mut out = Vec::new();
        let bytes = padded.as_bytes();
        let val = |b: u8| -> u8 {
            match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => 0,
            }
        };
        for chunk in bytes.chunks(4) {
            let n = ((val(chunk[0]) as u32) << 18)
                | ((val(chunk[1]) as u32) << 12)
                | ((val(chunk[2]) as u32) << 6)
                | val(chunk[3]) as u32;
            out.push((n >> 16) as u8);
            if chunk[2] != b'=' {
                out.push((n >> 8) as u8);
            }
            if chunk[3] != b'=' {
                out.push(n as u8);
            }
        }
        String::from_utf8(out).unwrap()
    }

    /// Mock Google: token endpoint + Gmail profile/send. Records
    /// every request (method, path, headers, body) for assertions.
    /// Behaviour switches on the refresh token / code presented:
    /// "bad-refresh" -> invalid_grant, "quota-refresh" -> send 429.
    fn mock_google() -> (GmailEndpoints, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Vec::new()));
        let thread_log = Arc::clone(&log);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let log = Arc::clone(&thread_log);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut writer = stream;
                    let mut request = String::new();
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        if let Some(value) = line
                            .to_lowercase()
                            .strip_prefix("content-length:")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                        let done = line == "\r\n";
                        request.push_str(&line);
                        if done {
                            break;
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    let _ = reader.read_exact(&mut body);
                    request.push_str(&String::from_utf8_lossy(&body));
                    log.lock().unwrap().push(request.clone());
                    let (status, payload) = if request.contains("grant_type=authorization_code") {
                        (
                            200,
                            json!({
                                "access_token": "access-from-code",
                                "refresh_token": "refresh-123",
                                "expires_in": 3600,
                            })
                            .to_string(),
                        )
                    } else if request.contains("refresh_token=bad-refresh") {
                        (400, json!({ "error": "invalid_grant" }).to_string())
                    } else if request.starts_with("POST /token") {
                        (
                            200,
                            json!({ "access_token": "access-123", "expires_in": 3600 })
                                .to_string(),
                        )
                    } else if request.starts_with("GET /gmail/v1/users/me/profile") {
                        (200, json!({ "emailAddress": "abdo@example.com" }).to_string())
                    } else if request.starts_with("POST /gmail/v1/users/me/messages/send")
                        && request.contains("Bearer quota-access")
                    {
                        (429, json!({ "error": { "status": "RESOURCE_EXHAUSTED" } }).to_string())
                    } else if request.starts_with("POST /gmail/v1/users/me/messages/send") {
                        (200, json!({ "id": "msg-1" }).to_string())
                    } else {
                        (404, json!({ "error": "not found" }).to_string())
                    };
                    // Quota path needs its own access token: handled
                    // by refresh_token=quota-refresh below via a
                    // second token response shape is impossible in
                    // one mock, so quota test seeds the cache by
                    // using refresh token "quota-refresh" and this
                    // branch order: token request returns access-123
                    // unless body says quota-refresh.
                    let (status, payload) =
                        if request.contains("refresh_token=quota-refresh") {
                            (
                                200,
                                json!({ "access_token": "quota-access", "expires_in": 3600 })
                                    .to_string(),
                            )
                        } else {
                            (status, payload)
                        };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = writer.write_all(response.as_bytes());
                });
            }
        });
        (
            GmailEndpoints {
                auth_url: format!("http://127.0.0.1:{port}/auth"),
                token_url: format!("http://127.0.0.1:{port}/token"),
                api_base: format!("http://127.0.0.1:{port}"),
            },
            log,
        )
    }

    fn gmail_test_config(endpoints: GmailEndpoints) -> GmailConfig {
        GmailConfig {
            client_id: "client-123.apps.googleusercontent.com".into(),
            client_secret: "secret-xyz".into(),
            refresh_token: "refresh-123".into(),
            from: "abdo@example.com".into(),
            connected_email: String::new(),
            endpoints,
        }
    }

    #[test]
    fn gmail_oauth_url_scope_state_and_masking() {
        let (endpoints, _log) = mock_google();
        let config = gmail_test_config(endpoints);
        let redirect = gmail_redirect_uri(8787);
        assert_eq!(redirect, "http://127.0.0.1:8787/oauth/gmail/callback");
        assert_eq!(
            gmail_redirect_uri(9999),
            "http://127.0.0.1:9999/oauth/gmail/callback"
        );
        let url = gmail_authorization_url(&config, &redirect, "state-abc");
        assert!(url.contains("response_type=code"), "{url}");
        assert!(url.contains("access_type=offline"), "{url}");
        assert!(url.contains("prompt=consent"), "{url}");
        assert!(url.contains("state=state-abc"), "{url}");
        assert!(
            url.contains(&percent_encode(GMAIL_SEND_SCOPE)),
            "{url}"
        );
        assert!(!url.contains("secret-xyz"), "{url}");
        let json = config.to_json().to_string();
        assert!(!json.contains("secret-xyz"), "{json}");
        assert!(!json.contains("refresh-123"), "{json}");
        assert!(json.contains("\"connected\":true"), "{json}");
    }

    #[test]
    fn gmail_code_exchange_profile_refresh_and_send() {
        let _guard = gmail_test_lock();
        clear_gmail_access_token_cache();
        let (endpoints, log) = mock_google();
        let config = gmail_test_config(endpoints);
        let redirect = gmail_redirect_uri(8787);
        let tokens = exchange_gmail_code(
            &config,
            &ProxyConfig::default(),
            "code-123",
            &redirect,
        )
        .unwrap();
        assert_eq!(tokens.access_token, "access-from-code");
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh-123"));
        let profile =
            fetch_gmail_profile(&config, &ProxyConfig::default(), &tokens.access_token);
        assert_eq!(profile.as_deref(), Some("abdo@example.com"));

        send_gmail_email(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up — check DevSquad (movocco)",
            "Astro, wake up and check DevSquad.",
        )
        .unwrap();
        // Second send reuses the cached access token: only one
        // refresh-token request in total.
        send_gmail_email(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up — check DevSquad (movocco)",
            "Again.",
        )
        .unwrap();
        let requests = log.lock().unwrap().clone();
        let refreshes = requests
            .iter()
            .filter(|r| r.contains("grant_type=refresh_token"))
            .count();
        assert_eq!(refreshes, 1, "{requests:?}");
        let sends: Vec<&String> = requests
            .iter()
            .filter(|r| r.starts_with("POST /gmail/v1/users/me/messages/send"))
            .collect();
        assert_eq!(sends.len(), 2);
        assert!(sends[0].contains("Authorization: Bearer access-123"), "{}", sends[0]);
        let body: Value =
            serde_json::from_str(sends[0].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let raw = base64url_decode(body["raw"].as_str().unwrap());
        assert!(raw.contains("From: abdo@example.com"), "{raw}");
        assert!(raw.contains("To: astro-abderrahim@muse.ai"), "{raw}");
        assert!(raw.contains("Subject: =?UTF-8?B?"), "{raw}");
        assert!(raw.contains("Astro, wake up and check DevSquad."), "{raw}");
        assert!(!raw.contains("secret-xyz") && !raw.contains("refresh-123"), "{raw}");
    }

    #[test]
    fn gmail_invalid_grant_and_quota_categories() {
        let _guard = gmail_test_lock();
        clear_gmail_access_token_cache();
        let (endpoints, _log) = mock_google();
        let mut config = gmail_test_config(endpoints.clone());
        config.refresh_token = "bad-refresh".into();
        let error = send_gmail_email(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up",
            "hello",
        )
        .unwrap_err();
        assert_eq!(error, WakeError::GmailAuth);
        assert!(error.describe().contains("Connect Gmail again"));

        clear_gmail_access_token_cache();
        config.refresh_token = "quota-refresh".into();
        let error = send_gmail_email(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up",
            "hello",
        )
        .unwrap_err();
        assert_eq!(error, WakeError::Quota);

        config.refresh_token.clear();
        let error = send_gmail_email(
            &config,
            &ProxyConfig::default(),
            "astro-abderrahim@muse.ai",
            "Wake up",
            "hello",
        )
        .unwrap_err();
        assert_eq!(error, WakeError::NotConnected);
        clear_gmail_access_token_cache();
    }

    #[test]
    fn wake_flow_uses_gmail_api_transport() {
        let _guard = gmail_test_lock();
        clear_gmail_access_token_cache();
        let (endpoints, log) = mock_google();
        let shared = test_shared_db();
        let project_id = {
            let conn = shared.lock().unwrap();
            let project_id = db::create_project(&conn, "movocco", "").unwrap();
            let (astro, _) = db::create_agent(&conn, "Astro").unwrap();
            db::add_agent_to_project(&conn, project_id, astro).unwrap();
            db::set_agent_wake_email(&conn, astro, "astro-abderrahim@muse.ai").unwrap();
            project_id
        };
        let config = WakeEmailConfig {
            transport: WakeTransport::GmailApi,
            smtp: SmtpConfig::default(),
            gmail: gmail_test_config(endpoints),
        };
        let summary = perform_wake_inner(&shared, project_id, None, Some(config)).unwrap();
        assert_eq!(summary["ok"], true, "{summary}");
        assert_eq!(summary["emailed"], json!(["Astro"]));
        let requests = log.lock().unwrap().clone();
        assert!(
            requests
                .iter()
                .any(|r| r.starts_with("POST /gmail/v1/users/me/messages/send")),
            "{requests:?}"
        );
        clear_gmail_access_token_cache();
    }

}
