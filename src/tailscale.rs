//! Tailscale status + start button (v0.8.15).
//!
//! After a PC restart or a proxy/no-proxy switch, `tailscaled` can be
//! stopped or stuck "starting" (NoState) and DevSquad is unreachable
//! through the funnel until someone runs terminal commands. Settings
//! → Connection now shows the Tailscale state and a "Start Tailscale"
//! button so the owner can fix that from the admin UI.
//!
//! Safety rules:
//! - Fixed commands only, executed directly (no shell, no user input
//!   in argv), stdin closed so nothing can hang on a password prompt.
//! - Every command has a hard timeout; the request never hangs.
//! - No sudo: `tailscale up` first; if the daemon is down, one
//!   unprivileged `systemctl start tailscaled` attempt (polkit may
//!   allow it, may not — either way the result is reported honestly).
//! - The app never edits `/etc/default/tailscaled` (that needs sudo);
//!   the UI help text explains the proxy lines instead.
//! - Output is sanitised and truncated before it reaches the UI.
//!   A `tailscale up` login URL is shown on purpose: it is the
//!   owner's own auth link and he needs to open it.

use crate::proxy::ProxyConfig;
use serde_json::{json, Value};
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const STATUS_TIMEOUT: Duration = Duration::from_secs(8);
pub const UP_TIMEOUT: Duration = Duration::from_secs(20);
pub const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DETAIL_CHARS: usize = 2000;

/// The only commands this module can ever run. No user input.
pub fn status_command() -> (&'static str, &'static [&'static str]) {
    ("tailscale", &["status", "--json"])
}
pub fn funnel_command() -> (&'static str, &'static [&'static str]) {
    ("tailscale", &["funnel", "status"])
}
pub fn up_command() -> (&'static str, &'static [&'static str]) {
    ("tailscale", &["up"])
}
pub fn systemctl_start_command() -> (&'static str, &'static [&'static str]) {
    ("systemctl", &["start", "tailscaled"])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub spawn_error: Option<String>,
}

impl CommandResult {
    fn combined(&self) -> String {
        let mut text = self.stdout.clone();
        if !self.stderr.trim().is_empty() {
            if !text.trim().is_empty() {
                text.push('\n');
            }
            text.push_str(&self.stderr);
        }
        text
    }
}

/// Run one fixed command with a hard timeout. stdin is closed, so a
/// password prompt can never hang the request; on timeout the child
/// is killed.
pub fn run_fixed(program: &str, args: &[&str], timeout: Duration) -> CommandResult {
    run_fixed_env(program, args, timeout, &[])
}

/// Same, with explicit environment overrides: `Some(value)` sets a
/// variable, `None` removes it from the child environment.
pub fn run_fixed_env(
    program: &str,
    args: &[&str],
    timeout: Duration,
    env: &[(String, Option<String>)],
) -> CommandResult {
    let mut command = Command::new(program);
    command.args(args);
    for (key, value) in env {
        match value {
            Some(value) => {
                command.env(key, value);
            }
            None => {
                command.env_remove(key);
            }
        }
    }
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            return CommandResult {
                success: false,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                spawn_error: Some(e.to_string()),
            };
        }
    };
    // Drain both pipes on threads so a chatty child cannot deadlock.
    let mut out_pipe = child.stdout.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(pipe) = out_pipe.as_mut() {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });
    let mut err_pipe = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut buf = String::new();
        if let Some(pipe) = err_pipe.as_mut() {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let (success, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.success(), false),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break (false, true);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break (false, false),
        }
    };
    CommandResult {
        success,
        stdout: out_thread.join().unwrap_or_default(),
        stderr: err_thread.join().unwrap_or_default(),
        timed_out,
        spawn_error: None,
    }
}

/// Redact anything key-shaped and truncate, before output reaches
/// the UI. Login URLs (`https://login.tailscale.com/…`) are kept:
/// the owner needs to open his own auth link.
pub fn sanitise(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    for token in text.split_inclusive(|c: char| c.is_whitespace()) {
        let trimmed = token.trim();
        if trimmed.starts_with("tskey-") || trimmed.to_ascii_lowercase().contains("tskey-") {
            cleaned.push_str("[redacted]");
            if token.ends_with(|c: char| c.is_whitespace()) {
                cleaned.push(' ');
            }
        } else {
            cleaned.push_str(token);
        }
    }
    let cleaned = cleaned.trim().to_string();
    if cleaned.chars().count() > MAX_DETAIL_CHARS {
        let cut: String = cleaned.chars().take(MAX_DETAIL_CHARS).collect();
        format!("{cut}…")
    } else {
        cleaned
    }
}

/// Find a Tailscale login URL in command output, if present.
pub fn extract_login_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '<' | '>'));
        if token.starts_with("https://login.tailscale.com/") {
            return Some(token.to_string());
        }
    }
    None
}

/// Funnel/serve ports mentioned in `tailscale funnel status` output.
pub fn parse_funnel_ports(text: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = Vec::new();
    for token in text.split(|c: char| !(c.is_ascii_digit() || c == ':')) {
        if let Some((_, port)) = token.rsplit_once(':') {
            if let Ok(port) = port.parse::<u16>() {
                if [443, 8443, 10000].contains(&port) && !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }
    ports.sort_unstable();
    ports
}

/// Environment for Tailscale commands, from the owner's Settings
/// proxy choice — the same proxy DevSquad itself uses. Proxy mode
/// passes the saved host/port; direct mode explicitly clears every
/// proxy variable so nothing inherited leaks in.
pub fn tailscale_proxy_env(config: &ProxyConfig) -> Vec<(String, Option<String>)> {
    let keys = ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"];
    match config.proxy_url() {
        Some(url) => keys
            .iter()
            .map(|key| (key.to_string(), Some(url.clone())))
            .collect(),
        None => keys.iter().map(|key| (key.to_string(), None)).collect(),
    }
}

pub fn proxy_mode_label(config: &ProxyConfig) -> String {
    match config.proxy_url() {
        Some(url) => format!("Use proxy ({url})"),
        None => "No proxy — direct".to_string(),
    }
}

/// Active (uncommented) proxy in `/etc/default/tailscaled` content,
/// if any. Returns the value with any credentials stripped.
pub fn parse_daemon_proxy(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        for key in ["HTTPS_PROXY=", "HTTP_PROXY=", "https_proxy=", "http_proxy="] {
            if let Some(value) = line.strip_prefix(key) {
                let value = value.trim().trim_matches(|c| matches!(c, '"' | '\''));
                if value.is_empty() {
                    continue;
                }
                // Strip scheme + any userinfo; keep host:port only.
                let host_port = value
                    .split("://")
                    .last()
                    .unwrap_or(value)
                    .rsplit('@')
                    .next()
                    .unwrap_or(value)
                    .trim_end_matches('/');
                return Some(host_port.to_string());
            }
        }
    }
    None
}

/// Honest mismatch check: `tailscaled` reads its proxy from
/// `/etc/default/tailscaled` when the service starts, so env vars
/// on `tailscale up` may not override the daemon's own proxy. If
/// the daemon config disagrees with the Settings choice, say so
/// with the exact fix instead of silently using the wrong proxy.
pub fn proxy_mismatch_warning(
    config: &ProxyConfig,
    daemon_proxy: Option<&str>,
    daemon_config_readable: bool,
) -> Option<String> {
    if !daemon_config_readable {
        return Some(
            "Could not read /etc/default/tailscaled, so the daemon proxy could not be checked against your Settings choice. The daemon reads that file at service start; env on tailscale up may not override it."
                .into(),
        );
    }
    match (config.proxy_url(), daemon_proxy) {
        (Some(url), None) => Some(format!(
            "Mismatch: Settings says Use proxy ({url}) but /etc/default/tailscaled has no active proxy lines, and the daemon reads that file at service start. Fix: uncomment the HTTP_PROXY/HTTPS_PROXY lines there (same address), then sudo systemctl restart tailscaled."
        )),
        (Some(url), Some(daemon)) => {
            let settings_host_port = url.split("://").last().unwrap_or(&url);
            if settings_host_port == daemon {
                None
            } else {
                Some(format!(
                    "Mismatch: Settings proxy is {settings_host_port} but /etc/default/tailscaled uses {daemon}, and the daemon reads that file at service start. Fix: make the HTTP_PROXY/HTTPS_PROXY lines there match Settings, then sudo systemctl restart tailscaled."
                ))
            }
        }
        (None, Some(daemon)) => Some(format!(
            "Mismatch: Settings says No proxy — direct but /etc/default/tailscaled still has an active proxy ({daemon}), and the daemon reads that file at service start. Fix: comment out the HTTP_PROXY/HTTPS_PROXY lines there, then sudo systemctl restart tailscaled."
        )),
        (None, None) => None,
    }
}

fn daemon_proxy() -> (Option<String>, bool) {
    match std::fs::read_to_string("/etc/default/tailscaled") {
        Ok(text) => (parse_daemon_proxy(&text), true),
        Err(_) => (None, false),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleStatus {
    pub installed: bool,
    /// running | stopped | starting | needs_login | unknown | not_installed
    pub state: String,
    pub running: bool,
    pub dns_name: Option<String>,
    pub ips: Vec<String>,
    pub funnel_ports: Vec<u16>,
    pub message: String,
    pub detail: String,
    pub proxy_mode: String,
    pub daemon_proxy: Option<String>,
    pub proxy_warning: Option<String>,
}

impl TailscaleStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "installed": self.installed,
            "state": self.state,
            "running": self.running,
            "dns_name": self.dns_name,
            "ips": self.ips,
            "funnel_ports": self.funnel_ports,
            "message": self.message,
            "detail": self.detail,
            "proxy_mode": self.proxy_mode,
            "daemon_proxy": self.daemon_proxy,
            "proxy_warning": self.proxy_warning,
        })
    }
}

/// Parse `tailscale status --json` output. Pure, so it is unit
/// tested without a real Tailscale install.
pub fn parse_status(result: &CommandResult) -> TailscaleStatus {
    if let Some(error) = &result.spawn_error {
        let not_found = error.contains("No such file") || error.contains("not found");
        return TailscaleStatus {
            installed: !not_found,
            state: if not_found { "not_installed" } else { "unknown" }.into(),
            running: false,
            dns_name: None,
            ips: Vec::new(),
            funnel_ports: Vec::new(),
            message: if not_found {
                "Tailscale is not installed (no `tailscale` command found).".into()
            } else {
                format!("Could not run `tailscale status`: {error}")
            },
            detail: String::new(),
            proxy_mode: String::new(),
            daemon_proxy: None,
            proxy_warning: None,
        };
    }
    if result.timed_out {
        return TailscaleStatus {
            installed: true,
            state: "starting".into(),
            running: false,
            dns_name: None,
            ips: Vec::new(),
            funnel_ports: Vec::new(),
            message: "Tailscale did not answer in time — it may still be starting. Wait a few seconds and check again.".into(),
            detail: sanitise(&result.combined()),
            proxy_mode: String::new(),
            daemon_proxy: None,
            proxy_warning: None,
        };
    }
    let parsed: Option<Value> = serde_json::from_str(&result.stdout).ok();
    if let Some(value) = parsed {
        let backend = value
            .get("BackendState")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (state, message) = match backend {
            "Running" => ("running", "Tailscale is running."),
            "Stopped" => ("stopped", "Tailscale is stopped. Press Start Tailscale."),
            "Starting" | "NoState" => (
                "starting",
                "Tailscale is starting. Wait a few seconds and check again.",
            ),
            "NeedsLogin" | "NeedsMachineAuth" => (
                "needs_login",
                "Tailscale needs login/approval. Press Start Tailscale and open the link it shows.",
            ),
            _ => ("unknown", "Tailscale state is unknown. Press Start Tailscale or check again."),
        };
        let dns_name = value
            .get("Self")
            .and_then(|s| s.get("DNSName"))
            .and_then(Value::as_str)
            .map(|s| s.trim_end_matches('.').to_string())
            .filter(|s| !s.is_empty());
        let ips = value
            .get("Self")
            .and_then(|s| s.get("TailscaleIPs"))
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        return TailscaleStatus {
            installed: true,
            state: state.into(),
            running: backend == "Running",
            dns_name,
            ips,
            funnel_ports: Vec::new(),
            message: message.into(),
            detail: String::new(),
            proxy_mode: String::new(),
            daemon_proxy: None,
            proxy_warning: None,
        };
    }
    // No JSON: daemon down or an error message. Classify honestly.
    let text = result.combined();
    let lower = text.to_ascii_lowercase();
    let (state, message) = if lower.contains("failed to connect")
        || lower.contains("is tailscaled running")
        || lower.contains("connection refused")
    {
        (
            "stopped",
            "Tailscale daemon (tailscaled) is not running. Press Start Tailscale.",
        )
    } else if lower.contains("starting") || lower.contains("nostate") {
        (
            "starting",
            "Tailscale is starting. Wait a few seconds and check again.",
        )
    } else {
        (
            "unknown",
            "Could not read Tailscale status. Press Start Tailscale or check again.",
        )
    };
    TailscaleStatus {
        installed: true,
        state: state.into(),
        running: false,
        dns_name: None,
        ips: Vec::new(),
        funnel_ports: Vec::new(),
        message: message.into(),
        detail: sanitise(&text),
        proxy_mode: String::new(),
        daemon_proxy: None,
        proxy_warning: None,
    }
}

/// Fallback for Tailscale CLIs without `status --json`: parse the
/// plain peer list. First line is this machine: IP, name, …
pub fn parse_status_text(result: &CommandResult) -> TailscaleStatus {
    let text = result.combined();
    let lower = text.to_ascii_lowercase();
    if result.success && !text.trim().is_empty()
        && !lower.contains("logged out") && !lower.contains("stopped")
    {
        let first = text.lines().next().unwrap_or("");
        let mut fields = first.split_whitespace();
        let ip = fields.next().map(str::to_string);
        let name = fields.next().map(str::to_string);
        return TailscaleStatus {
            installed: true,
            state: "running".into(),
            running: true,
            dns_name: name,
            ips: ip.into_iter().collect(),
            funnel_ports: Vec::new(),
            message: "Tailscale is running.".into(),
            detail: String::new(),
            proxy_mode: String::new(),
            daemon_proxy: None,
            proxy_warning: None,
        };
    }
    parse_status(result)
}

/// Current status, including funnel ports when running. Commands
/// run with the owner's Settings proxy choice applied.
pub fn status(config: &ProxyConfig) -> TailscaleStatus {
    let env = tailscale_proxy_env(config);
    let (program, args) = status_command();
    let mut status = parse_status(&run_fixed_env(program, args, STATUS_TIMEOUT, &env));
    if status.state == "unknown" && status.installed {
        // Older CLI without --json: plain status fallback.
        let plain = run_fixed_env("tailscale", &["status"], STATUS_TIMEOUT, &env);
        let fallback = parse_status_text(&plain);
        if fallback.running {
            status = fallback;
        }
    }
    if status.running {
        let (program, args) = funnel_command();
        let funnel = run_fixed_env(program, args, STATUS_TIMEOUT, &env);
        if funnel.success {
            status.funnel_ports = parse_funnel_ports(&funnel.combined());
        }
    }
    let (daemon, readable) = daemon_proxy();
    status.proxy_warning = proxy_mismatch_warning(config, daemon.as_deref(), readable);
    status.daemon_proxy = daemon;
    status.proxy_mode = proxy_mode_label(config);
    status
}

/// Start Tailscale: `tailscale up`, and if the daemon is down one
/// unprivileged `systemctl start tailscaled` attempt, then `up`
/// again. Never sudo, never hangs, honest result either way.
pub fn start(config: &ProxyConfig) -> Value {
    let env = tailscale_proxy_env(config);
    let before = status(config);
    if before.running {
        return json!({
            "ok": true,
            "message": format!("Tailscale is already running. Proxy choice applied: {}.", proxy_mode_label(config)),
            "login_url": Value::Null,
            "detail": "",
            "status": before.to_json(),
        });
    }
    if !before.installed {
        return json!({
            "ok": false,
            "message": before.message,
            "login_url": Value::Null,
            "detail": "",
            "status": before.to_json(),
        });
    }

    let mut notes: Vec<String> = Vec::new();
    let (program, args) = up_command();
    let mut up = run_fixed_env(program, args, UP_TIMEOUT, &env);
    if !up.success {
        let text = up.combined().to_ascii_lowercase();
        let daemon_down = up.timed_out
            || text.contains("failed to connect")
            || text.contains("is tailscaled running")
            || text.contains("connection refused");
        if daemon_down {
            notes.push("tailscaled was not answering; tried starting it with systemctl (no sudo).".into());
            let (program, args) = systemctl_start_command();
            let systemctl = run_fixed(program, args, SYSTEMCTL_TIMEOUT);
            if systemctl.success {
                notes.push("systemctl start tailscaled succeeded.".into());
                std::thread::sleep(Duration::from_millis(1500));
                let (program, args) = up_command();
                up = run_fixed_env(program, args, UP_TIMEOUT, &env);
            } else {
                notes.push(format!(
                    "systemctl could not start tailscaled without sudo{}. Start it once in a terminal: sudo systemctl start tailscaled — then press Start Tailscale again.",
                    if systemctl.timed_out { " (timed out)" } else { "" }
                ));
            }
        }
    }

    let after = status(config);
    let login_url = extract_login_url(&up.combined());
    let ok = after.running || up.success;
    let message = if after.running {
        format!("Tailscale is running now. Proxy choice applied: {}.", proxy_mode_label(config))
    } else if let Some(url) = &login_url {
        format!("Tailscale needs login: open {url} and approve, then check status.")
    } else if up.timed_out {
        "tailscale up timed out — it may still be starting. Wait a few seconds and check status.".into()
    } else if up.success {
        "tailscale up finished. Check status to confirm.".into()
    } else {
        "Could not start Tailscale from here. See the detail below; the terminal fallback is: sudo systemctl start tailscaled && tailscale up".into()
    };
    let mut detail = notes.join("\n");
    let up_detail = sanitise(&up.combined());
    if !up_detail.is_empty() {
        if !detail.is_empty() {
            detail.push('\n');
        }
        detail.push_str(&up_detail);
    }
    json!({
        "ok": ok,
        "message": message,
        "login_url": login_url,
        "detail": sanitise(&detail),
        "status": after.to_json(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(success: bool, stdout: &str, stderr: &str) -> CommandResult {
        CommandResult {
            success,
            stdout: stdout.into(),
            stderr: stderr.into(),
            timed_out: false,
            spawn_error: None,
        }
    }

    #[test]
    fn commands_are_fixed_with_no_user_input() {
        assert_eq!(status_command(), ("tailscale", &["status", "--json"][..]));
        assert_eq!(up_command(), ("tailscale", &["up"][..]));
        assert_eq!(
            systemctl_start_command(),
            ("systemctl", &["start", "tailscaled"][..])
        );
        for (program, args) in [
            status_command(),
            funnel_command(),
            up_command(),
            systemctl_start_command(),
        ] {
            assert!(!program.contains(|c| matches!(c, ';' | '|' | '&' | '$' | '`')));
            for arg in args {
                assert!(!arg.contains(|c| matches!(c, ';' | '|' | '&' | '$' | '`' | ' ')));
            }
        }
    }

    #[test]
    fn parse_running_status_json() {
        let status = parse_status(&result(
            true,
            r#"{"BackendState":"Running","Self":{"DNSName":"bng-hp.example.ts.net.","TailscaleIPs":["100.1.2.3"]}}"#,
            "",
        ));
        assert!(status.running);
        assert_eq!(status.state, "running");
        assert_eq!(status.dns_name.as_deref(), Some("bng-hp.example.ts.net"));
        assert_eq!(status.ips, vec!["100.1.2.3"]);
    }

    #[test]
    fn parse_stopped_starting_and_login_states() {
        for (backend, state) in [
            ("Stopped", "stopped"),
            ("Starting", "starting"),
            ("NoState", "starting"),
            ("NeedsLogin", "needs_login"),
        ] {
            let json_text = format!(r#"{{"BackendState":"{backend}"}}"#);
            let status = parse_status(&result(true, &json_text, ""));
            assert_eq!(status.state, state, "{backend}");
            assert!(!status.running);
        }
    }

    #[test]
    fn parse_daemon_down_and_not_installed() {
        let down = parse_status(&result(
            false,
            "",
            "failed to connect to local tailscaled; is Tailscale running?",
        ));
        assert_eq!(down.state, "stopped");
        assert!(down.installed);

        let missing = parse_status(&CommandResult {
            success: false,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
            spawn_error: Some("No such file or directory (os error 2)".into()),
        });
        assert_eq!(missing.state, "not_installed");
        assert!(!missing.installed);
    }

    #[test]
    fn timeout_is_starting_not_a_hang() {
        // A command that outlives its budget is killed and reported.
        let slow = run_fixed("sleep", &["5"], Duration::from_millis(200));
        assert!(slow.timed_out);
        assert!(!slow.success);
        let status = parse_status(&CommandResult {
            timed_out: true,
            ..result(false, "", "")
        });
        assert_eq!(status.state, "starting");
    }

    #[test]
    fn sanitise_redacts_keys_but_keeps_login_url() {
        let text = "auth tskey-api-SECRET123 open https://login.tailscale.com/a/abc123 to continue";
        let cleaned = sanitise(text);
        assert!(!cleaned.contains("SECRET123"));
        assert!(cleaned.contains("https://login.tailscale.com/a/abc123"));
        assert_eq!(
            extract_login_url(text).as_deref(),
            Some("https://login.tailscale.com/a/abc123")
        );
        assert_eq!(extract_login_url("no link here"), None);
    }

    #[test]
    fn proxy_mode_maps_to_command_env() {
        let proxy = ProxyConfig { enabled: true, host: "192.168.1.101".into(), port: 8080 };
        let env = tailscale_proxy_env(&proxy);
        assert_eq!(env.len(), 4);
        for (key, value) in &env {
            assert!(key.to_ascii_lowercase().ends_with("proxy"), "{key}");
            assert_eq!(value.as_deref(), Some("http://192.168.1.101:8080"));
        }
        assert_eq!(proxy_mode_label(&proxy), "Use proxy (http://192.168.1.101:8080)");

        let direct = ProxyConfig { enabled: false, host: "192.168.1.101".into(), port: 8080 };
        let env = tailscale_proxy_env(&direct);
        assert!(env.iter().all(|(_, value)| value.is_none()),
            "direct mode clears every proxy variable");
        assert_eq!(proxy_mode_label(&direct), "No proxy — direct");
    }

    #[test]
    fn daemon_proxy_parsing_and_mismatch_warnings() {
        assert_eq!(
            parse_daemon_proxy("HTTPS_PROXY=http://192.168.1.101:8080\n"),
            Some("192.168.1.101:8080".into())
        );
        assert_eq!(parse_daemon_proxy("#HTTPS_PROXY=http://192.168.1.101:8080\n"), None);
        assert_eq!(
            parse_daemon_proxy("HTTP_PROXY=http://user:pass@10.0.0.2:3128/\n"),
            Some("10.0.0.2:3128".into()),
            "credentials stripped"
        );

        let proxy = ProxyConfig { enabled: true, host: "192.168.1.101".into(), port: 8080 };
        let direct = ProxyConfig { enabled: false, ..proxy.clone() };
        assert!(proxy_mismatch_warning(&proxy, Some("192.168.1.101:8080"), true).is_none());
        assert!(proxy_mismatch_warning(&direct, None, true).is_none());
        let warn = proxy_mismatch_warning(&proxy, None, true).unwrap();
        assert!(warn.contains("uncomment") && warn.contains("restart tailscaled"));
        let warn = proxy_mismatch_warning(&direct, Some("192.168.1.101:8080"), true).unwrap();
        assert!(warn.contains("comment out") && warn.contains("restart tailscaled"));
        let warn = proxy_mismatch_warning(&proxy, Some("10.0.0.2:3128"), true).unwrap();
        assert!(warn.contains("10.0.0.2:3128") && warn.contains("192.168.1.101:8080"));
        assert!(proxy_mismatch_warning(&proxy, None, false)
            .unwrap()
            .contains("Could not read"));
    }

    #[test]
    fn plain_status_text_fallback() {
        let status = parse_status_text(&result(
            true,
            "100.1.2.3  bng-hp  owner@  linux  -\n100.4.5.6  phone  owner@  android  active",
            "",
        ));
        assert!(status.running);
        assert_eq!(status.dns_name.as_deref(), Some("bng-hp"));
        assert_eq!(status.ips, vec!["100.1.2.3"]);
        assert!(!parse_status_text(&result(false, "", "Logged out.")).running);
    }

    #[test]
    fn funnel_ports_are_extracted() {
        let text = "https://bng-hp.example.ts.net:8443 (Funnel on)\nhttps://bng-hp.example.ts.net:10000 (Funnel on)";
        assert_eq!(parse_funnel_ports(text), vec![8443, 10000]);
        assert!(parse_funnel_ports("No serve config").is_empty());
    }
}
