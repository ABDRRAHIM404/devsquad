//! The HTTP server. It serves three things on one port:
//!   /            the chat interface (HTML/CSS/JS embedded in the binary)
//!   /api/...     JSON endpoints the interface uses
//!   /mcp         the MCP endpoint agents connect to (Bearer token auth)
//!
//! It binds to 127.0.0.1 only, so nothing on the network can reach it
//! unless the owner exposes it on purpose (for example with Tailscale).

use crate::{db, mcp, proxy};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

pub type SharedDb = Arc<Mutex<Connection>>;

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLE_CSS: &str = include_str!("../static/style.css");
const APP_JS: &str = include_str!("../static/app.js");

pub fn serve(db: SharedDb, port: u16) -> Result<(), String> {
    let address = format!("127.0.0.1:{port}");
    let server = Server::http(&address)
        .map_err(|e| format!("could not start server on {address}: {e}"))?;
    let server = Arc::new(server);

    println!("DevSquad is running.");
    println!("  Chat interface: http://{address}");
    println!("  MCP endpoint:   http://{address}/mcp");
    println!("Press Ctrl+C to stop.");

    // A small pool of worker threads. Plenty for one human and a few agents,
    // and gentle on a weak PC.
    let mut workers = Vec::new();
    for _ in 0..4 {
        let server = Arc::clone(&server);
        let db = Arc::clone(&db);
        workers.push(std::thread::spawn(move || loop {
            match server.recv() {
                Ok(request) => handle_request(&db, request),
                Err(_) => break,
            }
        }));
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

fn handle_request(db: &SharedDb, mut request: Request) {
    let method = request.method().clone();
    let url = request.url().to_string();
    let (path, _query) = match url.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (url.clone(), String::new()),
    };

    // Read the body up front (POST endpoints need it).
    let mut body = String::new();
    let _ = request.as_reader().take(1_000_000).read_to_string(&mut body);
    let json_body: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));

    let auth_token = request
        .headers()
        .iter()
        .find(|h| h.field.as_str().to_ascii_lowercase() == "authorization")
        .and_then(|h| h.value.as_str().strip_prefix("Bearer ").map(str::to_string));

    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    let (status, content_type, payload) = route(
        db,
        &method,
        &segments,
        &json_body,
        auth_token.as_deref(),
    );

    let header = Header::from_bytes(&b"Content-Type"[..], content_type.as_bytes())
        .expect("valid header");
    let response = Response::from_string(payload)
        .with_status_code(StatusCode(status))
        .with_header(header);
    let _ = request.respond(response);
}

fn json_ok(value: Value) -> (u16, &'static str, String) {
    (200, "application/json", value.to_string())
}

fn json_err(status: u16, message: &str) -> (u16, &'static str, String) {
    (
        status,
        "application/json",
        json!({ "error": message }).to_string(),
    )
}

fn parse_id(segment: &str) -> Option<i64> {
    segment.parse().ok()
}

/// Settings as the admin UI sees them: the proxy config plus the
/// effective proxy URL (null when off/direct).
fn settings_json(config: &proxy::ProxyConfig) -> Value {
    json!({
        "proxy": config.to_json(),
        "proxy_url": config.proxy_url(),
    })
}

/// Read a proxy config from a request body. Accepts either
/// `{"proxy": {"enabled":…, "host":…, "port":…}}` or the flat
/// `{"enabled":…, "host":…, "port":…}`. Missing fields fall back to
/// `fallback` (the saved config), so partial updates work.
fn proxy_config_from_body(
    body: &Value,
    fallback: &proxy::ProxyConfig,
) -> Result<proxy::ProxyConfig, String> {
    let source = body.get("proxy").unwrap_or(body);
    let enabled = match source.get("enabled") {
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("proxy enabled must be true or false".into()),
        None => fallback.enabled,
    };
    let host = match source.get("host") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("proxy host must be text".into()),
        None => fallback.host.clone(),
    };
    let port = match source.get("port") {
        Some(value) => proxy::parse_port(Some(value))?,
        None => fallback.port,
    };
    Ok(proxy::ProxyConfig {
        enabled,
        host,
        port,
    })
}

fn route(
    db: &SharedDb,
    method: &Method,
    segments: &[&str],
    body: &Value,
    auth_token: Option<&str>,
) -> (u16, &'static str, String) {
    // Proxy reachability test (admin only). Handled before taking
    // the database lock for the whole request: a TCP connect can
    // take up to the test timeout, and chat polling must not stall
    // behind it. The body may carry host/port to test before saving;
    // missing fields fall back to the saved settings. Testing works
    // whether the proxy is switched on or off.
    if matches!(method, Method::Post) && segments == ["api", "settings", "proxy", "test"] {
        let saved = {
            let conn = match db.lock() {
                Ok(conn) => conn,
                Err(_) => return json_err(500, "database lock poisoned"),
            };
            match db::get_proxy_config(&conn) {
                Ok(config) => config,
                Err(e) => return json_err(500, &e),
            }
        };
        let config = match proxy_config_from_body(body, &saved) {
            Ok(config) => config,
            Err(e) => return json_err(400, &e),
        };
        // A test needs a host even when the proxy is off, so validate
        // as if enabled (this also rejects URLs/credentials clearly).
        let config = proxy::ProxyConfig {
            enabled: true,
            ..config
        };
        let config = match config.validated() {
            Ok(config) => config,
            Err(e) => return json_err(400, &e),
        };
        let result = proxy::test_connection(&config.host, config.port);
        return json_ok(result.to_json(&config.host, config.port));
    }

    let conn = match db.lock() {
        Ok(conn) => conn,
        Err(_) => return json_err(500, "database lock poisoned"),
    };

    match (method, segments) {
        // ------------------------------------------------------ interface
        (Method::Get, []) => (200, "text/html; charset=utf-8", INDEX_HTML.to_string()),
        (Method::Get, ["style.css"]) => {
            (200, "text/css; charset=utf-8", STYLE_CSS.to_string())
        }
        (Method::Get, ["app.js"]) => {
            (200, "application/javascript; charset=utf-8", APP_JS.to_string())
        }
        (Method::Get, ["health"]) => json_ok(json!({ "ok": true, "app": "devsquad" })),

        // ------------------------------------------------------------ MCP
        (Method::Post, ["mcp"]) => {
            let token = match auth_token {
                Some(token) => token,
                None => return json_err(401, "missing Bearer token"),
            };
            let agent = match db::agent_by_token(&conn, token) {
                Ok(Some(agent)) => agent,
                Ok(None) => return json_err(401, "invalid token"),
                Err(e) => return json_err(500, &e),
            };
            match mcp::handle(&conn, agent.0, &agent.1, body) {
                Some(response) => json_ok(response),
                // Notification: accepted, nothing to say back.
                None => (202, "application/json", String::new()),
            }
        }
        (Method::Get, ["mcp"]) => {
            // We do not offer a server-to-client stream; POST only.
            json_err(405, "MCP endpoint accepts POST only")
        }

        // ------------------------------------------------------- projects
        (Method::Get, ["api", "projects"]) => match db::list_projects(&conn) {
            Ok(projects) => json_ok(projects),
            Err(e) => json_err(500, &e),
        },
        (Method::Post, ["api", "projects"]) => {
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            let description = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            match db::create_project(&conn, name, description) {
                Ok(id) => json_ok(json!({ "id": id })),
                Err(e) => json_err(400, &e),
            }
        }
        (Method::Get, ["api", "projects", project_id, "channels"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            match db::list_channels(&conn, project_id) {
                Ok(channels) => json_ok(channels),
                Err(e) => json_err(500, &e),
            }
        }
        (Method::Post, ["api", "projects", project_id, "channels"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            let purpose = body.get("purpose").and_then(Value::as_str).unwrap_or("");
            match db::create_channel(&conn, project_id, name, purpose) {
                Ok(id) => json_ok(json!({ "id": id })),
                Err(e) => json_err(400, &e),
            }
        }

        // ------------------------------------------------------- messages
        (Method::Get, ["api", "channels", channel_id, "messages"]) => {
            let Some(channel_id) = parse_id(channel_id) else {
                return json_err(400, "bad channel id");
            };
            match db::list_messages(&conn, channel_id, 0, 200) {
                Ok(messages) => json_ok(messages),
                Err(e) => json_err(500, &e),
            }
        }
        (Method::Post, ["api", "channels", channel_id, "messages"]) => {
            let Some(channel_id) = parse_id(channel_id) else {
                return json_err(400, "bad channel id");
            };
            let text = body.get("body").and_then(Value::as_str).unwrap_or("");
            match db::post_message(&conn, channel_id, "human", "You", text) {
                Ok(id) => json_ok(json!({ "id": id })),
                Err(e) => json_err(400, &e),
            }
        }

        // ---------------------------------------------------------- tasks
        (Method::Get, ["api", "projects", project_id, "tasks"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            match db::list_tasks(&conn, project_id) {
                Ok(tasks) => json_ok(tasks),
                Err(e) => json_err(500, &e),
            }
        }
        (Method::Post, ["api", "projects", project_id, "tasks"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            let title = body.get("title").and_then(Value::as_str).unwrap_or("");
            let description = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            match db::create_task(&conn, project_id, title, description) {
                Ok(id) => json_ok(json!({ "id": id })),
                Err(e) => json_err(400, &e),
            }
        }
        (Method::Post, ["api", "tasks", task_id, "status"]) => {
            let Some(task_id) = parse_id(task_id) else {
                return json_err(400, "bad task id");
            };
            let status = body.get("status").and_then(Value::as_str).unwrap_or("");
            match db::set_task_status(&conn, task_id, status) {
                Ok(()) => json_ok(json!({ "ok": true })),
                Err(e) => json_err(400, &e),
            }
        }
        // Edit/delete are human admin only: these routes exist solely
        // on this private admin port. The agent portal has no such
        // routes and MCP has no such tools, by design.
        (Method::Patch, ["api", "tasks", task_id])
        | (Method::Put, ["api", "tasks", task_id]) => {
            let Some(task_id) = parse_id(task_id) else {
                return json_err(400, "bad task id");
            };
            let title = body.get("title").and_then(Value::as_str).unwrap_or("");
            let description = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            match db::update_task(&conn, task_id, title, description) {
                Ok(Some(task)) => json_ok(task),
                Ok(None) => json_err(404, "task not found"),
                Err(e) => json_err(400, &e),
            }
        }
        (Method::Delete, ["api", "tasks", task_id]) => {
            let Some(task_id) = parse_id(task_id) else {
                return json_err(400, "bad task id");
            };
            match db::delete_task(&conn, task_id) {
                Ok(true) => json_ok(json!({ "ok": true, "deleted": task_id })),
                Ok(false) => json_err(404, "task not found"),
                Err(e) => json_err(500, &e),
            }
        }

        // --------------------------------------------------------- agents
        (Method::Get, ["api", "projects", project_id, "agents"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            match db::list_agents(&conn, project_id) {
                Ok(agents) => json_ok(agents),
                Err(e) => json_err(500, &e),
            }
        }
        (Method::Post, ["api", "agents"]) => {
            let name = body.get("name").and_then(Value::as_str).unwrap_or("");
            match db::create_agent(&conn, name) {
                Ok((agent_id, token)) => {
                    // Optionally add the new agent straight into a project.
                    if let Some(project_id) = body.get("project_id").and_then(Value::as_i64) {
                        let _ = db::add_agent_to_project(&conn, project_id, agent_id);
                    }
                    json_ok(json!({ "id": agent_id, "token": token }))
                }
                Err(e) => json_err(400, &e),
            }
        }
        (Method::Post, ["api", "projects", project_id, "agents"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            let Some(agent_id) = body.get("agent_id").and_then(Value::as_i64) else {
                return json_err(400, "missing agent_id");
            };
            match db::add_agent_to_project(&conn, project_id, agent_id) {
                Ok(()) => json_ok(json!({ "ok": true })),
                Err(e) => json_err(400, &e),
            }
        }

        // ------------------------------------------------------- settings
        // Admin only, like everything on this port: the agent portal
        // has no settings routes (404) and MCP has no settings tool.
        // First setting: the outbound proxy future API agents use.
        (Method::Get, ["api", "settings"]) => match db::get_proxy_config(&conn) {
            Ok(config) => json_ok(settings_json(&config)),
            Err(e) => json_err(500, &e),
        },
        (Method::Put, ["api", "settings"]) | (Method::Patch, ["api", "settings"]) => {
            let saved = match db::get_proxy_config(&conn) {
                Ok(config) => config,
                Err(e) => return json_err(500, &e),
            };
            let config = match proxy_config_from_body(body, &saved) {
                Ok(config) => config,
                Err(e) => return json_err(400, &e),
            };
            match db::save_proxy_config(&conn, config) {
                Ok(config) => json_ok(settings_json(&config)),
                Err(e) => json_err(400, &e),
            }
        }

        _ => json_err(404, "not found"),
    }
}
