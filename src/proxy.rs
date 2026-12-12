//! Outbound proxy configuration (v0.3.6).
//!
//! DevSquad itself only listens locally, but future API agents (for
//! example a free NVIDIA NIM agent) will make outbound HTTPS calls
//! from this PC. At home the PC's internet comes through the phone's
//! EveryProxy app — an HTTP proxy like `192.168.1.101:8080` whose IP
//! changes — and outside home there is no proxy at all. So the proxy
//! is a user setting (Settings dialog in the admin UI), stored in the
//! database, changeable any time without restarting.
//!
//! This module is the single place that knows the shape of that
//! setting: validation, the `http://host:port` URL an HTTP client
//! should use, the environment variables a child process would need,
//! and a reachability test. No HTTP client crate is pulled in yet;
//! when the API agent lands it reads [`ProxyConfig::proxy_url`] from
//! the saved settings and hands it to whatever client it uses.
//!
//! Note: this is only about DevSquad's own outbound calls. The
//! Tailscale service has its own proxy setting (handled by
//! `setup-devsquad.sh`) and is not affected by this one.

use serde_json::{json, Value};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// How long the reachability test waits for a TCP connection.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        ProxyConfig {
            enabled: false,
            host: String::new(),
            port: 8080,
        }
    }
}

impl ProxyConfig {
    /// Validate and normalise (trims the host). Returns a clear,
    /// user-facing error message on bad input.
    ///
    /// Proxy credentials are deliberately not supported: EveryProxy
    /// needs none, and a password in the settings table would be a
    /// secret sitting in plain text. `user:pass@host` is rejected
    /// with an explanation instead of being stored.
    pub fn validated(mut self) -> Result<Self, String> {
        self.host = self.host.trim().to_string();
        if self.port == 0 {
            return Err("proxy port must be between 1 and 65535".into());
        }
        if self.host.is_empty() {
            if self.enabled {
                return Err(
                    "proxy is on but the IP/host is empty — enter it, \
                     for example 192.168.1.101"
                        .into(),
                );
            }
            return Ok(self);
        }
        validate_host(&self.host)?;
        Ok(self)
    }

    /// The proxy URL for an HTTP client, or `None` when the proxy is
    /// off (direct connection). This is what the future API agent
    /// will read before every outbound call, so changing the setting
    /// takes effect immediately.
    pub fn proxy_url(&self) -> Option<String> {
        if self.enabled && !self.host.is_empty() {
            Some(format!("http://{}:{}", self.host, self.port))
        } else {
            None
        }
    }

    /// Environment variables equivalent to this setting, for a child
    /// process or a client library that reads the standard variables.
    /// Empty when the proxy is off; `NO_PROXY` always keeps localhost
    /// direct so DevSquad never proxies itself.
    // Used by the future API agent; kept ready and unit-tested.
    #[allow(dead_code)]
    pub fn proxy_env(&self) -> Vec<(String, String)> {
        match self.proxy_url() {
            Some(url) => vec![
                ("HTTP_PROXY".to_string(), url.clone()),
                ("HTTPS_PROXY".to_string(), url),
                ("NO_PROXY".to_string(), "localhost,127.0.0.1".to_string()),
            ],
            None => Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "host": self.host,
            "port": self.port,
        })
    }
}

/// A host is an IPv4 address or a hostname: letters, digits, dots,
/// hyphens and underscores, no empty labels. Anything that looks
/// like a URL, a host:port pair, or credentials gets a specific
/// error so the user knows what to fix.
pub fn validate_host(host: &str) -> Result<(), String> {
    if host.contains("://") {
        return Err(
            "enter only the proxy IP or host, without http:// — \
             for example 192.168.1.101"
                .into(),
        );
    }
    if host.contains('@') {
        return Err(
            "proxy usernames/passwords are not supported — \
             enter only the IP or host, for example 192.168.1.101"
                .into(),
        );
    }
    if host.contains(':') {
        return Err(
            "put the port in the Port field, not after the IP \
             (IPv6 addresses are not supported yet)"
                .into(),
        );
    }
    if host.contains('/') || host.contains(char::is_whitespace) {
        return Err("proxy IP/host must not contain spaces or /".into());
    }
    if host.len() > 253 {
        return Err("proxy IP/host is too long".into());
    }
    let valid_chars = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !valid_chars {
        return Err(
            "proxy IP/host may only contain letters, digits, dots and hyphens".into(),
        );
    }
    if host.starts_with(['.', '-']) || host.ends_with(['.', '-']) || host.contains("..") {
        return Err("that does not look like a valid IP or host name".into());
    }
    Ok(())
}

/// Parse a port from JSON: a number, or a numeric string (the UI
/// sends a number, but be forgiving). Range-checked 1..=65535.
pub fn parse_port(value: Option<&Value>) -> Result<u16, String> {
    let port = match value {
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| "proxy port must be a number between 1 and 65535".to_string())?,
        Some(Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| "proxy port must be a number between 1 and 65535".to_string())?,
        _ => return Err("proxy port is missing".into()),
    };
    if !(1..=65535).contains(&port) {
        return Err("proxy port must be between 1 and 65535".into());
    }
    Ok(port as u16)
}

/// Result of the reachability test, ready to send as JSON.
pub struct ProxyTest {
    pub reachable: bool,
    pub ms: u128,
    pub message: String,
}

impl ProxyTest {
    pub fn to_json(&self, host: &str, port: u16) -> Value {
        json!({
            "ok": self.reachable,
            "reachable": self.reachable,
            "host": host,
            "port": port,
            "ms": self.ms,
            "message": self.message,
        })
    }
}

/// Try to open a TCP connection to the proxy. This proves the phone
/// proxy is up and reachable at that IP:port; it does not send any
/// request through it. Uses only the standard library.
pub fn test_connection(host: &str, port: u16) -> ProxyTest {
    let started = Instant::now();
    let fail = |message: String| ProxyTest {
        reachable: false,
        ms: started.elapsed().as_millis(),
        message,
    };
    let addresses: Vec<_> = match (host, port).to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(e) => return fail(format!("could not resolve {host}: {e}")),
    };
    if addresses.is_empty() {
        return fail(format!("could not resolve {host}"));
    }
    let mut last_error = String::new();
    for address in addresses {
        match TcpStream::connect_timeout(&address, TEST_TIMEOUT) {
            Ok(_stream) => {
                let ms = started.elapsed().as_millis();
                return ProxyTest {
                    reachable: true,
                    ms,
                    message: format!("proxy reachable at {host}:{port} ({ms} ms)"),
                };
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    fail(format!(
        "could not connect to {host}:{port} — is EveryProxy running \
         on the phone, and is the IP still right? ({last_error})"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn cfg(enabled: bool, host: &str, port: u16) -> ProxyConfig {
        ProxyConfig {
            enabled,
            host: host.to_string(),
            port,
        }
    }

    #[test]
    fn defaults_are_off_with_everyproxy_port() {
        let config = ProxyConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.host, "");
        assert_eq!(config.port, 8080);
        assert_eq!(config.proxy_url(), None);
        assert!(config.proxy_env().is_empty());
    }

    #[test]
    fn proxy_url_and_env_when_enabled() {
        let config = cfg(true, "192.168.1.101", 8080).validated().unwrap();
        assert_eq!(
            config.proxy_url().as_deref(),
            Some("http://192.168.1.101:8080")
        );
        let env = config.proxy_env();
        assert!(env.contains(&(
            "HTTPS_PROXY".to_string(),
            "http://192.168.1.101:8080".to_string()
        )));
        assert!(env
            .iter()
            .any(|(k, v)| k == "NO_PROXY" && v.contains("127.0.0.1")));
        // Off means direct, even with a host saved for later.
        let off = cfg(false, "192.168.1.101", 8080).validated().unwrap();
        assert_eq!(off.proxy_url(), None);
    }

    #[test]
    fn validation_rejects_bad_hosts_with_clear_errors() {
        // Enabled but empty.
        assert!(cfg(true, "  ", 8080).validated().is_err());
        // Disabled and empty is fine (the default state).
        assert!(cfg(false, "", 8080).validated().is_ok());
        // URL pasted instead of a bare IP.
        let err = cfg(true, "http://192.168.1.101", 8080)
            .validated()
            .unwrap_err();
        assert!(err.contains("without http://"), "{err}");
        // Credentials are refused, never stored.
        let err = cfg(true, "user:pass@192.168.1.101", 8080)
            .validated()
            .unwrap_err();
        assert!(err.contains("not supported"), "{err}");
        // Port glued onto the host.
        assert!(cfg(true, "192.168.1.101:8080", 8080)
            .validated()
            .is_err());
        // Spaces, slashes, bad labels, port 0.
        assert!(cfg(true, "192.168.1. 101", 8080).validated().is_err());
        assert!(cfg(true, "192.168.1.101/x", 8080).validated().is_err());
        assert!(cfg(true, "-bad-host", 8080).validated().is_err());
        assert!(cfg(true, "192.168..101", 8080).validated().is_err());
        assert!(cfg(true, "192.168.1.101", 0).validated().is_err());
        // Hostnames are allowed, whitespace is trimmed.
        let ok = cfg(true, "  phone.local ", 3128).validated().unwrap();
        assert_eq!(ok.host, "phone.local");
        assert_eq!(ok.proxy_url().as_deref(), Some("http://phone.local:3128"));
    }

    #[test]
    fn parse_port_accepts_numbers_and_strings() {
        assert_eq!(parse_port(Some(&json!(8080))).unwrap(), 8080);
        assert_eq!(parse_port(Some(&json!("3128"))).unwrap(), 3128);
        assert!(parse_port(Some(&json!(0))).is_err());
        assert!(parse_port(Some(&json!(65536))).is_err());
        assert!(parse_port(Some(&json!("abc"))).is_err());
        assert!(parse_port(None).is_err());
    }

    #[test]
    fn test_connection_reachable_and_unreachable() {
        // A real local listener stands in for EveryProxy.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let result = test_connection("127.0.0.1", port);
        assert!(result.reachable, "{}", result.message);
        assert!(result.message.contains("reachable"));
        drop(listener);

        // Same port, now closed: connection refused, reported clearly.
        let result = test_connection("127.0.0.1", port);
        assert!(!result.reachable);
        assert!(result.message.contains("could not connect"), "{}", result.message);
    }
}
