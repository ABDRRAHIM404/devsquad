//! All database work lives here. One SQLite file holds everything:
//! projects, channels, messages, tasks and agents.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

pub type DbResult<T> = Result<T, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Create the tables if they do not exist yet. Safe to run every start.
pub fn init(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS projects (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            name        TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            created_at  INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS channels (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            name       TEXT NOT NULL,
            purpose    TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            UNIQUE(project_id, name)
        );

        CREATE TABLE IF NOT EXISTS agents (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            name         TEXT NOT NULL UNIQUE,
            token_hash   TEXT NOT NULL,
            created_at   INTEGER NOT NULL,
            last_seen_at INTEGER
        );

        CREATE TABLE IF NOT EXISTS project_agents (
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            agent_id   INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
            PRIMARY KEY (project_id, agent_id)
        );

        CREATE TABLE IF NOT EXISTS messages (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            channel_id  INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
            author_type TEXT NOT NULL,  -- 'human', 'agent' or 'system'
            author_name TEXT NOT NULL,
            body        TEXT NOT NULL,
            created_at  INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS tasks (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id       INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            title            TEXT NOT NULL,
            description      TEXT NOT NULL DEFAULT '',
            status           TEXT NOT NULL DEFAULT 'todo', -- todo, building, review, done
            assignee_agent_id INTEGER REFERENCES agents(id),
            submission       TEXT NOT NULL DEFAULT '',
            created_at       INTEGER NOT NULL,
            updated_at       INTEGER NOT NULL
        );

        -- Browser sessions for the agent portal (v0.2). Only hashes of
        -- the session and CSRF tokens are stored, never the raw values.
        CREATE TABLE IF NOT EXISTS portal_sessions (
            token_hash TEXT PRIMARY KEY,
            agent_id   INTEGER NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
            csrf_hash  TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        ",
    )
    .map_err(err)
}

/// The six channels every new project starts with.
pub const DEFAULT_CHANNELS: [(&str, &str); 6] = [
    ("general", "Everyday talk and questions"),
    ("ideas", "Raw proposals, nothing committed yet"),
    ("building", "Work in progress"),
    ("review", "Submissions waiting for approval"),
    ("debugging", "Bugs and fixes"),
    ("decisions", "Final choices, locked. Every agent must follow these."),
];

// ---------------------------------------------------------------- projects

pub fn create_project(conn: &Connection, name: &str, description: &str) -> DbResult<i64> {
    let name = name.trim();
    if name.is_empty() {
        return Err("project name is empty".into());
    }
    conn.execute(
        "INSERT INTO projects (name, description, created_at) VALUES (?1, ?2, ?3)",
        params![name, description.trim(), now()],
    )
    .map_err(err)?;
    let project_id = conn.last_insert_rowid();
    for (channel_name, purpose) in DEFAULT_CHANNELS {
        conn.execute(
            "INSERT INTO channels (project_id, name, purpose, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![project_id, channel_name, purpose, now()],
        )
        .map_err(err)?;
    }
    Ok(project_id)
}

pub fn list_projects(conn: &Connection) -> DbResult<Value> {
    let mut stmt = conn
        .prepare("SELECT id, name, description, created_at FROM projects ORDER BY id")
        .map_err(err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "name": row.get::<_, String>(1)?,
                "description": row.get::<_, String>(2)?,
                "created_at": row.get::<_, i64>(3)?,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    Ok(Value::Array(out))
}

/// Projects one agent is allowed to see (it must be added to the project).
pub fn list_projects_for_agent(conn: &Connection, agent_id: i64) -> DbResult<Value> {
    let mut stmt = conn
        .prepare(
            "SELECT p.id, p.name, p.description, p.created_at
             FROM projects p
             JOIN project_agents pa ON pa.project_id = p.id
             WHERE pa.agent_id = ?1
             ORDER BY p.id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![agent_id], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "name": row.get::<_, String>(1)?,
                "description": row.get::<_, String>(2)?,
                "created_at": row.get::<_, i64>(3)?,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    Ok(Value::Array(out))
}

// ---------------------------------------------------------------- channels

pub fn create_channel(
    conn: &Connection,
    project_id: i64,
    name: &str,
    purpose: &str,
) -> DbResult<i64> {
    let name = name.trim().trim_start_matches('#').to_lowercase();
    if name.is_empty() {
        return Err("channel name is empty".into());
    }
    conn.execute(
        "INSERT INTO channels (project_id, name, purpose, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![project_id, name, purpose.trim(), now()],
    )
    .map_err(err)?;
    Ok(conn.last_insert_rowid())
}

pub fn list_channels(conn: &Connection, project_id: i64) -> DbResult<Value> {
    // Includes cheap per-channel message stats so the UI can compute
    // unread badges from its local last-read state in the normal poll.
    // Extra fields are harmless for MCP list_channels consumers.
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.project_id, c.name, c.purpose,
                    (SELECT COUNT(*) FROM messages m WHERE m.channel_id = c.id),
                    COALESCE((SELECT MAX(m.id) FROM messages m
                              WHERE m.channel_id = c.id), 0),
                    (SELECT m.author_name FROM messages m
                     WHERE m.channel_id = c.id ORDER BY m.id DESC LIMIT 1),
                    (SELECT m.author_type FROM messages m
                     WHERE m.channel_id = c.id ORDER BY m.id DESC LIMIT 1)
             FROM channels c
             WHERE c.project_id = ?1 ORDER BY c.id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "project_id": row.get::<_, i64>(1)?,
                "name": row.get::<_, String>(2)?,
                "purpose": row.get::<_, String>(3)?,
                "message_count": row.get::<_, i64>(4)?,
                "latest_message_id": row.get::<_, i64>(5)?,
                "latest_author_name": row.get::<_, Option<String>>(6)?,
                "latest_author_type": row.get::<_, Option<String>>(7)?,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    Ok(Value::Array(out))
}

pub fn project_of_channel(conn: &Connection, channel_id: i64) -> DbResult<Option<i64>> {
    conn.query_row(
        "SELECT project_id FROM channels WHERE id = ?1",
        params![channel_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(err)
}

fn channel_id_by_name(
    conn: &Connection,
    project_id: i64,
    name: &str,
) -> DbResult<Option<i64>> {
    conn.query_row(
        "SELECT id FROM channels WHERE project_id = ?1 AND name = ?2",
        params![project_id, name],
        |row| row.get(0),
    )
    .optional()
    .map_err(err)
}

// ---------------------------------------------------------------- messages

pub fn post_message(
    conn: &Connection,
    channel_id: i64,
    author_type: &str,
    author_name: &str,
    body: &str,
) -> DbResult<i64> {
    let body = body.trim();
    if body.is_empty() {
        return Err("message is empty".into());
    }
    conn.execute(
        "INSERT INTO messages (channel_id, author_type, author_name, body, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![channel_id, author_type, author_name, body, now()],
    )
    .map_err(err)?;
    Ok(conn.last_insert_rowid())
}

pub fn list_messages(
    conn: &Connection,
    channel_id: i64,
    after_id: i64,
    limit: i64,
) -> DbResult<Value> {
    let limit = limit.clamp(1, 500);
    let mut stmt = conn
        .prepare(
            "SELECT id, channel_id, author_type, author_name, body, created_at
             FROM messages
             WHERE channel_id = ?1 AND id > ?2
             ORDER BY id DESC LIMIT ?3",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![channel_id, after_id, limit], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "channel_id": row.get::<_, i64>(1)?,
                "author_type": row.get::<_, String>(2)?,
                "author_name": row.get::<_, String>(3)?,
                "body": row.get::<_, String>(4)?,
                "created_at": row.get::<_, i64>(5)?,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    out.reverse(); // oldest first, like a chat
    Ok(Value::Array(out))
}

// ------------------------------------------------------------------ agents

pub fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Random hex string with `count` bytes of entropy from /dev/urandom.
pub fn random_hex(count: usize) -> String {
    let mut bytes = vec![0u8; count];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let _ = file.read_exact(&mut bytes);
    } else {
        // Fallback if /dev/urandom is unavailable (should not happen on Linux).
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = ((seed >> (i % 16)) & 0xff) as u8 ^ (i as u8).wrapping_mul(37);
        }
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn new_token() -> String {
    format!("ds_{}", random_hex(24))
}

/// Create an agent. Returns (agent_id, token). The token is shown once;
/// only its hash is stored.
pub fn create_agent(conn: &Connection, name: &str) -> DbResult<(i64, String)> {
    let name = name.trim();
    if name.is_empty() {
        return Err("agent name is empty".into());
    }
    let token = new_token();
    conn.execute(
        "INSERT INTO agents (name, token_hash, created_at) VALUES (?1, ?2, ?3)",
        params![name, hash_token(&token), now()],
    )
    .map_err(err)?;
    Ok((conn.last_insert_rowid(), token))
}

/// All agents, with a flag saying whether each is a member of this project.
pub fn list_agents(conn: &Connection, project_id: i64) -> DbResult<Value> {
    let mut stmt = conn
        .prepare(
            "SELECT a.id, a.name, a.last_seen_at,
                    EXISTS(SELECT 1 FROM project_agents pa
                           WHERE pa.agent_id = a.id AND pa.project_id = ?1)
             FROM agents a ORDER BY a.id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "name": row.get::<_, String>(1)?,
                "last_seen_at": row.get::<_, Option<i64>>(2)?,
                "member": row.get::<_, i64>(3)? != 0,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    Ok(Value::Array(out))
}

pub fn add_agent_to_project(
    conn: &Connection,
    project_id: i64,
    agent_id: i64,
) -> DbResult<()> {
    conn.execute(
        "INSERT OR IGNORE INTO project_agents (project_id, agent_id) VALUES (?1, ?2)",
        params![project_id, agent_id],
    )
    .map_err(err)?;
    Ok(())
}

pub fn agent_can_access_project(
    conn: &Connection,
    agent_id: i64,
    project_id: i64,
) -> DbResult<bool> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM project_agents WHERE agent_id = ?1 AND project_id = ?2",
            params![agent_id, project_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    Ok(count > 0)
}

/// Check a token. Returns (agent_id, agent_name) and updates last-seen.
pub fn agent_by_token(conn: &Connection, token: &str) -> DbResult<Option<(i64, String)>> {
    let found = conn
        .query_row(
            "SELECT id, name FROM agents WHERE token_hash = ?1",
            params![hash_token(token.trim())],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(err)?;
    if let Some((agent_id, _)) = &found {
        let _ = conn.execute(
            "UPDATE agents SET last_seen_at = ?1 WHERE id = ?2",
            params![now(), agent_id],
        );
    }
    Ok(found)
}

/// Mark an agent as seen just now (portal and MCP activity).
pub fn touch_agent(conn: &Connection, agent_id: i64) {
    let _ = conn.execute(
        "UPDATE agents SET last_seen_at = ?1 WHERE id = ?2",
        params![now(), agent_id],
    );
}

// ---------------------------------------------------------- portal sessions

/// How long a portal login lasts: 7 days.
pub const PORTAL_SESSION_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Create a portal browser session for an agent.
/// Returns (raw session token for the cookie, raw CSRF token for forms).
/// Only hashes of both are stored.
pub fn create_portal_session(conn: &Connection, agent_id: i64) -> DbResult<(String, String)> {
    // Opportunistic cleanup so the table cannot grow forever.
    let _ = conn.execute(
        "DELETE FROM portal_sessions WHERE expires_at <= ?1",
        params![now()],
    );
    let session_token = format!("dsps_{}", random_hex(32));
    // The CSRF token is derived from the session token, so any page can
    // embed it in forms and the server can verify it against the stored
    // hash without ever storing the raw value.
    let csrf_token = hash_token(&format!("csrf:{session_token}"));
    conn.execute(
        "INSERT INTO portal_sessions (token_hash, agent_id, csrf_hash, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            hash_token(&session_token),
            agent_id,
            hash_token(&csrf_token),
            now(),
            now() + PORTAL_SESSION_SECONDS
        ],
    )
    .map_err(err)?;
    Ok((session_token, csrf_token))
}

/// Resolve a portal session cookie to (agent_id, agent_name, csrf_hash).
/// Expired sessions are deleted and treated as logged out.
/// Also updates the agent's last-seen time.
pub fn portal_session_agent(
    conn: &Connection,
    session_token: &str,
) -> DbResult<Option<(i64, String, String)>> {
    let token_hash = hash_token(session_token.trim());
    let found = conn
        .query_row(
            "SELECT s.agent_id, a.name, s.csrf_hash, s.expires_at
             FROM portal_sessions s
             JOIN agents a ON a.id = s.agent_id
             WHERE s.token_hash = ?1",
            params![token_hash],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(err)?;
    match found {
        Some((agent_id, name, csrf_hash, expires_at)) if expires_at > now() => {
            touch_agent(conn, agent_id);
            Ok(Some((agent_id, name, csrf_hash)))
        }
        Some(_) => {
            let _ = conn.execute(
                "DELETE FROM portal_sessions WHERE token_hash = ?1",
                params![token_hash],
            );
            Ok(None)
        }
        None => Ok(None),
    }
}

pub fn delete_portal_session(conn: &Connection, session_token: &str) {
    let _ = conn.execute(
        "DELETE FROM portal_sessions WHERE token_hash = ?1",
        params![hash_token(session_token.trim())],
    );
}

/// One project by id: (name, description).
pub fn get_project(conn: &Connection, project_id: i64) -> DbResult<Option<(String, String)>> {
    conn.query_row(
        "SELECT name, description FROM projects WHERE id = ?1",
        params![project_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(err)
}

/// One channel by id: (project_id, name, purpose).
pub fn get_channel(
    conn: &Connection,
    channel_id: i64,
) -> DbResult<Option<(i64, String, String)>> {
    conn.query_row(
        "SELECT project_id, name, purpose FROM channels WHERE id = ?1",
        params![channel_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .optional()
    .map_err(err)
}

// ------------------------------------------------------------------- tasks

/// Shared validation for creating and editing a task, so both paths
/// enforce exactly the same rules. Returns the trimmed fields.
fn validate_task_fields<'a>(title: &'a str, description: &'a str) -> DbResult<(&'a str, &'a str)> {
    let title = title.trim();
    let description = description.trim();
    if title.is_empty() {
        return Err("task title is empty".into());
    }
    if title.chars().count() > 200 {
        return Err("task title is too long (max 200 characters)".into());
    }
    if description.chars().count() > 5000 {
        return Err("task description is too long (max 5000 characters)".into());
    }
    Ok((title, description))
}

pub fn create_task(
    conn: &Connection,
    project_id: i64,
    title: &str,
    description: &str,
) -> DbResult<i64> {
    let (title, description) = validate_task_fields(title, description)?;
    conn.execute(
        "INSERT INTO tasks (project_id, title, description, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'todo', ?4, ?4)",
        params![project_id, title, description, now()],
    )
    .map_err(err)?;
    Ok(conn.last_insert_rowid())
}

pub fn list_tasks(conn: &Connection, project_id: i64) -> DbResult<Value> {
    let mut stmt = conn
        .prepare(
            "SELECT t.id, t.project_id, t.title, t.description, t.status,
                    t.submission, t.created_at, t.updated_at, a.name
             FROM tasks t
             LEFT JOIN agents a ON a.id = t.assignee_agent_id
             WHERE t.project_id = ?1
             ORDER BY t.id DESC",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "project_id": row.get::<_, i64>(1)?,
                "title": row.get::<_, String>(2)?,
                "description": row.get::<_, String>(3)?,
                "status": row.get::<_, String>(4)?,
                "submission": row.get::<_, String>(5)?,
                "created_at": row.get::<_, i64>(6)?,
                "updated_at": row.get::<_, i64>(7)?,
                "assignee": row.get::<_, Option<String>>(8)?,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    Ok(Value::Array(out))
}

/// One task as JSON, same shape as `list_tasks` entries.
pub fn get_task(conn: &Connection, task_id: i64) -> DbResult<Option<Value>> {
    conn.query_row(
        "SELECT t.id, t.project_id, t.title, t.description, t.status,
                t.submission, t.created_at, t.updated_at, a.name
         FROM tasks t
         LEFT JOIN agents a ON a.id = t.assignee_agent_id
         WHERE t.id = ?1",
        params![task_id],
        |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "project_id": row.get::<_, i64>(1)?,
                "title": row.get::<_, String>(2)?,
                "description": row.get::<_, String>(3)?,
                "status": row.get::<_, String>(4)?,
                "submission": row.get::<_, String>(5)?,
                "created_at": row.get::<_, i64>(6)?,
                "updated_at": row.get::<_, i64>(7)?,
                "assignee": row.get::<_, Option<String>>(8)?,
            }))
        },
    )
    .optional()
    .map_err(err)
}

/// Human-only edit (admin API): title + description only. Status,
/// assignee and submission are untouched, so editing a task that is
/// being built or is in review is safe. `Ok(None)` = no such task.
pub fn update_task(
    conn: &Connection,
    task_id: i64,
    title: &str,
    description: &str,
) -> DbResult<Option<Value>> {
    let (title, description) = validate_task_fields(title, description)?;
    let changed = conn
        .execute(
            "UPDATE tasks SET title = ?1, description = ?2, updated_at = ?3
             WHERE id = ?4",
            params![title, description, now(), task_id],
        )
        .map_err(err)?;
    if changed == 0 {
        return Ok(None);
    }
    get_task(conn, task_id)
}

/// Human-only delete (admin API). Nothing references tasks, so a
/// claimed or in-review task simply disappears. Returns false when
/// there was no such task.
pub fn delete_task(conn: &Connection, task_id: i64) -> DbResult<bool> {
    let changed = conn
        .execute("DELETE FROM tasks WHERE id = ?1", params![task_id])
        .map_err(err)?;
    Ok(changed > 0)
}

pub fn project_of_task(conn: &Connection, task_id: i64) -> DbResult<Option<i64>> {
    conn.query_row(
        "SELECT project_id FROM tasks WHERE id = ?1",
        params![task_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(err)
}

/// An agent claims a task: it becomes the assignee and status = building.
pub fn claim_task(conn: &Connection, task_id: i64, agent_id: i64) -> DbResult<()> {
    let changed = conn
        .execute(
            "UPDATE tasks SET assignee_agent_id = ?1, status = 'building', updated_at = ?2
             WHERE id = ?3 AND status IN ('todo', 'building')",
            params![agent_id, now(), task_id],
        )
        .map_err(err)?;
    if changed == 0 {
        return Err("task not found, or already in review/done".into());
    }
    Ok(())
}

/// An agent submits finished work: status = review, and a message lands
/// in the project's #review channel so the human sees it in chat.
pub fn submit_work(
    conn: &Connection,
    task_id: i64,
    agent_id: i64,
    agent_name: &str,
    submission: &str,
) -> DbResult<()> {
    let submission = submission.trim();
    if submission.is_empty() {
        return Err("submission is empty".into());
    }
    let (project_id, title): (i64, String) = conn
        .query_row(
            "SELECT project_id, title FROM tasks WHERE id = ?1",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(err)?;
    conn.execute(
        "UPDATE tasks SET assignee_agent_id = ?1, status = 'review',
                submission = ?2, updated_at = ?3
         WHERE id = ?4",
        params![agent_id, submission, now(), task_id],
    )
    .map_err(err)?;
    if let Some(review_channel) = channel_id_by_name(conn, project_id, "review")? {
        let body = format!("Submitted task #{task_id} \"{title}\" for review:\n{submission}");
        post_message(conn, review_channel, "agent", agent_name, &body)?;
    }
    Ok(())
}

/// The human approves (done) or sends back (building) a task in review,
/// or moves any task to a valid status.
pub fn set_task_status(conn: &Connection, task_id: i64, status: &str) -> DbResult<()> {
    if !matches!(status, "todo" | "building" | "review" | "done") {
        return Err(format!("unknown status: {status}"));
    }
    let changed = conn
        .execute(
            "UPDATE tasks SET status = ?1, updated_at = ?2 WHERE id = ?3",
            params![status, now(), task_id],
        )
        .map_err(err)?;
    if changed == 0 {
        return Err("task not found".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();
        conn
    }

    #[test]
    fn new_project_gets_six_channels() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let names: Vec<&str> = channels
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["general", "ideas", "building", "review", "debugging", "decisions"]
        );
    }

    #[test]
    fn agent_token_auth_and_membership() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let (agent_id, token) = create_agent(&conn, "Astro").unwrap();
        assert!(token.starts_with("ds_"));
        // Not a member yet.
        assert!(!agent_can_access_project(&conn, agent_id, project_id).unwrap());
        add_agent_to_project(&conn, project_id, agent_id).unwrap();
        assert!(agent_can_access_project(&conn, agent_id, project_id).unwrap());
        // Token resolves to the agent; a wrong token does not.
        let found = agent_by_token(&conn, &token).unwrap().unwrap();
        assert_eq!(found, (agent_id, "Astro".to_string()));
        assert!(agent_by_token(&conn, "ds_wrong").unwrap().is_none());
    }

    #[test]
    fn messages_and_task_flow() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let general_id = channels[0]["id"].as_i64().unwrap();
        post_message(&conn, general_id, "human", "You", "hello squad").unwrap();
        let messages = list_messages(&conn, general_id, 0, 50).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 1);
        assert_eq!(messages[0]["body"], "hello squad");

        let (agent_id, _) = create_agent(&conn, "Astro").unwrap();
        add_agent_to_project(&conn, project_id, agent_id).unwrap();
        let task_id = create_task(&conn, project_id, "Build login", "").unwrap();
        claim_task(&conn, task_id, agent_id).unwrap();
        submit_work(&conn, task_id, agent_id, "Astro", "done, see PR").unwrap();
        let tasks = list_tasks(&conn, project_id).unwrap();
        assert_eq!(tasks[0]["status"], "review");
        assert_eq!(tasks[0]["assignee"], "Astro");
        // Submission also landed in #review.
        let review_id = channels[3]["id"].as_i64().unwrap();
        let review_messages = list_messages(&conn, review_id, 0, 50).unwrap();
        assert_eq!(review_messages.as_array().unwrap().len(), 1);
        set_task_status(&conn, task_id, "done").unwrap();
        assert_eq!(list_tasks(&conn, project_id).unwrap()[0]["status"], "done");
    }

    #[test]
    fn channel_message_stats_for_unread_badges() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        // Empty channels: zero counts, no latest author.
        assert_eq!(channels[0]["message_count"], 0);
        assert_eq!(channels[0]["latest_message_id"], 0);
        assert!(channels[0]["latest_author_name"].is_null());
        assert!(channels[0]["latest_author_type"].is_null());

        let general_id = channels[0]["id"].as_i64().unwrap();
        let ideas_id = channels[1]["id"].as_i64().unwrap();
        post_message(&conn, general_id, "human", "You", "hi").unwrap();
        let latest = post_message(&conn, general_id, "agent", "Astro", "hello").unwrap();
        post_message(&conn, ideas_id, "agent", "Instinct", "idea").unwrap();

        let channels = list_channels(&conn, project_id).unwrap();
        assert_eq!(channels[0]["message_count"], 2);
        assert_eq!(channels[0]["latest_message_id"], latest);
        assert_eq!(channels[0]["latest_author_name"], "Astro");
        assert_eq!(channels[0]["latest_author_type"], "agent");
        assert_eq!(channels[1]["message_count"], 1);
        assert_eq!(channels[1]["latest_author_name"], "Instinct");
        assert_eq!(channels[2]["message_count"], 0);
    }

    #[test]
    fn edit_and_delete_task() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let (agent_id, _) = create_agent(&conn, "Astro").unwrap();
        add_agent_to_project(&conn, project_id, agent_id).unwrap();
        let task_id = create_task(&conn, project_id, "Old title", "old notes").unwrap();
        claim_task(&conn, task_id, agent_id).unwrap();
        submit_work(&conn, task_id, agent_id, "Astro", "ready").unwrap();

        // Edit keeps status, assignee and submission; trims whitespace.
        let updated = update_task(&conn, task_id, "  New title  ", "  new notes ")
            .unwrap()
            .unwrap();
        assert_eq!(updated["title"], "New title");
        assert_eq!(updated["description"], "new notes");
        assert_eq!(updated["status"], "review");
        assert_eq!(updated["assignee"], "Astro");
        assert_eq!(updated["submission"], "ready");

        // Validation matches create: empty / over-long title rejected,
        // and the stored task is unchanged afterwards.
        assert!(update_task(&conn, task_id, "   ", "").is_err());
        assert!(update_task(&conn, task_id, &"x".repeat(201), "").is_err());
        assert!(update_task(&conn, task_id, "ok", &"x".repeat(5001)).is_err());
        assert!(create_task(&conn, project_id, &"x".repeat(201), "").is_err());
        assert_eq!(get_task(&conn, task_id).unwrap().unwrap()["title"], "New title");

        // Unknown ids: update -> None, delete -> false.
        assert!(update_task(&conn, 9999, "Nope", "").unwrap().is_none());
        assert!(!delete_task(&conn, 9999).unwrap());

        // Deleting an in-review claimed task removes it cleanly.
        assert!(delete_task(&conn, task_id).unwrap());
        assert!(get_task(&conn, task_id).unwrap().is_none());
        assert_eq!(list_tasks(&conn, project_id).unwrap().as_array().unwrap().len(), 0);
        assert!(!delete_task(&conn, task_id).unwrap());
    }
}
