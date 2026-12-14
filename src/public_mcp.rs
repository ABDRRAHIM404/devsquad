//! Public MCP-only listener for cloud agents (Manus, Genspark, ...).
//!
//! It listens on its OWN port (default 8789), separate from the admin
//! chat UI + MCP port (8787) and the agent portal (8788). This is the
//! port to expose to the public internet with Tailscale Funnel
//! (`tailscale funnel --https=9443 8789`) so a cloud agent with a
//! custom-MCP-by-URL connector can reach DevSquad.
//!
//! The surface is deliberately tiny: ONLY `POST /mcp` exists, guarded
//! by the same Bearer agent-token auth and the same MCP handler as the
//! private endpoint. Every other method/path — `/`, `/api/...`,
//! `/health`, settings, OAuth, portal pages, even `GET /mcp` — is a
//! plain 404. There is no UI here to leak, and the admin interface
//! (8787, no password) must NEVER be funneled.
//!
//! Extra guards for a public entrance: a request-body cap and a
//! per-IP failed-auth rate limit, so token guessing gets throttled.

use crate::{db, mcp};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

pub type SharedDb = Arc<Mutex<Connection>>;

/// MCP messages are small JSON; 2 MiB is generous for post_message.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const AUTH_WINDOW_SECONDS: i64 = 10 * 60;
const AUTH_MAX_FAILURES_PER_IP: usize = 30;

// ------------------------------------------------------------ rate limiting

/// In-memory failed-auth limiter: failures are remembered for
/// 10 minutes per client IP. After too many, further attempts from
/// that IP get HTTP 429 until the window passes. A successful auth
/// clears that IP's record.
pub struct AuthLimiter {
    failures: Mutex<HashMap<String, Vec<i64>>>,
}

impl AuthLimiter {
    pub fn new() -> Self {
        AuthLimiter {
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn prune(list: &mut Vec<i64>, now: i64) {
        list.retain(|t| now - *t < AUTH_WINDOW_SECONDS);
    }

    pub fn is_blocked(&self, ip: &str, now: i64) -> bool {
        let mut map = match self.failures.lock() {
            Ok(map) => map,
            Err(_) => return false,
        };
        match map.get_mut(ip) {
            Some(list) => {
                Self::prune(list, now);
                let blocked = list.len() >= AUTH_MAX_FAILURES_PER_IP;
                if list.is_empty() {
                    map.remove(ip);
                }
                blocked
            }
            None => false,
        }
    }

    pub fn record_failure(&self, ip: &str, now: i64) {
        if let Ok(mut map) = self.failures.lock() {
            let list = map.entry(ip.to_string()).or_default();
            Self::prune(list, now);
            list.push(now);
        }
    }

    pub fn clear(&self, ip: &str) {
        if let Ok(mut map) = self.failures.lock() {
            map.remove(ip);
        }
    }
}

impl Default for AuthLimiter {
    fn default() -> Self {
        Self::new()
    }
}

// ----------------------------------------------------------------- serving

/// Start the public MCP-only listener. Returns Err if the port cannot
/// be bound; the caller logs it and keeps the admin server running.
pub fn serve(db: SharedDb, port: u16) -> Result<(), String> {
    let address = format!("127.0.0.1:{port}");
    let server = Server::http(&address)
        .map_err(|e| format!("could not start public MCP listener on {address}: {e}"))?;
    let server = Arc::new(server);
    let limiter = Arc::new(AuthLimiter::new());

    println!("  Public MCP:     http://{address}/mcp (POST only, Bearer token)");

    let mut workers = Vec::new();
    for _ in 0..2 {
        let server = Arc::clone(&server);
        let db = Arc::clone(&db);
        let limiter = Arc::clone(&limiter);
        workers.push(std::thread::spawn(move || loop {
            match server.recv() {
                Ok(request) => handle_request(&db, &limiter, request),
                Err(_) => break,
            }
        }));
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn handle_request(db: &SharedDb, limiter: &AuthLimiter, mut request: Request) {
    let method = request.method().clone();
    let url = request.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();
    let ip = request
        .remote_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // Only POST /mcp reads a body; everything else 404s immediately.
    let is_mcp_post = matches!(method, Method::Post) && path == "/mcp";
    let mut raw_body: Vec<u8> = Vec::new();
    if is_mcp_post {
        let _ = request
            .as_reader()
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut raw_body);
        if raw_body.len() > MAX_BODY_BYTES {
            respond(request, 413, &json!({ "error": "request body too large" }));
            return;
        }
    }

    let auth_token = request
        .headers()
        .iter()
        .find(|h| h.field.as_str().to_ascii_lowercase() == "authorization")
        .and_then(|h| bearer_token(h.value.as_str()));

    if is_mcp_post && limiter.is_blocked(&ip, now_seconds()) {
        respond(
            request,
            429,
            &json!({ "error": "too many failed attempts, try again later" }),
        );
        return;
    }

    let body: Value = serde_json::from_slice(&raw_body).unwrap_or_else(|_| json!({}));
    let (status, payload) = route(db, &method, &path, auth_token.as_deref(), &body);

    if is_mcp_post {
        if status == 401 {
            limiter.record_failure(&ip, now_seconds());
        } else if status == 200 || status == 202 {
            limiter.clear(&ip);
        }
    }
    respond(request, status, &payload);
}

/// Extract the token from an `Authorization: Bearer <token>` header
/// value. The scheme is case-insensitive; the token is trimmed.
fn bearer_token(header_value: &str) -> Option<String> {
    let (scheme, token) = header_value.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// The whole public surface. Only `POST /mcp` with a valid Bearer
/// agent token does anything; everything else is 404.
fn route(
    db: &SharedDb,
    method: &Method,
    path: &str,
    auth_token: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    if !matches!(method, Method::Post) || path != "/mcp" {
        return (404, json!({ "error": "not found" }));
    }
    let token = match auth_token {
        Some(token) => token,
        None => return (401, json!({ "error": "missing Bearer token" })),
    };
    let conn = match db.lock() {
        Ok(conn) => conn,
        Err(_) => return (500, json!({ "error": "database lock poisoned" })),
    };
    let agent = match db::agent_by_token(&conn, token) {
        Ok(Some(agent)) => agent,
        Ok(None) => return (401, json!({ "error": "invalid token" })),
        Err(e) => return (500, json!({ "error": e })),
    };
    match mcp::handle(&conn, agent.0, &agent.1, body) {
        Some(response) => (200, response),
        // Notification: accepted, nothing to say back.
        None => (202, json!({})),
    }
}

fn respond(request: Request, status: u16, payload: &Value) {
    let body = if status == 202 {
        String::new()
    } else {
        payload.to_string()
    };
    let mut response = Response::from_string(body).with_status_code(StatusCode(status));
    for (name, value) in [
        ("Content-Type", "application/json"),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
    ] {
        if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response = response.with_header(header);
        }
    }
    if status == 401 {
        if let Ok(header) = Header::from_bytes(&b"WWW-Authenticate"[..], &b"Bearer"[..]) {
            response = response.with_header(header);
        }
    }
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (SharedDb, String) {
        let conn = Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        let project_id = db::create_project(&conn, "Demo", "").unwrap();
        let (agent_id, token) = db::create_agent(&conn, "Manus").unwrap();
        db::add_agent_to_project(&conn, project_id, agent_id).unwrap();
        (Arc::new(Mutex::new(conn)), token)
    }

    fn tools_list() -> Value {
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })
    }

    #[test]
    fn unauthenticated_mcp_post_is_401() {
        let (db, _token) = setup();
        let (status, _) = route(&db, &Method::Post, "/mcp", None, &tools_list());
        assert_eq!(status, 401);
        let (status, _) = route(&db, &Method::Post, "/mcp", Some("ds_wrong"), &tools_list());
        assert_eq!(status, 401);
    }

    #[test]
    fn valid_token_tools_list_works() {
        let (db, token) = setup();
        let (status, payload) = route(&db, &Method::Post, "/mcp", Some(&token), &tools_list());
        assert_eq!(status, 200, "{payload}");
        let tools = payload["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 15);
        assert!(tools.iter().any(|t| t["name"] == "post_message"));
    }

    #[test]
    fn valid_token_notification_is_202() {
        let (db, token) = setup();
        let body = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let (status, _) = route(&db, &Method::Post, "/mcp", Some(&token), &body);
        assert_eq!(status, 202);
    }

    #[test]
    fn everything_except_post_mcp_is_404() {
        let (db, token) = setup();
        for (method, path) in [
            (Method::Get, "/"),
            (Method::Get, "/mcp"),
            (Method::Delete, "/mcp"),
            (Method::Get, "/health"),
            (Method::Get, "/login"),
            (Method::Get, "/api/projects"),
            (Method::Post, "/api/projects"),
            (Method::Get, "/api/settings"),
            (Method::Post, "/api/settings"),
            (Method::Get, "/api/settings/tailscale"),
            (Method::Post, "/api/settings/tailscale/start"),
            (Method::Get, "/oauth/gmail/callback"),
            (Method::Get, "/style.css"),
            (Method::Get, "/app.js"),
            (Method::Post, "/mcp/extra"),
            (Method::Post, "/"),
        ] {
            // Even with a valid token, non-MCP routes do not exist here.
            let (status, _) = route(&db, &method, path, Some(&token), &tools_list());
            assert_eq!(status, 404, "{method:?} {path}");
        }
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        assert_eq!(bearer_token("Bearer abc").as_deref(), Some("abc"));
        assert_eq!(bearer_token("bearer abc").as_deref(), Some("abc"));
        assert_eq!(bearer_token("BEARER  abc ").as_deref(), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None);
        assert_eq!(bearer_token("Bearer"), None);
        assert_eq!(bearer_token("Bearer "), None);
    }

    #[test]
    fn auth_limiter_blocks_after_max_failures() {
        let limiter = AuthLimiter::new();
        let now = 1_000_000;
        for _ in 0..AUTH_MAX_FAILURES_PER_IP {
            assert!(!limiter.is_blocked("1.2.3.4", now));
            limiter.record_failure("1.2.3.4", now);
        }
        assert!(limiter.is_blocked("1.2.3.4", now));
        assert!(!limiter.is_blocked("5.6.7.8", now));
        // Window passes: unblocked again.
        assert!(!limiter.is_blocked("1.2.3.4", now + AUTH_WINDOW_SECONDS + 1));
        // Success clears the record.
        limiter.record_failure("9.9.9.9", now);
        limiter.clear("9.9.9.9");
        assert!(!limiter.is_blocked("9.9.9.9", now));
    }
}
