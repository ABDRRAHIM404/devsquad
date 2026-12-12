//! Literal wake-up (v0.5.0): the 🔔 button actually sends a request
//! to each agent instead of Abderrahim telling them outside DevSquad.
//!
//! - API assistants are woken directly: the wake message @mentions
//!   them in #general, which is exactly their trigger.
//! - External agents with a wake email address are woken by
//!   email: DevSquad sends from Abderrahim's own Gmail (SMTP +
//!   App Password) to that address. Astro's mailbox
//!   (astro-abderrahim@muse.ai) treats mail from his verified
//!   Gmail as his instruction, so the button literally wakes him,
//!   zero idle polling tokens.
//! - External agents with NO wake path (for example Instinct,
//!   who has no email address and no inbound programmatic path)
//!   are labelled Manual: the button posts the #general call and
//!   they see it on their next check, or Abderrahim tells them
//!   outside. The UI says so honestly instead of pretending.
//!
//! The SMTP client here is deliberately minimal: optional HTTP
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
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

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
                "wake email is not set up — add your Gmail + App Password in ⚙ Settings".into()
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
    let mut message = format!(
        "From: {from}\r\nTo: {to}\r\nSubject: {}\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\n",
        encode_header(subject)
    );
    for line in body.lines() {
        // Dot-stuffing: a leading dot would end DATA early.
        if line.starts_with('.') {
            message.push('.');
        }
        message.push_str(line);
        message.push_str("\r\n");
    }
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
    // Gather under the lock; send email without it (SMTP can take
    // seconds and chat polling must not stall).
    let (project_name, general_id, targets, smtp, proxy) = {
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
        let smtp = db::get_smtp_config(&conn)?;
        let proxy = db::get_proxy_config(&conn).unwrap_or_default();
        (project_name, general_id, targets, smtp, proxy)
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
        if !smtp.is_configured() {
            skipped.push(json!({
                "name": target.name,
                "reason": WakeError::NotConfigured.describe(),
            }));
            continue;
        }
        let (subject, body) = wake_email_text(&project_name, &target.name);
        match send_email(&smtp, &proxy, &target.wake_email, &subject, &body) {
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
}
