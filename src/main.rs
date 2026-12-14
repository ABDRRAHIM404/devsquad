//! DevSquad — a local app where you and your AI agents work on projects
//! together, chatting like a Discord server per project.
//!
//! Usage:
//!   devsquad                      start the server (chat UI + MCP + agent portal)
//!   devsquad serve --port 8787    same, on a chosen port
//!   devsquad mcp-stdio            MCP over stdin/stdout, for agents on this PC
//!                                 (token from --token or $DEVSQUAD_TOKEN)
//!
//! Options:
//!   --db <path>     database file (default ~/.local/share/devsquad/devsquad.db)
//!   --port <port>   port for serve (default 8787)
//!   --portal-port <port>  agent portal port (default 8788, 0 disables;
//!                         or $DEVSQUAD_PORTAL_PORT)
//!   --mcp-port <port>     public MCP-only port (default 8789, 0 disables;
//!                         or $DEVSQUAD_MCP_PORT)
//!   --token <token> agent token for mcp-stdio

mod assistant;
mod attachments;
mod markdown;
mod avatars;
mod db;
mod mcp;
mod portal;
mod public_mcp;
mod proxy;
mod server;
mod tailscale;
mod wake;
mod web;

use rusqlite::Connection;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn default_db_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let dir = PathBuf::from(home).join(".local/share/devsquad");
        let _ = std::fs::create_dir_all(&dir);
        dir.join("devsquad.db")
    } else {
        PathBuf::from("devsquad.db")
    }
}

struct Options {
    command: String,
    db_path: PathBuf,
    port: u16,
    portal_port: u16,
    mcp_port: u16,
    token: Option<String>,
}

fn parse_args() -> Options {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut options = Options {
        command: "serve".to_string(),
        db_path: default_db_path(),
        port: 8787,
        portal_port: std::env::var("DEVSQUAD_PORTAL_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8788),
        mcp_port: std::env::var("DEVSQUAD_MCP_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8789),
        token: std::env::var("DEVSQUAD_TOKEN").ok(),
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "serve" | "mcp-stdio" => options.command = args[i].clone(),
            "--db" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    options.db_path = PathBuf::from(path);
                }
            }
            "--port" => {
                i += 1;
                if let Some(port) = args.get(i).and_then(|p| p.parse().ok()) {
                    options.port = port;
                }
            }
            "--portal-port" => {
                i += 1;
                if let Some(port) = args.get(i).and_then(|p| p.parse().ok()) {
                    options.portal_port = port;
                }
            }
            "--mcp-port" => {
                i += 1;
                if let Some(port) = args.get(i).and_then(|p| p.parse().ok()) {
                    options.mcp_port = port;
                }
            }
            "--token" => {
                i += 1;
                options.token = args.get(i).cloned();
            }
            "--help" | "-h" => {
                println!(
                    "DevSquad {}\n\n\
                     Usage:\n  \
                     devsquad                      start the server (chat UI + MCP)\n  \
                     devsquad serve --port 8787    same, on a chosen port\n  \
                     devsquad mcp-stdio            MCP over stdin/stdout for local agents\n\n\
                     Options:\n  \
                     --db <path>     database file\n  \
                     --port <port>   port for serve (default 8787)\n  \
                     --portal-port <port>  agent portal port (default 8788, 0 disables)\n  \
                     --mcp-port <port>     public MCP-only port (default 8789, 0 disables)\n  \
                     --token <token> agent token for mcp-stdio (or $DEVSQUAD_TOKEN)",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            "--version" | "-V" => {
                println!("devsquad {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    options
}

fn open_db(path: &PathBuf) -> Connection {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let conn = Connection::open(path).unwrap_or_else(|e| {
        eprintln!("could not open database {}: {e}", path.display());
        std::process::exit(1);
    });
    if let Err(e) = db::init(&conn) {
        eprintln!("could not set up database: {e}");
        std::process::exit(1);
    }
    conn
}

/// MCP over stdin/stdout: one JSON-RPC message per line.
/// This is how agents running on the same PC connect.
fn run_mcp_stdio(shared: Arc<Mutex<Connection>>, token: Option<String>) {
    let token = match token {
        Some(token) if !token.trim().is_empty() => token,
        _ => {
            eprintln!("mcp-stdio needs an agent token: pass --token or set DEVSQUAD_TOKEN");
            std::process::exit(2);
        }
    };
    let agent = {
        let conn = shared.lock().unwrap();
        db::agent_by_token(&conn, &token)
    };
    let agent = match agent {
        Ok(Some(agent)) => agent,
        Ok(None) => {
            eprintln!("invalid agent token");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("database error: {e}");
            std::process::exit(1);
        }
    };

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let request: serde_json::Value = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(_) => continue,
        };
        let response = {
            let conn = shared.lock().unwrap();
            mcp::handle(&conn, agent.0, &agent.1, &request)
        };
        if let Some(response) = response {
            let _ = writeln!(stdout, "{response}");
            let _ = stdout.flush();
        }
    }
}

fn main() {
    let options = parse_args();
    attachments::init(&options.db_path);
    let conn = open_db(&options.db_path);

    let shared = Arc::new(Mutex::new(conn));
    // The API assistant coordinator: @mentions of API agents are
    // answered in the background, in both serve and stdio modes.
    assistant::init(Arc::clone(&shared));
    // Auto wake on @mention (v0.8.4): debounced wake email for
    // external agents with a wake address.
    wake::init_auto_wake(Arc::clone(&shared));
    match options.command.as_str() {
        "mcp-stdio" => run_mcp_stdio(shared, options.token),
        _ => {
            // The agent portal runs on its own port in its own thread.
            // If it cannot start, log it clearly and keep the admin
            // server (chat UI + MCP) running without it.
            if options.portal_port == 0 {
                println!("Agent portal disabled (--portal-port 0).");
            } else if options.portal_port == options.port {
                eprintln!(
                    "agent portal disabled: portal port {} is the same as the admin port",
                    options.portal_port
                );
            } else {
                let portal_db = Arc::clone(&shared);
                let portal_port = options.portal_port;
                std::thread::spawn(move || {
                    if let Err(e) = portal::serve(portal_db, portal_port) {
                        eprintln!("agent portal disabled: {e}");
                        eprintln!("the admin chat UI and MCP keep running normally.");
                    }
                });
            }
            // The public MCP-only listener (cloud agents like Manus /
            // Genspark) runs on its own port in its own thread. Only
            // POST /mcp exists there; if it cannot start, log it and
            // keep the admin server running without it. NEVER funnel
            // the admin port instead.
            if options.mcp_port == 0 {
                println!("Public MCP listener disabled (--mcp-port 0).");
            } else if options.mcp_port == options.port
                || options.mcp_port == options.portal_port
            {
                eprintln!(
                    "public MCP listener disabled: MCP port {} clashes with the admin/portal port",
                    options.mcp_port
                );
            } else {
                let mcp_db = Arc::clone(&shared);
                let mcp_port = options.mcp_port;
                std::thread::spawn(move || {
                    if let Err(e) = public_mcp::serve(mcp_db, mcp_port) {
                        eprintln!("public MCP listener disabled: {e}");
                        eprintln!("the admin chat UI and MCP keep running normally.");
                    }
                });
            }
            if let Err(e) = server::serve(shared, options.port) {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }
}
