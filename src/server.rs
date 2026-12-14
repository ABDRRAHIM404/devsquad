//! The HTTP server. It serves three things on one port:
//!   /            the chat interface (HTML/CSS/JS embedded in the binary)
//!   /api/...     JSON endpoints the interface uses
//!   /mcp         the MCP endpoint agents connect to (Bearer token auth)
//!
//! It binds to 127.0.0.1 only, so nothing on the network can reach it
//! unless the owner exposes it on purpose (for example with Tailscale).

use crate::{assistant, attachments, avatars, db, mcp, proxy, tailscale, wake};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

pub type SharedDb = Arc<Mutex<Connection>>;

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLE_CSS: &str = include_str!("../static/style.css");
const APP_JS: &str = include_str!("../static/app.js");
const MARKDOWN_JS: &str = include_str!("../static/markdown.js");

static ADMIN_PORT: AtomicU16 = AtomicU16::new(8787);

pub fn admin_port() -> u16 {
    ADMIN_PORT.load(Ordering::Relaxed)
}

pub fn serve(db: SharedDb, port: u16) -> Result<(), String> {
    ADMIN_PORT.store(port, Ordering::Relaxed);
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
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (url.clone(), String::new()),
    };

    // Read the body up front (POST endpoints need it). Binary-safe:
    // attachment uploads are multipart; everything else is JSON.
    let content_type = request
        .headers()
        .iter()
        .find(|h| h.field.as_str().to_ascii_lowercase() == "content-type")
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    let mut raw_body: Vec<u8> = Vec::new();
    let _ = request
        .as_reader()
        .take((attachments::MAX_UPLOAD_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut raw_body);
    let body = String::from_utf8_lossy(&raw_body).into_owned();
    let json_body: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({}));

    let auth_token = request
        .headers()
        .iter()
        .find(|h| h.field.as_str().to_ascii_lowercase() == "authorization")
        .and_then(|h| h.value.as_str().strip_prefix("Bearer ").map(str::to_string));

    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // Built-in bot avatars: binary WebP, embedded in the binary.
    if matches!(method, Method::Get)
        && segments.len() == 2
        && segments[0] == "avatars"
    {
        if let Some(slug) = segments[1].strip_suffix(".webp") {
            if let Some(bytes) = avatars::bytes_for_slug(slug) {
                let header = Header::from_bytes(&b"Content-Type"[..], &b"image/webp"[..])
                    .expect("valid header");
                let cache = Header::from_bytes(
                    &b"Cache-Control"[..],
                    &b"public, max-age=86400"[..],
                )
                .expect("valid header");
                let response = Response::from_data(bytes.to_vec())
                    .with_status_code(StatusCode(200))
                    .with_header(header)
                    .with_header(cache);
                let _ = request.respond(response);
                return;
            }
        }
    }

    // Attachment download (admin port only; portal has its own
    // member-checked route). Images inline, everything else as a
    // download with nosniff so uploads can never become pages.
    if matches!(method, Method::Get)
        && segments.len() == 3
        && segments[0] == "api"
        && segments[1] == "attachments"
    {
        let response = attachment_download(db, segments[2]);
        let _ = request.respond(response);
        return;
    }

    // Post a message with attachments (multipart form).
    if matches!(method, Method::Post)
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "channels"
        && segments[3] == "messages"
        && content_type.to_ascii_lowercase().starts_with("multipart/form-data")
    {
        let (status, payload) = post_message_multipart(db, segments[2], &content_type, &raw_body);
        let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
            .expect("valid header");
        let response = Response::from_string(payload)
            .with_status_code(StatusCode(status))
            .with_header(header);
        let _ = request.respond(response);
        return;
    }

    let (status, content_type, payload) = route(
        db,
        &method,
        &segments,
        &query,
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

/// Settings as the admin UI sees them: proxy config + effective
/// proxy URL, and wake-email SMTP config with the app password
/// masked out (has_password only, never the value).
fn settings_json(
    config: &proxy::ProxyConfig,
    email: &wake::WakeEmailConfig,
    web_search: &crate::web::WebSearchConfig,
    auto_wake: &wake::AutoWakeConfig,
) -> Value {
    let mut gmail = email.gmail.to_json();
    gmail["redirect_uri"] = json!(wake::gmail_redirect_uri(admin_port()));
    json!({
        "proxy": config.to_json(),
        "proxy_url": config.proxy_url(),
        "wake_transport": email.transport.as_str(),
        "gmail": gmail,
        "smtp": email.smtp.to_json(),
        "web_search": web_search.to_json(),
        "auto_wake": auto_wake.to_json(),
    })
}

/// Read Gmail API config from a request body (`{"gmail": {...}}`).
/// Blank secret means "keep stored"; refresh token is never
/// accepted from or returned to the browser.
fn gmail_config_from_body(
    body: &Value,
    fallback: &wake::GmailConfig,
) -> Result<wake::GmailConfig, String> {
    let source = body.get("gmail").unwrap_or(body);
    let text = |key: &str, fallback: &str| -> Result<String, String> {
        match source.get(key) {
            Some(Value::String(value)) => Ok(value.clone()),
            Some(_) => Err(format!("gmail {key} must be text")),
            None => Ok(fallback.to_string()),
        }
    };
    Ok(wake::GmailConfig {
        client_id: text("client_id", &fallback.client_id)?,
        client_secret: text("client_secret", "")?,
        refresh_token: String::new(),
        from: text("from", &fallback.from)?,
        connected_email: fallback.connected_email.clone(),
        endpoints: fallback.endpoints.clone(),
    })
}

/// Read web-search config from a request body
/// (`{"web_search": {"provider":…, "api_key":…, "clear_key":…}}`).
/// Blank key means "keep stored for that provider"; keys are never
/// returned to the browser.
fn web_search_config_from_body(
    body: &Value,
    fallback: &crate::web::WebSearchConfig,
) -> Result<(crate::web::WebSearchConfig, bool), String> {
    let source = body.get("web_search").unwrap_or(body);
    let provider = match source.get("provider") {
        Some(Value::String(value)) => crate::web::WebSearchProvider::parse(value)?,
        Some(_) => return Err("web_search provider must be text".into()),
        None => fallback.provider.clone(),
    };
    let key = match source.get("api_key") {
        Some(Value::String(value)) => value.trim().to_string(),
        Some(_) => return Err("web_search api_key must be text".into()),
        None => String::new(),
    };
    let clear_key = matches!(source.get("clear_key"), Some(Value::Bool(true)));
    let mut config = fallback.clone();
    config.provider = provider;
    if !key.is_empty() {
        match config.provider {
            crate::web::WebSearchProvider::Tavily => config.tavily_key = key,
            crate::web::WebSearchProvider::Brave => config.brave_key = key,
        }
    }
    Ok((config, clear_key))
}

fn query_params(query: &str) -> std::collections::HashMap<String, String> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .filter_map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            Some((wake::percent_decode(key), wake::percent_decode(value)))
        })
        .collect()
}

fn html_page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">         <title>{title}</title></head>         <body style=\"font-family:system-ui;background:#17122b;color:#f4f1ff;         display:grid;place-items:center;min-height:100vh;margin:0\">         <main style=\"max-width:520px;padding:32px;line-height:1.55\">         <h1>{title}</h1><p>{body}</p></main></body></html>"
    )
}

/// Read an SMTP config from a request body (`{"smtp": {...}}` or
/// flat). Missing fields fall back to `fallback`; a missing/blank
/// password stays blank here and means "keep stored" on save, or
/// "use stored" on test.
fn smtp_config_from_body(
    body: &Value,
    fallback: &wake::SmtpConfig,
) -> Result<wake::SmtpConfig, String> {
    let source = body.get("smtp").unwrap_or(body);
    let text = |key: &str, fallback: &str| -> Result<String, String> {
        match source.get(key) {
            Some(Value::String(value)) => Ok(value.clone()),
            Some(_) => Err(format!("smtp {key} must be text")),
            None => Ok(fallback.to_string()),
        }
    };
    Ok(wake::SmtpConfig {
        host: text("host", &fallback.host)?,
        port: match source.get("port") {
            Some(value) => proxy::parse_port(Some(value))?,
            None => fallback.port,
        },
        username: text("username", &fallback.username)?,
        password: text("password", "")?,
        from: text("from", &fallback.from)?,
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
    // Explicit mode ("proxy" | "direct", v0.8.14) wins when sent;
    // the older enabled boolean still works for compatibility.
    let enabled = match source.get("mode") {
        Some(Value::String(mode)) if mode == "proxy" => true,
        Some(Value::String(mode)) if mode == "direct" => false,
        Some(_) => return Err("proxy mode must be \"proxy\" or \"direct\"".into()),
        None => match source.get("enabled") {
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("proxy enabled must be true or false".into()),
            None => fallback.enabled,
        },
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

fn attachment_download(db: &SharedDb, id_segment: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let error = |status: u16, message: &str| {
        let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
            .expect("valid header");
        Response::from_data(json!({ "error": message }).to_string().into_bytes())
            .with_status_code(StatusCode(status))
            .with_header(header)
    };
    let Some(attachment_id) = parse_id(id_segment) else {
        return error(400, "bad attachment id");
    };
    let record = {
        let conn = match db.lock() {
            Ok(conn) => conn,
            Err(_) => return error(500, "database lock poisoned"),
        };
        match db::get_attachment(&conn, attachment_id) {
            Ok(Some(record)) if !record.deleted => record,
            Ok(_) => return error(404, "attachment not found"),
            Err(e) => return error(500, &e),
        }
    };
    let bytes = match attachments::read_stored(&record.stored_name) {
        Ok(bytes) => bytes,
        Err(e) => return error(404, &e),
    };
    let disposition = if attachments::is_image(&record.content_type) {
        format!("inline; filename=\"{}\"", record.filename)
    } else {
        format!("attachment; filename=\"{}\"", record.filename)
    };
    let mut response = Response::from_data(bytes).with_status_code(StatusCode(200));
    for (name, value) in [
        ("Content-Type", record.content_type.as_str()),
        ("Content-Disposition", disposition.as_str()),
        ("X-Content-Type-Options", "nosniff"),
        ("Cache-Control", "private, max-age=86400"),
    ] {
        if let Ok(header) = Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    response
}

fn post_message_multipart(
    db: &SharedDb,
    channel_segment: &str,
    content_type: &str,
    raw_body: &[u8],
) -> (u16, String) {
    let fail = |status: u16, message: &str| {
        (status, json!({ "error": message }).to_string())
    };
    let Some(channel_id) = parse_id(channel_segment) else {
        return fail(400, "bad channel id");
    };
    if raw_body.len() > attachments::MAX_UPLOAD_REQUEST_BYTES {
        return fail(413, "upload too large (max 10 MB per file, 4 files)");
    }
    let form = match attachments::parse_multipart(content_type, raw_body) {
        Ok(form) => form,
        Err(e) => return fail(400, &e),
    };
    let text = form.fields.get("body").cloned().unwrap_or_default();
    let reply_to_id = form
        .fields
        .get("reply_to_id")
        .and_then(|value| value.parse::<i64>().ok());
    let stored = match attachments::store_uploads(&form.files) {
        Ok(stored) => stored,
        Err(e) => return fail(400, &e),
    };
    let conn = match db.lock() {
        Ok(conn) => conn,
        Err(_) => return fail(500, "database lock poisoned"),
    };
    match db::post_message_with_attachments(
        &conn, channel_id, "human", "You", &text, reply_to_id, &stored,
    ) {
        Ok((id, final_body)) => {
            assistant::on_message(channel_id, "human", "You", &final_body);
            crate::wake::on_message(id, channel_id, "human", "You", &final_body);
            (200, json!({ "id": id }).to_string())
        }
        Err(e) => fail(400, &e),
    }
}

fn route(
    db: &SharedDb,
    method: &Method,
    segments: &[&str],
    query: &str,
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
        // No-proxy mode: test the direct connection itself.
        if config.is_direct() {
            let result = proxy::test_direct();
            let mut value = result.to_json("", 0);
            value["mode"] = json!("direct");
            return json_ok(value);
        }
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

    // Tailscale status + start (admin only, v0.8.15). Fixed
    // commands only, hard timeouts, no sudo, no user input; runs
    // before the request-wide DB lock so a slow `tailscale up`
    // cannot stall chat polling. These routes exist only on this
    // loopback admin server: the portal and public MCP listeners
    // return 404 for them (covered by their route tests).
    // The owner's saved Settings proxy choice is applied to the
    // Tailscale commands too (same proxy he chose for DevSquad).
    if (matches!(method, Method::Get) && segments == ["api", "settings", "tailscale"])
        || (matches!(method, Method::Post)
            && segments == ["api", "settings", "tailscale", "start"])
    {
        let config = {
            let conn = match db.lock() {
                Ok(conn) => conn,
                Err(_) => return json_err(500, "database lock poisoned"),
            };
            db::get_proxy_config(&conn).unwrap_or_default()
        };
        if matches!(method, Method::Get) {
            return json_ok(tailscale::status(&config).to_json());
        }
        return json_ok(tailscale::start(&config));
    }

    // API agent connection test (admin only). Like the proxy test,
    // this runs before taking the database lock for the request:
    // the outbound call can take seconds and chat polling must not
    // stall behind it. The key comes from the form, or from the
    // stored agent when editing with the key field left blank. The
    // key is used for this one call and never echoed back.
    if matches!(method, Method::Post) && segments == ["api", "agents", "test"] {
        let (base_url, model, key, proxy) = {
            let conn = match db.lock() {
                Ok(conn) => conn,
                Err(_) => return json_err(500, "database lock poisoned"),
            };
            let stored = body
                .get("agent_id")
                .and_then(Value::as_i64)
                .and_then(|id| db::get_api_agent(&conn, id).ok().flatten());
            let base_url = body
                .get("api_base_url")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| stored.as_ref().map(|a| a.base_url.clone()))
                .unwrap_or_default();
            let model = body
                .get("api_model")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| stored.as_ref().map(|a| a.model.clone()))
                .unwrap_or_default();
            let key = body
                .get("api_key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .or_else(|| stored.as_ref().map(|a| a.key.clone()))
                .unwrap_or_default();
            let proxy = db::get_proxy_config(&conn).unwrap_or_default();
            (base_url, model, key, proxy)
        };
        let (base_url, model) = match db::validate_api_config(&base_url, &model, &key, true) {
            Ok(valid) => valid,
            Err(e) => return json_err(400, &e),
        };
        return match assistant::test_api(&base_url, &model, &key, &proxy) {
            Ok(message) => json_ok(json!({ "ok": true, "message": message })),
            Err(error) => json_ok(json!({
                "ok": false,
                "message": format!("❌ {}", error.describe()),
            })),
        };
    }


    // Web-search test (admin only): one real search with typed or
    // saved key/provider/proxy. Runs before the request-wide DB
    // lock; the key is never echoed back. Uses 1 provider credit.
    if matches!(method, Method::Post) && segments == ["api", "settings", "web-search", "test"] {
        let (web_config, proxy) = {
            let conn = match db.lock() {
                Ok(conn) => conn,
                Err(_) => return json_err(500, "database lock poisoned"),
            };
            let saved = match db::get_web_search_config(&conn) {
                Ok(config) => config,
                Err(e) => return json_err(500, &e),
            };
            let (mut config, _) = match web_search_config_from_body(body, &saved) {
                Ok(pair) => pair,
                Err(e) => return json_err(400, &e),
            };
            // Blank typed key = use saved key for that provider.
            if config.active_key().is_empty() {
                match config.provider {
                    crate::web::WebSearchProvider::Tavily => config.tavily_key = saved.tavily_key,
                    crate::web::WebSearchProvider::Brave => config.brave_key = saved.brave_key,
                }
            }
            let config = match config.validated() {
                Ok(config) => config,
                Err(e) => return json_err(400, &e),
            };
            let saved_proxy = db::get_proxy_config(&conn).unwrap_or_default();
            let proxy = proxy_config_from_body(body, &saved_proxy).unwrap_or(saved_proxy);
            (config, proxy)
        };
        if !web_config.is_configured() {
            return json_ok(json!({
                "ok": false,
                "message": format!(
                    "❌ No {} API key yet — paste a free key above first",
                    web_config.provider.label()
                ),
            }));
        }
        return match crate::web::web_search(
            &web_config, &proxy, "Agadir Morocco", 1,
        ) {
            Ok(hits) => json_ok(json!({
                "ok": true,
                "message": format!(
                    "✅ {} works — Nova can search the web ({} result for the test)",
                    web_config.provider.label(),
                    hits.len()
                ),
            })),
            Err(e) => json_ok(json!({ "ok": false, "message": format!("❌ {e}") })),
        };
    }

    // Wake-email test (admin only): send a real test mail through
    // the selected transport. Typed proxy values win so testing
    // before saving works; Gmail uses the saved connection (OAuth
    // cannot be typed), SMTP uses typed-or-saved fields. Secrets
    // are never echoed back. `/smtp/test` is kept as a legacy
    // alias that forces SMTP.
    if matches!(method, Method::Post)
        && (segments == ["api", "settings", "wake", "test"]
            || segments == ["api", "settings", "smtp", "test"])
    {
        let force_smtp = segments[2] == "smtp";
        let (email_config, proxy) = {
            let conn = match db.lock() {
                Ok(conn) => conn,
                Err(_) => return json_err(500, "database lock poisoned"),
            };
            let mut email_config = match db::get_wake_email_config(&conn) {
                Ok(config) => config,
                Err(e) => return json_err(500, &e),
            };
            if force_smtp {
                email_config.transport = wake::WakeTransport::Smtp;
            } else if let Some(transport) = body.get("wake_transport").and_then(Value::as_str) {
                match wake::WakeTransport::parse(transport) {
                    Ok(transport) => email_config.transport = transport,
                    Err(e) => return json_err(400, &e),
                }
            }
            if body.get("smtp").is_some() {
                let saved = email_config.smtp.clone();
                let typed = match smtp_config_from_body(body, &saved) {
                    Ok(config) => config,
                    Err(e) => return json_err(400, &e),
                };
                let mut smtp = match typed.validated() {
                    Ok(config) => config,
                    Err(e) => return json_err(400, &e),
                };
                if smtp.password.is_empty() {
                    smtp.password = saved.password;
                }
                email_config.smtp = smtp;
            }
            if body.get("gmail").is_some() {
                // Typed From address can be tested before saving;
                // client/refresh stay the saved connection.
                if let Some(from) = body["gmail"].get("from").and_then(Value::as_str) {
                    email_config.gmail.from = from.trim().to_string();
                    if let Err(e) = email_config.gmail.clone().validated() {
                        return json_err(400, &e);
                    }
                }
            }
            let saved_proxy = db::get_proxy_config(&conn).unwrap_or_default();
            let proxy = proxy_config_from_body(body, &saved_proxy).unwrap_or(saved_proxy);
            (email_config, proxy)
        };
        let to = body.get("to").and_then(Value::as_str).unwrap_or("");
        let to = match db::validate_email(to) {
            Ok(to) => to,
            Err(e) => return json_err(400, &format!("test address: {e}")),
        };
        if !email_config.is_configured() {
            let error = match email_config.transport {
                wake::WakeTransport::GmailApi => wake::WakeError::NotConnected,
                wake::WakeTransport::Smtp => wake::WakeError::NotConfigured,
            };
            return json_ok(json!({
                "ok": false,
                "message": format!("❌ {}", error.describe()),
            }));
        }
        return match wake::send_wake_email(
            &email_config,
            &proxy,
            &to,
            "DevSquad wake email test",
            "This is a test from DevSquad's wake-up button settings.\n\
             If you can read this, wake emails work.",
        ) {
            Ok(()) => json_ok(json!({
                "ok": true,
                "message": format!("✅ Test email sent to {to}"),
            })),
            Err(error) => json_ok(json!({
                "ok": false,
                "message": format!("❌ {}", error.describe()),
            })),
        };
    }

    // Gmail API connect (admin only): save typed OAuth client
    // fields, mint a one-time CSRF state, and hand the browser
    // Google's authorization URL (send-only scope).
    if matches!(method, Method::Post) && segments == ["api", "settings", "gmail", "connect"] {
        let conn = match db.lock() {
            Ok(conn) => conn,
            Err(_) => return json_err(500, "database lock poisoned"),
        };
        if body.get("proxy").is_some() {
            let saved = db::get_proxy_config(&conn).unwrap_or_default();
            if let Ok(config) = proxy_config_from_body(body, &saved) {
                if let Err(e) = db::save_proxy_config(&conn, config) {
                    return json_err(400, &e);
                }
            }
        }
        let saved = match db::get_gmail_config(&conn) {
            Ok(config) => config,
            Err(e) => return json_err(500, &e),
        };
        let typed = match gmail_config_from_body(body, &saved) {
            Ok(config) => config,
            Err(e) => return json_err(400, &e),
        };
        let gmail = match db::save_gmail_config(&conn, typed) {
            Ok(config) => config,
            Err(e) => return json_err(400, &e),
        };
        if !gmail.has_client() {
            return json_err(
                400,
                "enter the OAuth Client ID and Client Secret first (see the steps in Settings)",
            );
        }
        if let Err(e) = db::save_wake_transport(&conn, wake::WakeTransport::GmailApi) {
            return json_err(500, &e);
        }
        let state = db::random_hex(32);
        if let Err(e) = db::save_gmail_oauth_state(&conn, &state, admin_port()) {
            return json_err(500, &e);
        }
        let redirect_uri = wake::gmail_redirect_uri(admin_port());
        return json_ok(json!({
            "ok": true,
            "auth_url": wake::gmail_authorization_url(&gmail, &redirect_uri, &state),
            "redirect_uri": redirect_uri,
        }));
    }

    // Gmail disconnect (admin only): forget refresh token + state.
    if matches!(method, Method::Post)
        && segments == ["api", "settings", "gmail", "disconnect"]
    {
        let conn = match db.lock() {
            Ok(conn) => conn,
            Err(_) => return json_err(500, "database lock poisoned"),
        };
        return match db::disconnect_gmail(&conn) {
            Ok(gmail) => {
                let email = match db::get_wake_email_config(&conn) {
                    Ok(mut config) => {
                        config.gmail = gmail;
                        config
                    }
                    Err(e) => return json_err(500, &e),
                };
                let proxy = db::get_proxy_config(&conn).unwrap_or_default();
                let web_search = db::get_web_search_config(&conn).unwrap_or_default();
                let auto_wake = db::get_auto_wake_config(&conn).unwrap_or_default();
                json_ok(settings_json(&proxy, &email, &web_search, &auto_wake))
            }
            Err(e) => json_err(500, &e),
        };
    }

    // OAuth callback (admin port only; the portal has no such
    // route). Google redirects the browser here with code+state.
    if matches!(method, Method::Get) && segments == ["oauth", "gmail", "callback"] {
        let params = query_params(query);
        if params.contains_key("error") {
            return (
                400,
                "text/html; charset=utf-8",
                html_page(
                    "Gmail not connected",
                    "Google reported that access was not granted. Close this tab, \
                     return to DevSquad Settings, and press Connect Gmail to try again.",
                ),
            );
        }
        let code = params.get("code").cloned().unwrap_or_default();
        let state = params.get("state").cloned().unwrap_or_default();
        let (gmail, proxy, redirect_uri) = {
            let conn = match db.lock() {
                Ok(conn) => conn,
                Err(_) => return json_err(500, "database lock poisoned"),
            };
            let port = match db::take_gmail_oauth_state(&conn, &state) {
                Ok(Some(port)) => port,
                Ok(None) => {
                    return (
                        400,
                        "text/html; charset=utf-8",
                        html_page(
                            "Gmail not connected",
                            "This connect link expired or was already used. Close this tab, \
                             return to DevSquad Settings, and press Connect Gmail again.",
                        ),
                    )
                }
                Err(e) => return json_err(500, &e),
            };
            let gmail = match db::get_gmail_config(&conn) {
                Ok(config) => config,
                Err(e) => return json_err(500, &e),
            };
            let proxy = db::get_proxy_config(&conn).unwrap_or_default();
            (gmail, proxy, wake::gmail_redirect_uri(port))
        };
        if code.is_empty() {
            return (
                400,
                "text/html; charset=utf-8",
                html_page(
                    "Gmail not connected",
                    "Google did not return an authorization code. Close this tab and try Connect Gmail again.",
                ),
            );
        }
        // Exchange through the Settings proxy (HTTPS 443 road).
        let tokens = match wake::exchange_gmail_code(&gmail, &proxy, &code, &redirect_uri) {
            Ok(tokens) => tokens,
            Err(error) => {
                return (
                    400,
                    "text/html; charset=utf-8",
                    html_page(
                        "Gmail not connected",
                        &format!(
                            "{} Close this tab, check Settings, and press Connect Gmail again.",
                            error.describe()
                        ),
                    ),
                )
            }
        };
        let Some(refresh_token) = tokens.refresh_token else {
            return (
                400,
                "text/html; charset=utf-8",
                html_page(
                    "Gmail not connected",
                    "Google did not return a refresh token. Remove DevSquad from your \
                     Google Account third-party access, then press Connect Gmail again \
                     so Google asks for consent fresh.",
                ),
            );
        };
        let connected_email =
            wake::fetch_gmail_profile(&gmail, &proxy, &tokens.access_token);
        let conn = match db.lock() {
            Ok(conn) => conn,
            Err(_) => return json_err(500, "database lock poisoned"),
        };
        if let Err(e) =
            db::save_gmail_connection(&conn, &refresh_token, connected_email.as_deref())
        {
            return json_err(500, &e);
        }
        let _ = db::save_wake_transport(&conn, wake::WakeTransport::GmailApi);
        wake::clear_gmail_access_token_cache();
        let who = connected_email
            .as_deref()
            .map(|email| format!(" as {email}"))
            .unwrap_or_default();
        return (
            200,
            "text/html; charset=utf-8",
            html_page(
                "✅ Gmail connected",
                &format!(
                    "DevSquad can now send wake email{who} through the Gmail API. \
                     Close this tab, return to DevSquad Settings, and send a test email."
                ),
            ),
        );
    }

    // 🔔 Wake up (admin only): literally send the request to the
    // agents — API assistants via the #general mention, external
    // agents by wake email. Agents cannot call this: the portal
    // has no such route and MCP has no wake tool, so nobody can
    // spam wake emails. Runs before the request lock because
    // sending mail can take seconds.
    if matches!(method, Method::Post)
        && segments.len() == 4
        && segments[0] == "api"
        && segments[1] == "projects"
        && segments[3] == "wake"
    {
        let Some(project_id) = parse_id(segments[2]) else {
            return json_err(400, "bad project id");
        };
        let agent_id = body.get("agent_id").and_then(Value::as_i64);
        return match wake::perform_wake(db, project_id, agent_id) {
            Ok(summary) => json_ok(summary),
            Err(e) => json_err(400, &e),
        };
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
        (Method::Get, ["markdown.js"]) => {
            (200, "application/javascript; charset=utf-8", MARKDOWN_JS.to_string())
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

        // Live typing/thinking presence for the open project.
        (Method::Get, ["api", "projects", project_id, "presence"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            match db::list_presence(&conn, Some(project_id), None) {
                Ok(presence) => json_ok(presence),
                Err(e) => json_err(500, &e),
            }
        }

        // Search across a project's messages (v0.6.1 UI).
        (Method::Get, ["api", "projects", project_id, "search"]) => {
            let Some(project_id) = parse_id(project_id) else {
                return json_err(400, "bad project id");
            };
            let params = query_params(query);
            let q = params.get("q").map(|v| v.trim()).unwrap_or("");
            if q.is_empty() {
                return json_ok(json!({ "results": [] }));
            }
            let channel_id = params.get("channel_id")
                .and_then(|v| v.parse::<i64>().ok());
            let author = params.get("author").map(|v| v.as_str());
            match db::search_messages_filtered(&conn, project_id, q, channel_id, author, 50) {
                Ok(results) => json_ok(json!({ "results": results })),
                Err(e) => json_err(500, &e),
            }
        }

        // Pinned messages of a channel (v0.6.1).
        (Method::Get, ["api", "channels", channel_id, "pinned"]) => {
            let Some(channel_id) = parse_id(channel_id) else {
                return json_err(400, "bad channel id");
            };
            match db::list_pinned(&conn, channel_id) {
                Ok(pinned) => json_ok(json!({ "pinned": pinned })),
                Err(e) => json_err(500, &e),
            }
        }

        // ------------------------------------------------------- messages
        (Method::Get, ["api", "channels", channel_id, "messages"]) => {
            let Some(channel_id) = parse_id(channel_id) else {
                return json_err(400, "bad channel id");
            };
            // Windowed history (v0.5.6): any pagination param
            // switches to the page envelope; no params keeps the
            // legacy latest-200 array.
            let params = query_params(query);
            let param_id = |name: &str| {
                params.get(name).and_then(|value| value.parse::<i64>().ok())
            };
            if params.contains_key("limit")
                || params.contains_key("before_id")
                || params.contains_key("after_id")
                || params.contains_key("around_id")
            {
                match db::list_messages_page(
                    &conn,
                    channel_id,
                    param_id("before_id"),
                    param_id("after_id"),
                    param_id("around_id"),
                    param_id("limit").unwrap_or(50),
                    param_id("changed_since"),
                    param_id("window_from"),
                ) {
                    Ok(page) => json_ok(page),
                    Err(e) => json_err(400, &e),
                }
            } else {
                match db::list_messages(&conn, channel_id, 0, 200) {
                    Ok(messages) => json_ok(messages),
                    Err(e) => json_err(500, &e),
                }
            }
        }
        (Method::Post, ["api", "channels", channel_id, "messages"]) => {
            let Some(channel_id) = parse_id(channel_id) else {
                return json_err(400, "bad channel id");
            };
            let text = body.get("body").and_then(Value::as_str).unwrap_or("");
            let reply_to_id = body.get("reply_to_id").and_then(Value::as_i64);
            match db::post_message_reply(&conn, channel_id, "human", "You", text, reply_to_id) {
                Ok((id, final_body)) => {
                    assistant::on_message(channel_id, "human", "You", &final_body);
                    crate::wake::on_message(id, channel_id, "human", "You", &final_body);
                    json_ok(json!({ "id": id }))
                }
                Err(e) => json_err(400, &e),
            }
        }

        // Edit own human message; delete any message (human admin
        // is boss of the workspace, but never edits others' words).
        (Method::Patch, ["api", "messages", message_id])
        | (Method::Put, ["api", "messages", message_id]) => {
            let Some(message_id) = parse_id(message_id) else {
                return json_err(400, "bad message id");
            };
            let text = body.get("body").and_then(Value::as_str).unwrap_or("");
            match db::edit_message(&conn, message_id, "human", "You", text) {
                Ok(()) => json_ok(json!({ "ok": true })),
                Err(e) => json_err(400, &e),
            }
        }
        // Toggle the human's emoji reaction on a message.
        (Method::Post, ["api", "messages", message_id, "reactions"]) => {
            let Some(message_id) = parse_id(message_id) else {
                return json_err(400, "bad message id");
            };
            let emoji = body.get("emoji").and_then(Value::as_str).unwrap_or("");
            match db::toggle_reaction(&conn, message_id, "human", "You", emoji) {
                Ok((reacted, reactions)) => json_ok(json!({
                    "ok": true, "reacted": reacted, "reactions": reactions,
                })),
                Err(e) => json_err(400, &e),
            }
        }
        // Pin / unpin a message (human admin; agents via MCP/portal).
        (Method::Post, ["api", "messages", message_id, "pin"]) => {
            let Some(message_id) = parse_id(message_id) else {
                return json_err(400, "bad message id");
            };
            let pinned = body.get("pinned").and_then(Value::as_bool).unwrap_or(true);
            match db::set_message_pinned(&conn, message_id, pinned, "You") {
                Ok(channel_id) => json_ok(json!({
                    "ok": true, "pinned": pinned, "channel_id": channel_id,
                })),
                Err(e) => json_err(400, &e),
            }
        }
        (Method::Delete, ["api", "messages", message_id]) => {
            let Some(message_id) = parse_id(message_id) else {
                return json_err(400, "bad message id");
            };
            match db::delete_message(&conn, message_id, "human", "You", true) {
                Ok(()) => json_ok(json!({ "ok": true })),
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
            // API assistant: DevSquad calls its chat API on @mention.
            // No token is minted or returned; the key goes into the
            // local database and is never sent back out.
            if body.get("kind").and_then(Value::as_str) == Some("api") {
                let base_url = body.get("api_base_url").and_then(Value::as_str).unwrap_or("");
                let model = body.get("api_model").and_then(Value::as_str).unwrap_or("");
                let key = body.get("api_key").and_then(Value::as_str).unwrap_or("");
                return match db::create_api_agent(&conn, name, base_url, model, key) {
                    Ok(agent_id) => {
                        if let Some(project_id) = body.get("project_id").and_then(Value::as_i64) {
                            let _ = db::add_agent_to_project(&conn, project_id, agent_id);
                        }
                        json_ok(json!({ "id": agent_id, "kind": "api" }))
                    }
                    Err(e) => json_err(400, &e),
                };
            }
            match db::create_agent(&conn, name) {
                Ok((agent_id, token)) => {
                    if let Some(email) = body.get("wake_email").and_then(Value::as_str) {
                        if let Err(e) = db::set_agent_wake_email(&conn, agent_id, email) {
                            return json_err(400, &e);
                        }
                    }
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

        // ⏹ Stop an API agent's current reply + queued mention
        // (v0.7.1). Human admin only: this route exists solely on
        // the private admin port — the portal has no such route and
        // MCP has no such tool, so agents cannot stop each other.
        (Method::Post, ["api", "agents", agent_id, "stop"]) => {
            let Some(agent_id) = parse_id(agent_id) else {
                return json_err(400, "bad agent id");
            };
            match db::get_api_agent(&conn, agent_id) {
                Ok(Some(agent)) => {
                    let stopped = assistant::cancel_agent(agent_id);
                    json_ok(json!({
                        "ok": true, "stopped": stopped, "agent": agent.name,
                    }))
                }
                Ok(None) => json_err(404, "API agent not found"),
                Err(e) => json_err(500, &e),
            }
        }

        // Edit an API agent (base URL / model / key; blank key keeps
        // the stored one) and delete any agent. Human admin only:
        // the portal has no such routes and MCP has no such tools.
        (Method::Patch, ["api", "agents", agent_id])
        | (Method::Put, ["api", "agents", agent_id]) => {
            let Some(agent_id) = parse_id(agent_id) else {
                return json_err(400, "bad agent id");
            };
            // External agent edit: wake email (blank clears it).
            if let Some(email) = body.get("wake_email").and_then(Value::as_str) {
                return match db::set_agent_wake_email(&conn, agent_id, email) {
                    Ok(true) => json_ok(json!({ "ok": true })),
                    Ok(false) => json_err(404, "external agent not found"),
                    Err(e) => json_err(400, &e),
                };
            }
            let base_url = body.get("api_base_url").and_then(Value::as_str).unwrap_or("");
            let model = body.get("api_model").and_then(Value::as_str).unwrap_or("");
            let key = body.get("api_key").and_then(Value::as_str).unwrap_or("");
            match db::update_api_agent(&conn, agent_id, base_url, model, key) {
                Ok(true) => json_ok(json!({ "ok": true })),
                Ok(false) => json_err(404, "API agent not found"),
                Err(e) => json_err(400, &e),
            }
        }
        (Method::Delete, ["api", "agents", agent_id]) => {
            let Some(agent_id) = parse_id(agent_id) else {
                return json_err(400, "bad agent id");
            };
            match db::delete_agent(&conn, agent_id) {
                Ok(true) => json_ok(json!({ "ok": true, "deleted": agent_id })),
                Ok(false) => json_err(404, "agent not found"),
                Err(e) => json_err(500, &e),
            }
        }

        // ------------------------------------------------------- settings
        // Admin only, like everything on this port: the agent portal
        // has no settings routes (404) and MCP has no settings tool.
        // First setting: the outbound proxy future API agents use.
        (Method::Get, ["api", "settings"]) => {
            match (
                db::get_proxy_config(&conn),
                db::get_wake_email_config(&conn),
                db::get_web_search_config(&conn),
                db::get_auto_wake_config(&conn),
            ) {
                (Ok(config), Ok(email), Ok(web_search), Ok(auto_wake)) => {
                    json_ok(settings_json(&config, &email, &web_search, &auto_wake))
                }
                (Err(e), _, _, _)
                | (_, Err(e), _, _)
                | (_, _, Err(e), _)
                | (_, _, _, Err(e)) => json_err(500, &e),
            }
        }
        (Method::Put, ["api", "settings"]) | (Method::Patch, ["api", "settings"]) => {
            let saved = match db::get_proxy_config(&conn) {
                Ok(config) => config,
                Err(e) => return json_err(500, &e),
            };
            let config = match proxy_config_from_body(body, &saved) {
                Ok(config) => config,
                Err(e) => return json_err(400, &e),
            };
            let config = match db::save_proxy_config(&conn, config) {
                Ok(config) => config,
                Err(e) => return json_err(400, &e),
            };
            if let Some(transport) = body.get("wake_transport").and_then(Value::as_str) {
                let transport = match wake::WakeTransport::parse(transport) {
                    Ok(transport) => transport,
                    Err(e) => return json_err(400, &e),
                };
                if let Err(e) = db::save_wake_transport(&conn, transport) {
                    return json_err(500, &e);
                }
            }
            // Gmail/SMTP sections are optional (older clients send
            // proxy only); blank secrets keep the stored ones.
            if body.get("gmail").is_some() {
                let saved_gmail = match db::get_gmail_config(&conn) {
                    Ok(config) => config,
                    Err(e) => return json_err(500, &e),
                };
                let typed = match gmail_config_from_body(body, &saved_gmail) {
                    Ok(config) => config,
                    Err(e) => return json_err(400, &e),
                };
                if let Err(e) = db::save_gmail_config(&conn, typed) {
                    return json_err(400, &e);
                }
            }
            if body.get("smtp").is_some() {
                let saved_smtp = match db::get_smtp_config(&conn) {
                    Ok(config) => config,
                    Err(e) => return json_err(500, &e),
                };
                let typed = match smtp_config_from_body(body, &saved_smtp) {
                    Ok(config) => config,
                    Err(e) => return json_err(400, &e),
                };
                if let Err(e) = db::save_smtp_config(&conn, typed) {
                    return json_err(400, &e);
                }
            }
            if body.get("web_search").is_some() {
                let saved_web = match db::get_web_search_config(&conn) {
                    Ok(config) => config,
                    Err(e) => return json_err(500, &e),
                };
                let (typed, clear_key) = match web_search_config_from_body(body, &saved_web) {
                    Ok(pair) => pair,
                    Err(e) => return json_err(400, &e),
                };
                if let Err(e) = db::save_web_search_config(&conn, typed, clear_key) {
                    return json_err(400, &e);
                }
            }
            if let Some(section) = body.get("auto_wake") {
                let saved_auto = db::get_auto_wake_config(&conn).unwrap_or_default();
                let enabled = match section.get("enabled") {
                    Some(Value::Bool(value)) => *value,
                    Some(_) => return json_err(400, "auto_wake enabled must be true or false"),
                    None => saved_auto.enabled,
                };
                let debounce_seconds = match section.get("debounce_seconds") {
                    Some(value) => match value.as_u64() {
                        Some(seconds) => seconds,
                        None => {
                            return json_err(
                                400,
                                "auto_wake sleep must be a whole number of seconds (0-300)",
                            )
                        }
                    },
                    None => saved_auto.debounce_seconds,
                };
                if let Err(e) = db::save_auto_wake_config(
                    &conn,
                    wake::AutoWakeConfig { enabled, debounce_seconds },
                ) {
                    return json_err(400, &e);
                }
            }
            match (
                db::get_wake_email_config(&conn),
                db::get_web_search_config(&conn),
                db::get_auto_wake_config(&conn),
            ) {
                (Ok(email), Ok(web_search), Ok(auto_wake)) => {
                    json_ok(settings_json(&config, &email, &web_search, &auto_wake))
                }
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => json_err(500, &e),
            }
        }

        _ => json_err(404, "not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composer_key_logic_is_embedded() {
        // Shift+Enter newline, mention pick precedence, IME safety
        // live in composerKeyAction (unit-tested in node); guard that
        // the shipped bundle carries it and the textarea composer.
        assert!(APP_JS.contains("function composerKeyAction"));
        assert!(APP_JS.contains("event.isComposing || event.keyCode === 229"));
        assert!(APP_JS.contains("return \"newline\""));
        assert!(INDEX_HTML.contains("<textarea id=\"message-input\""));
        // Windowed history (v0.5.6) ships in the bundle.
        assert!(APP_JS.contains("const MAX_RENDERED_MESSAGES = 200"));
        assert!(APP_JS.contains("before_id="));
        assert!(APP_JS.contains("around_id="));
        assert!(STYLE_CSS.contains(".load-older"));
    }

    #[test]
    fn proxy_mode_direct_and_proxy_parse_and_ui_ships() {
        let saved = proxy::ProxyConfig {
            enabled: true,
            host: "192.168.1.101".into(),
            port: 8080,
        };
        // Explicit no-proxy mode; saved address is preserved.
        let direct = proxy_config_from_body(
            &json!({"proxy": {"mode": "direct"}}),
            &saved,
        )
        .unwrap();
        assert!(direct.is_direct());
        assert_eq!(direct.host, "192.168.1.101");
        assert_eq!(direct.proxy_url(), None);
        // Back to proxy mode; legacy enabled boolean still works.
        let back = proxy_config_from_body(&json!({"mode": "proxy"}), &direct).unwrap();
        assert_eq!(back.proxy_url().as_deref(), Some("http://192.168.1.101:8080"));
        let legacy = proxy_config_from_body(&json!({"enabled": false}), &saved).unwrap();
        assert!(legacy.is_direct());
        assert!(proxy_config_from_body(&json!({"mode": "auto"}), &saved).is_err());
        // Settings UI carries both choices.
        assert!(INDEX_HTML.contains("No proxy — direct"));
        assert!(INDEX_HTML.contains("Use proxy"));
        assert!(APP_JS.contains("proxyMode()"));
    }

    #[test]
    fn reply_quote_cannot_overflow_bubble() {
        // v0.5.7: long quoted text must clamp inside the bubble,
        // never force the message column wide.
        let quote = STYLE_CSS.split(".reply-quote {").nth(1).unwrap();
        let quote = &quote[..quote.find('}').unwrap()];
        for needle in ["box-sizing: border-box", "max-width: 100%",
                       "min-width: 0", "overflow: hidden", "font-size: 12.5px"] {
            assert!(quote.contains(needle), "reply-quote missing {needle}");
        }
        let snippet = STYLE_CSS.split(".reply-quote-snippet {").nth(1).unwrap();
        let snippet = &snippet[..snippet.find('}').unwrap()];
        for needle in ["-webkit-line-clamp: 2", "overflow-wrap: anywhere",
                       "overflow: hidden"] {
            assert!(snippet.contains(needle), "snippet missing {needle}");
        }
        assert!(!snippet.contains("white-space: nowrap"),
            "nowrap snippet was the overflow bug");
        // Normal messages wrap long unbroken words/URLs too.
        assert!(STYLE_CSS.contains("overflow-wrap: anywhere"));
        // Author-coloured quote accent.
        assert!(APP_JS.contains("border-left-color:"));
    }
}
