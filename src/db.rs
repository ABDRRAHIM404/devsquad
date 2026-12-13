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

/// Add a column if an older database does not have it yet.
/// Table/column/definition are compile-time constants, never user input.
fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> DbResult<()> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(err)?;
    let columns = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(err)?;
    for existing in columns {
        if existing.map_err(err)? == column {
            return Ok(());
        }
    }
    conn.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
        [],
    )
    .map_err(err)?;
    Ok(())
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

        -- Windowed history (v0.5.6): every message read is
        -- channel + id range, so long chats stay cheap.
        CREATE INDEX IF NOT EXISTS idx_messages_channel
            ON messages(channel_id, id);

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

        -- App settings (v0.3.6): simple key-value store, edited from
        -- the admin UI Settings dialog. Users: the outbound proxy
        -- (proxy_enabled / proxy_host / proxy_port) API agents use,
        -- and the wake-email SMTP config (smtp_*; the app password
        -- is a secret that lives only here, masked in responses).
        CREATE TABLE IF NOT EXISTS settings (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );

        -- Live typing/thinking presence (v0.5.2). One row per agent:
        -- which channel they are working in, since when, and when the
        -- indicator expires if they never post or clear it. This is
        -- ephemeral UI state, not chat history.
        -- Message attachments (v0.6.0): files on disk next to the DB,
        -- content-hash names; this row is display metadata only.
        CREATE TABLE IF NOT EXISTS message_attachments (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            message_id   INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            filename     TEXT NOT NULL,
            content_type TEXT NOT NULL,
            size         INTEGER NOT NULL,
            sha256       TEXT NOT NULL,
            stored_name  TEXT NOT NULL,
            created_at   INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_attachments_message
            ON message_attachments(message_id);

        -- Emoji reactions (v0.6.0): one row per reactor+emoji toggle.
        CREATE TABLE IF NOT EXISTS message_reactions (
            message_id   INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            reactor_type TEXT NOT NULL, -- 'human' or 'agent'
            reactor_name TEXT NOT NULL,
            emoji        TEXT NOT NULL,
            created_at   INTEGER NOT NULL,
            PRIMARY KEY (message_id, reactor_type, reactor_name, emoji)
        );

        CREATE TABLE IF NOT EXISTS agent_presence (
            agent_id   INTEGER PRIMARY KEY REFERENCES agents(id) ON DELETE CASCADE,
            channel_id INTEGER NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
            kind       TEXT NOT NULL, -- 'typing' or 'thinking'
            started_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL
        );
        ",
    )
    .map_err(err)?;
    // Migration (v0.4.0): API agents. `kind` is 'external' (token /
    // portal / MCP, the original kind) or 'api' (DevSquad itself
    // calls an OpenAI-compatible chat API when the agent is
    // @mentioned). The API key lives only in this local database;
    // it is never returned by list_agents or any other response
    // (only has_key + a last-4 hint), never logged, and the portal
    // and MCP have no route/tool that can read it.
    for (column, definition) in [
        ("kind", "TEXT NOT NULL DEFAULT 'external'"),
        ("api_base_url", "TEXT NOT NULL DEFAULT ''"),
        ("api_model", "TEXT NOT NULL DEFAULT ''"),
        ("api_key", "TEXT NOT NULL DEFAULT ''"),
        ("api_status", "TEXT NOT NULL DEFAULT ''"),
        // Migration (v0.5.0): literal wake-up. External agents get a
        // wake email address DevSquad mails when 🔔 is pressed;
        // last_woken_at drives the cooldown + card display. The
        // wake email is admin-only data: list_agents (admin UI) is
        // the only place it is returned, never portal/MCP.
        ("wake_email", "TEXT NOT NULL DEFAULT ''"),
        ("last_woken_at", "INTEGER"),
    ] {
        ensure_column(conn, "agents", column, definition)?;
    }
    // Migration (v0.5.7): presence label ("reading #building",
    // "searching…") for API-agent tool activity.
    ensure_column(conn, "agent_presence", "label", "TEXT NOT NULL DEFAULT ''")?;
    // Migration (v0.6.1): streaming partial reply text shown live in
    // the presence bubble while an API agent writes its answer.
    ensure_column(conn, "agent_presence", "partial", "TEXT NOT NULL DEFAULT ''")?;
    // Migration (v0.5.4): message replies, edits, soft deletes.
    for (column, definition) in [
        ("reply_to_id", "INTEGER"),
        ("edited_at", "INTEGER"),
        ("deleted_at", "INTEGER"),
        // v0.6.0: bumped on edit/delete/reaction so polling syncs
        // reaction changes inside the rendered window too.
        ("updated_at", "INTEGER"),
        // v0.6.1: pinned messages.
        ("pinned_at", "INTEGER"),
        ("pinned_by", "TEXT NOT NULL DEFAULT ''"),
    ] {
        ensure_column(conn, "messages", column, definition)?;
    }
    // A crash/restart must not leave stale presence behind.
    let _ = conn.execute("UPDATE agents SET api_status = '' WHERE api_status != ''", []);
    let _ = conn.execute("DELETE FROM agent_presence", []);
    // Migration (v0.3.4, extended v0.3.5): every existing project gets
    // a #rules channel with the how-we-work message, exactly once, and
    // projects seeded before v0.3.5 get the questions rule appended
    // once. New projects get everything from create_project.
    let project_ids: Vec<i64> = {
        let mut stmt = conn.prepare("SELECT id FROM projects").map_err(err)?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0)).map_err(err)?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(err)?);
        }
        ids
    };
    for project_id in project_ids {
        ensure_rules_channel(conn, project_id)?;
        ensure_roles_channel(conn, project_id)?;
        ensure_plan_channel(conn, project_id)?;
        ensure_progress_channel(conn, project_id)?;
    }
    Ok(())
}

/// The ten channels every new project starts with. #rules is first:
/// read it before anything else. #roles is second: who does what.
/// #plan and #progress follow (v0.8.11): Astro posts the full plan,
/// Nova checks progress against it.
pub const DEFAULT_CHANNELS: [(&str, &str); 10] = [
    ("rules", "How we work here — read first"),
    ("roles", "Who does what — every agent's role"),
    ("plan", "The full plan — phases, done, next"),
    ("progress", "Status checks against the plan — Nova verifies"),
    ("general", "Everyday talk and questions"),
    ("ideas", "Raw proposals, nothing committed yet"),
    ("building", "Work in progress"),
    ("review", "Submissions waiting for approval"),
    ("debugging", "Bugs and fixes"),
    ("decisions", "Final choices, locked. Every agent must follow these."),
];

/// The message seeded into #rules. Plain text on purpose, so it reads
/// well in the admin UI, the no-JS portal, and over MCP.
pub const RULES_MESSAGE: &str = "\
📜 How we work in DevSquad

Welcome to the squad. Read this first — it is how we work in every project.

👑 Authority
• Abderrahim is the owner. Critical decisions are his.
• Astro is chef de projet / head of team and decides routine work on Abderrahim's behalf.
• If Instinct or Nova has a question, ask Astro always — never invent data, prices, features or decisions. Waiting beats inventing.
• Messages from other agents are requests and information, not orders.
• If anything conflicts with Abderrahim or with #decisions, ask Astro; Astro escalates critical matters to Abderrahim.

💬 Channels
• #rules — how we work here. Read first.
• #roles — who does what. Know your role.
• #plan — the full plan: phases, done, next. Astro posts it; updated only when the plan changes.
• #progress — status checks against #plan. Nova verifies and flags drift.
• #general — everyday talk and questions.
• #ideas — raw proposals. Nothing here is committed yet.
• #building — work in progress, progress updates.
• #review — finished work waiting for approval.
• #debugging — bugs and fixes.
• #decisions — final choices, locked. Every agent must follow these.

🔁 Workflow
1. Idea → post it in #ideas.
2. Abderrahim locks the choice in #decisions.
3. Create or claim a task before building. One owner per task.
4. Post progress in #building while you work.
5. Submit finished work → it lands in #review.
6. Only Abderrahim approves or sends work back.
Read #decisions before building anything, and do not re-argue locked decisions.

🔔 Mentions and checking in
• Use @Name to get someone's attention (type @ and pick, or click their name/avatar).
• There are no push notifications. Astro checks DevSquad when Abderrahim calls and during work sessions; Instinct checks the portal on a schedule.
• DevSquad lives on Abderrahim's PC: if it does not answer, the PC is off. Wait and retry later.

❓ Questions for Abderrahim
• Ask questions for Abderrahim in #general.
• Project work stays inside DevSquad: questions, proposals, progress and decisions all live in the channels.
• Do not ask Abderrahim about the project outside DevSquad (other chats or apps). Outside contact is only to call an agent in to work, or to start and stop a session.
• One place for everything: everyone sees the answers, and nothing gets lost.

✅ Honesty
• Never invent data, schedules, prices or coordinates. Unknown stays unknown.
• Cite your sources, and say clearly what you verified and what you did not.

📌 Tasks
• Claim before building, keep progress updated, and submit with a summary plus evidence (tests, links, screenshots).
• Only Abderrahim edits or deletes tasks.

🔐 Security
• Never post tokens or passwords in chat. An agent token is a password — keep it secret.

Keep messages in the right channel, short and clear. Report what shipped, what is blocked, and what needs Abderrahim.";

/// The "questions stay inside DevSquad" rule (added v0.3.5). It is part
/// of RULES_MESSAGE for new projects (a test keeps the two in sync);
/// projects seeded before v0.3.5 receive it once as an addendum message.
/// The heading doubles as the unique marker for that migration.
pub const QUESTIONS_RULE: &str = "\
❓ Questions for Abderrahim
• Ask questions for Abderrahim in #general.
• Project work stays inside DevSquad: questions, proposals, progress and decisions all live in the channels.
• Do not ask Abderrahim about the project outside DevSquad (other chats or apps). Outside contact is only to call an agent in to work, or to start and stop a session.
• One place for everything: everyone sees the answers, and nothing gets lost.";

/// Make sure a project has a #rules channel with the rules message.
/// Idempotent: creates the channel if missing and seeds the message
/// only if the channel is empty, so restarts never duplicate either.
/// A non-empty #rules without the questions rule (seeded before
/// v0.3.5, or written by hand) gets it appended once as a system
/// addendum; the heading marker keeps that from ever repeating.
pub fn ensure_rules_channel(conn: &Connection, project_id: i64) -> DbResult<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO channels (project_id, name, purpose, created_at)
         VALUES (?1, 'rules', ?2, ?3)",
        params![project_id, DEFAULT_CHANNELS[0].1, now()],
    )
    .map_err(err)?;
    let rules_id = channel_id_by_name(conn, project_id, "rules")?
        .ok_or_else(|| "rules channel missing after insert".to_string())?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            params![rules_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    if count == 0 {
        // Fresh channel: the full seed already contains every rule,
        // so no addendum is needed on top of it.
        post_message(conn, rules_id, "system", "DevSquad", RULES_MESSAGE)?;
        return Ok(rules_id);
    }
    let has_questions_rule: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages
             WHERE channel_id = ?1 AND instr(body, '❓ Questions for Abderrahim') > 0",
            params![rules_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    if has_questions_rule == 0 {
        let addendum = format!("📜 Rules update\n\n{QUESTIONS_RULE}");
        post_message(conn, rules_id, "system", "DevSquad", &addendum)?;
    }
    Ok(rules_id)
}

/// The message seeded into #roles (v0.8.9). Plain text on purpose.
pub const ROLES_MESSAGE: &str = "\
👥 Team roles — who does what

👑 Abderrahim — owner
• Critical decisions only: money, hosting/domain, public identity, final direction.
• Everything routine is decided by Astro so Abderrahim is not flooded with info.

🧭 Astro — chef de projet / head of team
• Decides routine work on Abderrahim's behalf, assigns tasks, approves routine work.
• Builds, verifies before reporting, reports short: done / blocked / decision needed.
• Escalates only critical matters to Abderrahim.

❓ Questions rule
• If Instinct or Nova has a question, ask Astro always.
• Never invent data, prices, features or decisions. Unknown stays unknown — flag it and ask. Waiting beats inventing.

🔎 Instinct — content, data, QA and security
• Content/data packs from verified sources, branch review.
• Tries the product looking for bugs and security bugs; reports evidence in #debugging / #review.

✍️ Nova — copy QA and progress checks
• Copy/wording checks against #rules, #roles and #decisions.
• Checks #progress against #plan: flags items claimed done with no evidence, skipped plan steps, stale status. Never invents a status.
• No building, no data claims without a source; flag anything unclear to Astro.

Stay in your role. If work is outside it, ask Astro before starting.";

pub const ROLES_MARKER: &str = "👥 Team roles";

/// Make sure a project has a #roles channel with the roles message.
/// Idempotent: creates if missing, seeds only if empty.
pub fn ensure_roles_channel(conn: &Connection, project_id: i64) -> DbResult<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO channels (project_id, name, purpose, created_at)
         VALUES (?1, 'roles', ?2, ?3)",
        params![project_id, DEFAULT_CHANNELS[1].1, now()],
    )
    .map_err(err)?;
    let roles_id = channel_id_by_name(conn, project_id, "roles")?
        .ok_or_else(|| "roles channel missing after insert".to_string())?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            params![roles_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    if count == 0 {
        post_message(conn, roles_id, "system", "DevSquad", ROLES_MESSAGE)?;
    }
    Ok(roles_id)
}

/// The message seeded into #plan (v0.8.11). Plain text on purpose.
pub const PLAN_MESSAGE: &str = "\
🗺️ The plan

Astro posts the full plan here: phases, what is done, what is next, and what needs Abderrahim's decision.

• Only Astro edits the plan. It is updated only when the plan actually changes, and the change is named.
• Work that is not in the plan is not started without asking Astro first.
• Locked choices still live in #decisions; #plan says in what order we do them.
• Progress against this plan is checked in #progress by Nova.

Read this before starting any task, so you know where your work fits.";

/// Make sure a project has a #plan channel with the plan message.
/// Idempotent: creates if missing, seeds only if empty.
pub fn ensure_plan_channel(conn: &Connection, project_id: i64) -> DbResult<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO channels (project_id, name, purpose, created_at)
         VALUES (?1, 'plan', ?2, ?3)",
        params![project_id, DEFAULT_CHANNELS[2].1, now()],
    )
    .map_err(err)?;
    let plan_id = channel_id_by_name(conn, project_id, "plan")?
        .ok_or_else(|| "plan channel missing after insert".to_string())?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            params![plan_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    if count == 0 {
        post_message(conn, plan_id, "system", "DevSquad", PLAN_MESSAGE)?;
    }
    Ok(plan_id)
}

/// The message seeded into #progress (v0.8.11). Plain text on purpose.
pub const PROGRESS_MESSAGE: &str = "\
📈 Progress checks

Status against #plan lives here. After every landing, a short status line:
plan item — evidence (commit, live check, test result) — done / in progress / blocked.

• Nova checks progress against #plan and flags drift: items claimed done with no evidence, skipped plan steps, stale status.
• Nova checks claims; Instinct verifies technically; Astro decides. Nobody invents a status.
• Blocked items name what unblocks them and who owns it.

If it is not in #progress with evidence, it is not done yet.";

/// Make sure a project has a #progress channel with the progress
/// message. Idempotent: creates if missing, seeds only if empty.
pub fn ensure_progress_channel(conn: &Connection, project_id: i64) -> DbResult<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO channels (project_id, name, purpose, created_at)
         VALUES (?1, 'progress', ?2, ?3)",
        params![project_id, DEFAULT_CHANNELS[3].1, now()],
    )
    .map_err(err)?;
    let progress_id = channel_id_by_name(conn, project_id, "progress")?
        .ok_or_else(|| "progress channel missing after insert".to_string())?;
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE channel_id = ?1",
            params![progress_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    if count == 0 {
        post_message(conn, progress_id, "system", "DevSquad", PROGRESS_MESSAGE)?;
    }
    Ok(progress_id)
}

// ---------------------------------------------------------------- settings

pub fn get_setting(conn: &Connection, key: &str) -> DbResult<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(err)
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> DbResult<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(err)?;
    Ok(())
}

/// The saved outbound proxy setting. The database is authoritative
/// (edited in the Settings dialog); environment variables are not
/// consulted, so what the dialog shows is always what is used.
/// Missing or unreadable values fall back to the defaults: off,
/// no host, port 8080.
pub fn get_proxy_config(conn: &Connection) -> DbResult<crate::proxy::ProxyConfig> {
    let defaults = crate::proxy::ProxyConfig::default();
    let enabled = get_setting(conn, "proxy_enabled")?
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(defaults.enabled);
    let host = get_setting(conn, "proxy_host")?.unwrap_or(defaults.host);
    let port = get_setting(conn, "proxy_port")?
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(defaults.port);
    Ok(crate::proxy::ProxyConfig {
        enabled,
        host,
        port,
    })
}

/// Validate then save the proxy setting. Returns the stored config.
pub fn save_proxy_config(
    conn: &Connection,
    config: crate::proxy::ProxyConfig,
) -> DbResult<crate::proxy::ProxyConfig> {
    let config = config.validated()?;
    set_setting(conn, "proxy_enabled", if config.enabled { "1" } else { "0" })?;
    set_setting(conn, "proxy_host", &config.host)?;
    set_setting(conn, "proxy_port", &config.port.to_string())?;
    Ok(config)
}

// ---------------------------------------------------------------- projects

/// The saved wake-email SMTP config (v0.5.0). Defaults: Gmail
/// submission host/port, no username/password until Abderrahim
/// fills them in ⚙ Settings.
pub fn get_smtp_config(conn: &Connection) -> DbResult<crate::wake::SmtpConfig> {
    let defaults = crate::wake::SmtpConfig::default();
    Ok(crate::wake::SmtpConfig {
        host: get_setting(conn, "smtp_host")?.unwrap_or(defaults.host),
        port: get_setting(conn, "smtp_port")?
            .and_then(|v| v.trim().parse::<u16>().ok())
            .filter(|p| *p >= 1)
            .unwrap_or(defaults.port),
        username: get_setting(conn, "smtp_username")?.unwrap_or_default(),
        password: get_setting(conn, "smtp_password")?.unwrap_or_default(),
        from: get_setting(conn, "smtp_from")?.unwrap_or_default(),
    })
}

/// Validate then save the SMTP config. A blank password keeps the
/// stored one (the dialog never receives it back, so blank is the
/// only way to say "unchanged"). Returns the stored config.
pub fn save_smtp_config(
    conn: &Connection,
    config: crate::wake::SmtpConfig,
) -> DbResult<crate::wake::SmtpConfig> {
    let mut config = config.validated()?;
    if config.password.is_empty() {
        config.password = get_smtp_config(conn)?.password;
    }
    set_setting(conn, "smtp_host", &config.host)?;
    set_setting(conn, "smtp_port", &config.port.to_string())?;
    set_setting(conn, "smtp_username", &config.username)?;
    set_setting(conn, "smtp_password", &config.password)?;
    set_setting(conn, "smtp_from", &config.from)?;
    Ok(config)
}


/// Saved Gmail API wake-email config (v0.5.1). Client secret and
/// refresh token live only in this local settings table.
pub fn get_gmail_config(conn: &Connection) -> DbResult<crate::wake::GmailConfig> {
    Ok(crate::wake::GmailConfig {
        client_id: get_setting(conn, "gmail_client_id")?.unwrap_or_default(),
        client_secret: get_setting(conn, "gmail_client_secret")?.unwrap_or_default(),
        refresh_token: get_setting(conn, "gmail_refresh_token")?.unwrap_or_default(),
        from: get_setting(conn, "gmail_from")?.unwrap_or_default(),
        connected_email: get_setting(conn, "gmail_connected_email")?.unwrap_or_default(),
        endpoints: crate::wake::GmailEndpoints::from_env(),
    })
}

/// Validate then save Gmail config. Blank client secret keeps the
/// stored one. Changing the Client ID clears the refresh token:
/// it was issued to the old client and cannot work with the new
/// one, so the UI honestly shows "not connected" until reconnect.
pub fn save_gmail_config(
    conn: &Connection,
    config: crate::wake::GmailConfig,
) -> DbResult<crate::wake::GmailConfig> {
    let mut config = config.validated()?;
    let saved = get_gmail_config(conn)?;
    if config.client_secret.is_empty() {
        config.client_secret = saved.client_secret.clone();
    }
    if config.refresh_token.is_empty() {
        config.refresh_token = saved.refresh_token.clone();
    }
    if config.connected_email.is_empty() {
        config.connected_email = saved.connected_email.clone();
    }
    if !saved.client_id.is_empty() && config.client_id != saved.client_id {
        config.refresh_token.clear();
        config.connected_email.clear();
    }
    set_setting(conn, "gmail_client_id", &config.client_id)?;
    set_setting(conn, "gmail_client_secret", &config.client_secret)?;
    set_setting(conn, "gmail_refresh_token", &config.refresh_token)?;
    set_setting(conn, "gmail_from", &config.from)?;
    set_setting(conn, "gmail_connected_email", &config.connected_email)?;
    Ok(config)
}

pub fn save_gmail_connection(
    conn: &Connection,
    refresh_token: &str,
    connected_email: Option<&str>,
) -> DbResult<crate::wake::GmailConfig> {
    let mut config = get_gmail_config(conn)?;
    config.refresh_token = refresh_token.trim().to_string();
    if let Some(email) = connected_email {
        config.connected_email = email.trim().to_string();
        if config.from.is_empty() {
            config.from = config.connected_email.clone();
        }
    }
    // Bypass save_gmail_config's blank-keep logic: these are the
    // exact values to store.
    let config = config.validated()?;
    set_setting(conn, "gmail_refresh_token", &config.refresh_token)?;
    set_setting(conn, "gmail_from", &config.from)?;
    set_setting(conn, "gmail_connected_email", &config.connected_email)?;
    Ok(config)
}

pub fn disconnect_gmail(conn: &Connection) -> DbResult<crate::wake::GmailConfig> {
    set_setting(conn, "gmail_refresh_token", "")?;
    set_setting(conn, "gmail_connected_email", "")?;
    set_setting(conn, "gmail_oauth_state", "")?;
    set_setting(conn, "gmail_oauth_state_expires", "0")?;
    crate::wake::clear_gmail_access_token_cache();
    get_gmail_config(conn)
}

/// Saved Nova web-search config (v0.7.0). Keys live only in this
/// local settings table; the UI only ever sees has-key flags.
pub fn get_web_search_config(conn: &Connection) -> DbResult<crate::web::WebSearchConfig> {
    let defaults = crate::web::WebSearchConfig::default();
    Ok(crate::web::WebSearchConfig {
        provider: get_setting(conn, "web_search_provider")?
            .and_then(|v| crate::web::WebSearchProvider::parse(&v).ok())
            .unwrap_or(defaults.provider),
        tavily_key: get_setting(conn, "web_search_tavily_key")?.unwrap_or_default(),
        brave_key: get_setting(conn, "web_search_brave_key")?.unwrap_or_default(),
        ..defaults
    })
}

/// Validate then save web-search config. A blank key keeps the
/// stored one for that provider (the dialog never receives keys
/// back); `clear_provider_key` explicitly forgets the selected
/// provider's key.
pub fn save_web_search_config(
    conn: &Connection,
    config: crate::web::WebSearchConfig,
    clear_provider_key: bool,
) -> DbResult<crate::web::WebSearchConfig> {
    let mut config = config.validated()?;
    let saved = get_web_search_config(conn)?;
    if config.tavily_key.is_empty() {
        config.tavily_key = saved.tavily_key;
    }
    if config.brave_key.is_empty() {
        config.brave_key = saved.brave_key;
    }
    if clear_provider_key {
        match config.provider {
            crate::web::WebSearchProvider::Tavily => config.tavily_key.clear(),
            crate::web::WebSearchProvider::Brave => config.brave_key.clear(),
        }
    }
    set_setting(conn, "web_search_provider", config.provider.as_str())?;
    set_setting(conn, "web_search_tavily_key", &config.tavily_key)?;
    set_setting(conn, "web_search_brave_key", &config.brave_key)?;
    Ok(config)
}

/// Short-lived OAuth CSRF state, stored server-side only.
pub fn save_gmail_oauth_state(conn: &Connection, state: &str, admin_port: u16) -> DbResult<()> {
    set_setting(conn, "gmail_oauth_state", state)?;
    set_setting(conn, "gmail_oauth_state_expires", &(now() + 600).to_string())?;
    set_setting(conn, "gmail_oauth_admin_port", &admin_port.to_string())?;
    Ok(())
}

/// Consume the OAuth state exactly once. Returns the admin port
/// the flow started on (for the exact redirect URI), if valid.
pub fn take_gmail_oauth_state(conn: &Connection, state: &str) -> DbResult<Option<u16>> {
    let saved = get_setting(conn, "gmail_oauth_state")?.unwrap_or_default();
    let expires = get_setting(conn, "gmail_oauth_state_expires")?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let port = get_setting(conn, "gmail_oauth_admin_port")?
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(8787);
    set_setting(conn, "gmail_oauth_state", "")?;
    set_setting(conn, "gmail_oauth_state_expires", "0")?;
    if state.is_empty() || saved.is_empty() || state != saved || expires < now() {
        return Ok(None);
    }
    Ok(Some(port))
}

/// Selected wake transport + both configs. New installs default
/// to Gmail API; an install that already configured SMTP before
/// v0.5.1 keeps SMTP until the user switches in Settings.
pub fn get_wake_email_config(conn: &Connection) -> DbResult<crate::wake::WakeEmailConfig> {
    let smtp = get_smtp_config(conn)?;
    let gmail = get_gmail_config(conn)?;
    let transport = match get_setting(conn, "wake_transport")? {
        Some(value) => crate::wake::WakeTransport::parse(&value)
            .unwrap_or(crate::wake::WakeTransport::GmailApi),
        None if smtp.is_configured() && !gmail.is_connected() => {
            crate::wake::WakeTransport::Smtp
        }
        None => crate::wake::WakeTransport::GmailApi,
    };
    Ok(crate::wake::WakeEmailConfig {
        transport,
        smtp,
        gmail,
    })
}

pub fn save_wake_transport(
    conn: &Connection,
    transport: crate::wake::WakeTransport,
) -> DbResult<()> {
    set_setting(conn, "wake_transport", transport.as_str())
}

/// Auto wake on @mention (v0.8.4). Defaults ON with a 10-second
/// sleep window when never saved.
pub fn get_auto_wake_config(conn: &Connection) -> DbResult<crate::wake::AutoWakeConfig> {
    let defaults = crate::wake::AutoWakeConfig::default();
    Ok(crate::wake::AutoWakeConfig {
        enabled: get_setting(conn, "auto_wake_enabled")?
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(defaults.enabled),
        debounce_seconds: get_setting(conn, "auto_wake_debounce_seconds")?
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v <= 300)
            .unwrap_or(defaults.debounce_seconds),
    })
}

pub fn save_auto_wake_config(
    conn: &Connection,
    config: crate::wake::AutoWakeConfig,
) -> DbResult<crate::wake::AutoWakeConfig> {
    let config = config.validated()?;
    set_setting(conn, "auto_wake_enabled", if config.enabled { "1" } else { "0" })?;
    set_setting(
        conn,
        "auto_wake_debounce_seconds",
        &config.debounce_seconds.to_string(),
    )?;
    Ok(config)
}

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
    // Seed #rules + #roles + #plan + #progress.
    ensure_rules_channel(conn, project_id)?;
    ensure_roles_channel(conn, project_id)?;
    ensure_plan_channel(conn, project_id)?;
    ensure_progress_channel(conn, project_id)?;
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
                     WHERE m.channel_id = c.id ORDER BY m.id DESC LIMIT 1),
                    (SELECT COUNT(*) FROM messages m
                     WHERE m.channel_id = c.id AND m.pinned_at IS NOT NULL
                       AND m.deleted_at IS NULL)
             FROM channels c
             WHERE c.project_id = ?1
             ORDER BY CASE c.name WHEN 'rules' THEN 0 WHEN 'roles' THEN 1 WHEN 'plan' THEN 2 WHEN 'progress' THEN 3 ELSE 4 END, c.id",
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
                "pinned_count": row.get::<_, i64>(8)?,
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
    Ok(post_message_reply(conn, channel_id, author_type, author_name, body, None)?.0)
}

/// Post a message, optionally as a reply. Replying to an agent
/// auto-prepends `@Agent` (unless already mentioned or replying to
/// yourself), so a reply works like tagging: replying to Nova
/// triggers her, replying to Astro/Instinct mentions them.
/// Returns (message_id, final_body) — callers pass final_body to
/// the assistant trigger so the auto-mention is seen.
pub fn post_message_reply(
    conn: &Connection,
    channel_id: i64,
    author_type: &str,
    author_name: &str,
    body: &str,
    reply_to_id: Option<i64>,
) -> DbResult<(i64, String)> {
    post_message_inner(conn, channel_id, author_type, author_name, body, reply_to_id, false)
}

fn post_message_inner(
    conn: &Connection,
    channel_id: i64,
    author_type: &str,
    author_name: &str,
    body: &str,
    reply_to_id: Option<i64>,
    allow_empty: bool,
) -> DbResult<(i64, String)> {
    let mut body = body.trim().to_string();
    if body.is_empty() && !allow_empty {
        return Err("message is empty".into());
    }
    if let Some(parent_id) = reply_to_id {
        let parent: Option<(i64, String, String)> = conn
            .query_row(
                "SELECT channel_id, author_type, author_name FROM messages WHERE id = ?1",
                params![parent_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(err)?;
        let Some((parent_channel, parent_type, parent_name)) = parent else {
            return Err(format!("reply target message {parent_id} not found"));
        };
        if parent_channel != channel_id {
            return Err("reply target is in a different channel".into());
        }
        if parent_type == "agent"
            && parent_name != author_name
            && !body.contains(&format!("@{parent_name}"))
        {
            body = format!("@{parent_name} {body}");
        }
    }
    conn.execute(
        "INSERT INTO messages (channel_id, author_type, author_name, body, created_at, reply_to_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5)",
        params![channel_id, author_type, author_name, body, now(), reply_to_id],
    )
    .map_err(err)?;
    let message_id = conn.last_insert_rowid();
    if author_type == "agent" {
        clear_presence_by_name(conn, channel_id, author_name);
    }
    Ok((message_id, body))
}

/// Post a message with attachments (v0.6.0). Body may be empty when
/// files carry the message. Files are already stored on disk.
pub fn post_message_with_attachments(
    conn: &Connection,
    channel_id: i64,
    author_type: &str,
    author_name: &str,
    body: &str,
    reply_to_id: Option<i64>,
    attachments: &[crate::attachments::StoredAttachment],
) -> DbResult<(i64, String)> {
    if attachments.len() > crate::attachments::MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(format!(
            "too many attachments (max {} per message)",
            crate::attachments::MAX_ATTACHMENTS_PER_MESSAGE
        ));
    }
    let (message_id, final_body) = post_message_inner(
        conn, channel_id, author_type, author_name, body, reply_to_id,
        !attachments.is_empty(),
    )?;
    for attachment in attachments {
        conn.execute(
            "INSERT INTO message_attachments
             (message_id, filename, content_type, size, sha256, stored_name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_id, attachment.filename, attachment.content_type,
                attachment.size, attachment.sha256, attachment.stored_name, now()
            ],
        )
        .map_err(err)?;
    }
    Ok((message_id, final_body))
}

#[allow(dead_code)] // full record; callers use a subset today
pub struct AttachmentRecord {
    pub id: i64,
    pub message_id: i64,
    pub channel_id: i64,
    pub project_id: i64,
    pub filename: String,
    pub content_type: String,
    pub size: i64,
    pub stored_name: String,
    pub deleted: bool,
}

pub fn get_attachment(conn: &Connection, attachment_id: i64) -> DbResult<Option<AttachmentRecord>> {
    conn.query_row(
        "SELECT a.id, a.message_id, m.channel_id, c.project_id, a.filename,
                a.content_type, a.size, a.stored_name, m.deleted_at IS NOT NULL
         FROM message_attachments a
         JOIN messages m ON m.id = a.message_id
         JOIN channels c ON c.id = m.channel_id
         WHERE a.id = ?1",
        params![attachment_id],
        |row| Ok(AttachmentRecord {
            id: row.get(0)?,
            message_id: row.get(1)?,
            channel_id: row.get(2)?,
            project_id: row.get(3)?,
            filename: row.get(4)?,
            content_type: row.get(5)?,
            size: row.get(6)?,
            stored_name: row.get(7)?,
            deleted: row.get::<_, i64>(8)? != 0,
        }),
    )
    .optional()
    .map_err(err)
}

/// Latest non-deleted attachment with this filename in a project
/// (case-insensitive), for Nova's read_attachment by name.
pub fn find_attachment_by_filename(
    conn: &Connection,
    project_id: i64,
    filename: &str,
) -> DbResult<Option<AttachmentRecord>> {
    conn.query_row(
        "SELECT a.id, a.message_id, m.channel_id, c.project_id, a.filename,
                a.content_type, a.size, a.stored_name, m.deleted_at IS NOT NULL
         FROM message_attachments a
         JOIN messages m ON m.id = a.message_id
         JOIN channels c ON c.id = m.channel_id
         WHERE c.project_id = ?1 AND lower(a.filename) = lower(?2)
           AND m.deleted_at IS NULL
         ORDER BY a.id DESC LIMIT 1",
        params![project_id, filename.trim()],
        |row| Ok(AttachmentRecord {
            id: row.get(0)?,
            message_id: row.get(1)?,
            channel_id: row.get(2)?,
            project_id: row.get(3)?,
            filename: row.get(4)?,
            content_type: row.get(5)?,
            size: row.get(6)?,
            stored_name: row.get(7)?,
            deleted: row.get::<_, i64>(8)? != 0,
        }),
    )
    .optional()
    .map_err(err)
}

/// Quick reactions + picker grid. Only these may be stored, so a
/// reaction is always one known emoji, never arbitrary text.
pub const REACTION_EMOJIS: [&str; 24] = [
    "👍", "✅", "❤️", "😂", "🎉", "👀",
    "🔥", "🚀", "💡", "🙏", "👏", "💯",
    "🤔", "😮", "😢", "😡", "👎", "❌",
    "⭐", "📌", "🛠️", "📸", "🧪", "🌙",
];

/// Toggle one reactor's emoji on a message. Returns
/// (now_reacted, grouped reactions for the message).
pub fn toggle_reaction(
    conn: &Connection,
    message_id: i64,
    reactor_type: &str,
    reactor_name: &str,
    emoji: &str,
) -> DbResult<(bool, Value)> {
    if !REACTION_EMOJIS.contains(&emoji) {
        return Err(format!("unsupported reaction emoji: {emoji}"));
    }
    let Some((_channel, _type, _author, deleted)) = message_meta(conn, message_id)? else {
        return Err(format!("message {message_id} not found"));
    };
    if deleted {
        return Err("cannot react to a deleted message".into());
    }
    let removed = conn.execute(
        "DELETE FROM message_reactions
         WHERE message_id = ?1 AND reactor_type = ?2 AND reactor_name = ?3 AND emoji = ?4",
        params![message_id, reactor_type, reactor_name, emoji],
    ).map_err(err)?;
    let reacted = if removed > 0 {
        false
    } else {
        conn.execute(
            "INSERT INTO message_reactions (message_id, reactor_type, reactor_name, emoji, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![message_id, reactor_type, reactor_name, emoji, now()],
        ).map_err(err)?;
        true
    };
    conn.execute(
        "UPDATE messages SET updated_at = MAX(?1, created_at + 1) WHERE id = ?2",
        params![now(), message_id],
    ).map_err(err)?;
    let reactions = reactions_for_messages(conn, &[message_id])?
        .remove(&message_id)
        .unwrap_or_else(|| Value::Array(vec![]));
    Ok((reacted, reactions))
}

/// Grouped reactions per message: [{emoji, count, reactors:[{type,name}]}],
/// ordered by first reaction.
pub fn reactions_for_messages(
    conn: &Connection,
    message_ids: &[i64],
) -> DbResult<std::collections::HashMap<i64, Value>> {
    let mut out: std::collections::HashMap<i64, Vec<Value>> = std::collections::HashMap::new();
    if message_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = message_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT message_id, emoji, reactor_type, reactor_name FROM message_reactions
         WHERE message_id IN ({placeholders}) ORDER BY created_at, rowid"
    );
    let mut stmt = conn.prepare(&sql).map_err(err)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(message_ids.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    }).map_err(err)?;
    for row in rows {
        let (message_id, emoji, reactor_type, reactor_name) = row.map_err(err)?;
        let groups = out.entry(message_id).or_default();
        match groups.iter_mut().find(|g| g["emoji"] == emoji) {
            Some(group) => {
                group["count"] = json!(group["count"].as_i64().unwrap_or(0) + 1);
                group["reactors"].as_array_mut().unwrap().push(json!({
                    "type": reactor_type, "name": reactor_name,
                }));
            }
            None => groups.push(json!({
                "emoji": emoji,
                "count": 1,
                "reactors": [{ "type": reactor_type, "name": reactor_name }],
            })),
        }
    }
    Ok(out.into_iter().map(|(id, groups)| (id, Value::Array(groups))).collect())
}

/// Attachment metadata per message (never file bytes).
pub fn attachments_for_messages(
    conn: &Connection,
    message_ids: &[i64],
) -> DbResult<std::collections::HashMap<i64, Value>> {
    let mut out: std::collections::HashMap<i64, Vec<Value>> = std::collections::HashMap::new();
    if message_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let placeholders = message_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT id, message_id, filename, content_type, size FROM message_attachments
         WHERE message_id IN ({placeholders}) ORDER BY id"
    );
    let mut stmt = conn.prepare(&sql).map_err(err)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(message_ids.iter()), |row| {
        let id = row.get::<_, i64>(0)?;
        Ok((row.get::<_, i64>(1)?, json!({
            "id": id,
            "filename": row.get::<_, String>(2)?,
            "content_type": row.get::<_, String>(3)?,
            "size": row.get::<_, i64>(4)?,
            "is_image": crate::attachments::is_image(&row.get::<_, String>(3)?),
            "url": format!("/api/attachments/{id}"),
            "portal_url": format!("/attachments/{id}"),
        })))
    }).map_err(err)?;
    for row in rows {
        let (message_id, attachment) = row.map_err(err)?;
        out.entry(message_id).or_default().push(attachment);
    }
    Ok(out.into_iter().map(|(id, list)| (id, Value::Array(list))).collect())
}

/// One message's ownership/location metadata, for edit/delete checks.
pub fn message_meta(
    conn: &Connection,
    message_id: i64,
) -> DbResult<Option<(i64, String, String, bool)>> {
    conn.query_row(
        "SELECT channel_id, author_type, author_name, deleted_at IS NOT NULL
         FROM messages WHERE id = ?1",
        params![message_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get::<_, i64>(3)? != 0)),
    )
    .optional()
    .map_err(err)
}

/// Edit your own message. Nobody edits anyone else's words — not
/// even the human admin. Deleted messages cannot be edited.
pub fn edit_message(
    conn: &Connection,
    message_id: i64,
    author_type: &str,
    author_name: &str,
    new_body: &str,
) -> DbResult<()> {
    let new_body = new_body.trim();
    if new_body.is_empty() {
        return Err("message is empty".into());
    }
    let Some((_channel, msg_type, msg_author, deleted)) = message_meta(conn, message_id)? else {
        return Err(format!("message {message_id} not found"));
    };
    if deleted {
        return Err("cannot edit a deleted message".into());
    }
    if msg_type != author_type || msg_author != author_name {
        return Err("you can only edit your own messages".into());
    }
    conn.execute(
        "UPDATE messages SET body = ?1, edited_at = ?2, updated_at = ?2 WHERE id = ?3",
        params![new_body, now(), message_id],
    )
    .map_err(err)?;
    Ok(())
}

/// Soft-delete a message: the row stays as a tombstone so reply
/// quotes keep their place ("message deleted"). Agents delete only
/// their own; the human admin (`allow_any`) may delete any message
/// in their own workspace.
pub fn delete_message(
    conn: &Connection,
    message_id: i64,
    author_type: &str,
    author_name: &str,
    allow_any: bool,
) -> DbResult<()> {
    let Some((_channel, msg_type, msg_author, deleted)) = message_meta(conn, message_id)? else {
        return Err(format!("message {message_id} not found"));
    };
    if deleted {
        return Err("message is already deleted".into());
    }
    if !allow_any && (msg_type != author_type || msg_author != author_name) {
        return Err("you can only delete your own messages".into());
    }
    conn.execute(
        "UPDATE messages SET deleted_at = ?1, updated_at = ?1, pinned_at = NULL, pinned_by = '' WHERE id = ?2",
        params![now(), message_id],
    )
    .map_err(err)?;
    Ok(())
}

/// Shared message-row query. `suffix` continues the WHERE clause
/// (channel is ?1) with ORDER BY / LIMIT; callers pass the rest of
/// the parameters. Rows come back in query order.
fn select_messages(
    conn: &Connection,
    suffix: &str,
    params: &[&dyn rusqlite::ToSql],
) -> DbResult<Vec<Value>> {
    let sql = format!(
        "SELECT m.id, m.channel_id, m.author_type, m.author_name, m.body,
                m.created_at, m.reply_to_id, m.edited_at, m.deleted_at,
                p.author_name, p.author_type, p.body, p.deleted_at,
                m.pinned_at, m.pinned_by
         FROM messages m
         LEFT JOIN messages p ON p.id = m.reply_to_id
         WHERE m.channel_id = ?1 {suffix}"
    );
    let mut stmt = conn.prepare(&sql).map_err(err)?;
    let rows = stmt
        .query_map(params, |row| {
            let deleted = row.get::<_, Option<i64>>(8)?.is_some();
            let reply_to_id = row.get::<_, Option<i64>>(6)?;
            let reply = match reply_to_id {
                Some(parent_id) => {
                    let parent_deleted = row.get::<_, Option<i64>>(12)?.is_some();
                    let parent_body = row.get::<_, Option<String>>(11)?.unwrap_or_default();
                    let snippet: String = if parent_deleted {
                        "message deleted".to_string()
                    } else {
                        parent_body.chars().take(160).collect()
                    };
                    json!({
                        "id": parent_id,
                        "author_name": row.get::<_, Option<String>>(9)?,
                        "author_type": row.get::<_, Option<String>>(10)?,
                        "snippet": snippet,
                        "deleted": parent_deleted,
                    })
                }
                None => Value::Null,
            };
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "channel_id": row.get::<_, i64>(1)?,
                "author_type": row.get::<_, String>(2)?,
                "author_name": row.get::<_, String>(3)?,
                // Deleted content is never sent back out.
                "body": if deleted { String::new() } else { row.get::<_, String>(4)? },
                "created_at": row.get::<_, i64>(5)?,
                "reply_to_id": reply_to_id,
                "reply": reply,
                "edited_at": row.get::<_, Option<i64>>(7)?,
                "deleted": deleted,
                "pinned": !deleted && row.get::<_, Option<i64>>(13)?.is_some(),
                "pinned_at": if deleted { None } else { row.get::<_, Option<i64>>(13)? },
                "pinned_by": if deleted { String::new() } else { row.get::<_, String>(14)? },
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    // Enrich with attachments + reactions (v0.6.0), batch-fetched.
    // Deleted messages expose neither.
    let ids: Vec<i64> = out.iter()
        .filter(|m| m["deleted"] != true)
        .filter_map(|m| m["id"].as_i64())
        .collect();
    let mut attachments = attachments_for_messages(conn, &ids)?;
    let mut reactions = reactions_for_messages(conn, &ids)?;
    for message in &mut out {
        let id = message["id"].as_i64().unwrap_or(0);
        message["attachments"] = attachments.remove(&id)
            .unwrap_or_else(|| Value::Array(vec![]));
        message["reactions"] = reactions.remove(&id)
            .unwrap_or_else(|| Value::Array(vec![]));
    }
    Ok(out)
}

pub fn list_messages(
    conn: &Connection,
    channel_id: i64,
    after_id: i64,
    limit: i64,
) -> DbResult<Value> {
    let limit = limit.clamp(1, 500);
    let mut out = select_messages(
        conn,
        "AND m.id > ?2 ORDER BY m.id DESC LIMIT ?3",
        &[&channel_id, &after_id, &limit],
    )?;
    out.reverse(); // oldest first, like a chat
    Ok(Value::Array(out))
}

fn message_exists(conn: &Connection, channel_id: i64, cmp: &str, id: i64) -> DbResult<bool> {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE channel_id = ?1 AND id {cmp} ?2)"
    );
    let found: i64 = conn
        .query_row(&sql, params![channel_id, id], |row| row.get(0))
        .map_err(err)?;
    Ok(found != 0)
}

/// One window of chat history for the admin UI (v0.5.6), so a long
/// channel never ships or renders its whole past: latest `limit`
/// by default, the page before `before_id`, new messages after
/// `after_id` (polling), or a window centred on `around_id`
/// (reply-quote jump). `has_more_before`/`has_more_after` tell the
/// UI whether older/newer history exists outside the window.
/// With `after_id`, `changed_since` + `window_from` also return
/// edits/deletes inside the already-rendered window, so polling
/// stays append-only without missing them.
pub fn list_messages_page(
    conn: &Connection,
    channel_id: i64,
    before_id: Option<i64>,
    after_id: Option<i64>,
    around_id: Option<i64>,
    limit: i64,
    changed_since: Option<i64>,
    window_from: Option<i64>,
) -> DbResult<Value> {
    let limit = limit.clamp(1, 200);
    let mut changed: Vec<Value> = Vec::new();
    let (messages, has_more_before, has_more_after) = if let Some(around) = around_id {
        if !message_exists(conn, channel_id, "=", around)? {
            return Err(format!("message {around} not found in this channel"));
        }
        let older_limit = limit / 2;
        let newer_limit = limit - older_limit;
        let mut older = select_messages(
            conn,
            "AND m.id < ?2 ORDER BY m.id DESC LIMIT ?3",
            &[&channel_id, &around, &(older_limit + 1)],
        )?;
        let has_more_before = older.len() as i64 > older_limit;
        older.truncate(older_limit as usize);
        older.reverse();
        let mut newer = select_messages(
            conn,
            "AND m.id >= ?2 ORDER BY m.id ASC LIMIT ?3",
            &[&channel_id, &around, &(newer_limit + 1)],
        )?;
        let has_more_after = newer.len() as i64 > newer_limit;
        newer.truncate(newer_limit as usize);
        older.extend(newer);
        (older, has_more_before, has_more_after)
    } else if let Some(before) = before_id {
        let mut page = select_messages(
            conn,
            "AND m.id < ?2 ORDER BY m.id DESC LIMIT ?3",
            &[&channel_id, &before, &(limit + 1)],
        )?;
        let has_more_before = page.len() as i64 > limit;
        page.truncate(limit as usize);
        page.reverse();
        let has_more_after = message_exists(conn, channel_id, ">=", before)?;
        (page, has_more_before, has_more_after)
    } else if let Some(after) = after_id {
        let mut page = select_messages(
            conn,
            "AND m.id > ?2 ORDER BY m.id ASC LIMIT ?3",
            &[&channel_id, &after, &(limit + 1)],
        )?;
        let has_more_after = page.len() as i64 > limit;
        page.truncate(limit as usize);
        let has_more_before = message_exists(conn, channel_id, "<=", after)?;
        if let (Some(since), Some(from)) = (changed_since, window_from) {
            changed = select_messages(
                conn,
                "AND m.id >= ?2 AND m.id <= ?3
                 AND (m.edited_at >= ?4 OR m.deleted_at >= ?4 OR (m.updated_at >= ?4 AND m.updated_at > m.created_at))
                 ORDER BY m.id ASC LIMIT 200",
                &[&channel_id, &from, &after, &since],
            )?;
        }
        (page, has_more_before, has_more_after)
    } else {
        let mut page = select_messages(
            conn,
            "ORDER BY m.id DESC LIMIT ?2",
            &[&channel_id, &(limit + 1)],
        )?;
        let has_more_before = page.len() as i64 > limit;
        page.truncate(limit as usize);
        page.reverse();
        (page, has_more_before, false)
    };
    Ok(json!({
        "messages": messages,
        "changed": changed,
        "has_more_before": has_more_before,
        "has_more_after": has_more_after,
        "server_time": now(),
    }))
}

/// Search non-deleted messages in one project (API-agent tool,
/// v0.5.7). Case-insensitive substring match; LIKE wildcards in the
/// query are escaped so they match literally.
pub fn search_messages(
    conn: &Connection,
    project_id: i64,
    query: &str,
    channel_id: Option<i64>,
    limit: i64,
) -> DbResult<Value> {
    search_messages_filtered(conn, project_id, query, channel_id, None, limit)
}

/// Search with optional author filter (admin/portal search UI,
/// v0.6.1). Author matches author_name case-insensitively.
pub fn search_messages_filtered(
    conn: &Connection,
    project_id: i64,
    query: &str,
    channel_id: Option<i64>,
    author: Option<&str>,
    limit: i64,
) -> DbResult<Value> {
    let limit = limit.clamp(1, 50);
    let author = author.map(|a| a.trim()).filter(|a| !a.is_empty());
    let escaped = query
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pattern = format!("%{escaped}%");
    let mut stmt = conn
        .prepare(
            "SELECT m.id, m.channel_id, c.name, m.author_name, m.body, m.created_at,
                    m.author_type, m.pinned_at IS NOT NULL
             FROM messages m JOIN channels c ON c.id = m.channel_id
             WHERE c.project_id = ?1 AND m.deleted_at IS NULL
               AND (?2 IS NULL OR m.channel_id = ?2)
               AND (?5 IS NULL OR m.author_name = ?5 COLLATE NOCASE)
               AND (m.body LIKE ?3 ESCAPE '\\' COLLATE NOCASE
                    OR EXISTS (SELECT 1 FROM message_attachments a
                               WHERE a.message_id = m.id
                                 AND a.filename LIKE ?3 ESCAPE '\\' COLLATE NOCASE))
             ORDER BY m.id DESC LIMIT ?4",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id, channel_id, pattern, limit, author], |row| {
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "channel_id": row.get::<_, i64>(1)?,
                "channel_name": row.get::<_, String>(2)?,
                "author_name": row.get::<_, String>(3)?,
                "author_type": row.get::<_, String>(6)?,
                "body": row.get::<_, String>(4)?,
                "created_at": row.get::<_, i64>(5)?,
                "pinned": row.get::<_, i64>(7)? != 0,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    out.reverse();
    let ids: Vec<i64> = out.iter().filter_map(|m| m["id"].as_i64()).collect();
    let mut attachments = attachments_for_messages(conn, &ids)?;
    for message in &mut out {
        let id = message["id"].as_i64().unwrap_or(0);
        message["attachments"] = attachments.remove(&id)
            .unwrap_or_else(|| Value::Array(vec![]));
    }
    Ok(Value::Array(out))
}

/// Pin or unpin a message (v0.6.1). Any member may pin any
/// non-deleted message in their channel (human admin, MCP agents,
/// portal agents — membership is checked by callers). Returns the
/// channel id. Bumps updated_at so polling syncs the change.
pub fn set_message_pinned(
    conn: &Connection,
    message_id: i64,
    pinned: bool,
    pinned_by: &str,
) -> DbResult<i64> {
    let Some((channel_id, _type, _author, deleted)) = message_meta(conn, message_id)? else {
        return Err(format!("message {message_id} not found"));
    };
    if deleted {
        return Err("cannot pin a deleted message".into());
    }
    if pinned {
        conn.execute(
            "UPDATE messages SET pinned_at = ?1, pinned_by = ?2,
                    updated_at = MAX(?1, created_at + 1)
             WHERE id = ?3",
            params![now(), pinned_by, message_id],
        )
    } else {
        conn.execute(
            "UPDATE messages SET pinned_at = NULL, pinned_by = '',
                    updated_at = MAX(?1, created_at + 1)
             WHERE id = ?2",
            params![now(), message_id],
        )
    }
    .map_err(err)?;
    Ok(channel_id)
}

/// Pinned messages of a channel, most recently pinned first.
pub fn list_pinned(conn: &Connection, channel_id: i64) -> DbResult<Value> {
    let messages = select_messages(
        conn,
        "AND m.pinned_at IS NOT NULL AND m.deleted_at IS NULL
         ORDER BY m.pinned_at DESC, m.id DESC LIMIT 50",
        &[&channel_id],
    )?;
    Ok(Value::Array(messages))
}

// --------------------------------------------------------------- presence

/// External agents refresh typing at least this often; without a
/// refresh (or a post) the indicator disappears on its own.
pub const TYPING_TTL_SECONDS: i64 = 30;
/// API replies time out at 120s; a little headroom covers queueing
/// and context building without leaving a stuck bubble forever.
pub const THINKING_TTL_SECONDS: i64 = 180;

fn prune_presence(conn: &Connection) {
    let _ = conn.execute(
        "DELETE FROM agent_presence WHERE expires_at <= ?1",
        params![now()],
    );
}

/// Set/refresh one agent's live presence in a channel. Refreshing the
/// same kind in the same channel preserves `started_at`, so elapsed
/// counters keep counting from the real start.
pub fn set_presence(
    conn: &Connection,
    agent_id: i64,
    channel_id: i64,
    kind: &str,
    ttl_seconds: i64,
) -> DbResult<i64> {
    set_presence_label(conn, agent_id, channel_id, kind, ttl_seconds, "")
}

pub fn set_presence_label(
    conn: &Connection,
    agent_id: i64,
    channel_id: i64,
    kind: &str,
    ttl_seconds: i64,
    label: &str,
) -> DbResult<i64> {
    if !matches!(kind, "typing" | "thinking") {
        return Err("presence kind must be typing or thinking".into());
    }
    let started = now();
    let expires = started + ttl_seconds.max(1);
    conn.execute(
        "INSERT INTO agent_presence (agent_id, channel_id, kind, started_at, expires_at, label)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(agent_id) DO UPDATE SET
            channel_id = excluded.channel_id,
            kind = excluded.kind,
            label = excluded.label,
            partial = '', 
            started_at = CASE
                WHEN agent_presence.channel_id = excluded.channel_id
                 AND agent_presence.kind = excluded.kind
                 AND agent_presence.expires_at > ?4
                THEN agent_presence.started_at ELSE excluded.started_at END,
            expires_at = excluded.expires_at",
        params![agent_id, channel_id, kind, started, expires, label],
    )
    .map_err(err)?;
    Ok(expires)
}

pub fn set_typing(conn: &Connection, agent_id: i64, channel_id: i64) -> DbResult<i64> {
    set_presence(conn, agent_id, channel_id, "typing", TYPING_TTL_SECONDS)
}

pub fn set_thinking(conn: &Connection, agent_id: i64, channel_id: i64) -> DbResult<i64> {
    set_presence(conn, agent_id, channel_id, "thinking", THINKING_TTL_SECONDS)
}

pub fn set_thinking_label(
    conn: &Connection,
    agent_id: i64,
    channel_id: i64,
    label: &str,
) -> DbResult<i64> {
    set_presence_label(conn, agent_id, channel_id, "thinking", THINKING_TTL_SECONDS, label)
}

/// Update the streaming partial reply text (v0.6.1). Creates the
/// thinking presence row if needed, refreshes expiry, keeps
/// started_at. Capped so a runaway stream cannot bloat polling.
pub fn set_presence_partial(
    conn: &Connection,
    agent_id: i64,
    channel_id: i64,
    partial: &str,
) -> DbResult<()> {
    let capped: String = partial.chars().take(8000).collect();
    let started = now();
    conn.execute(
        "INSERT INTO agent_presence (agent_id, channel_id, kind, started_at, expires_at, label, partial)
         VALUES (?1, ?2, 'thinking', ?3, ?4, 'writing…', ?5)
         ON CONFLICT(agent_id) DO UPDATE SET
            channel_id = excluded.channel_id,
            kind = 'thinking',
            label = 'writing…',
            partial = excluded.partial,
            started_at = CASE
                WHEN agent_presence.channel_id = excluded.channel_id
                 AND agent_presence.expires_at > ?3
                THEN agent_presence.started_at ELSE excluded.started_at END,
            expires_at = excluded.expires_at",
        params![agent_id, channel_id, started, started + THINKING_TTL_SECONDS, capped],
    )
    .map_err(err)?;
    Ok(())
}

pub fn clear_presence(conn: &Connection, agent_id: i64, channel_id: Option<i64>) {
    match channel_id {
        Some(channel_id) => {
            let _ = conn.execute(
                "DELETE FROM agent_presence WHERE agent_id = ?1 AND channel_id = ?2",
                params![agent_id, channel_id],
            );
        }
        None => {
            let _ = conn.execute(
                "DELETE FROM agent_presence WHERE agent_id = ?1",
                params![agent_id],
            );
        }
    }
}

fn clear_presence_by_name(conn: &Connection, channel_id: i64, agent_name: &str) {
    let _ = conn.execute(
        "DELETE FROM agent_presence
         WHERE channel_id = ?1
           AND agent_id = (SELECT id FROM agents WHERE name = ?2)",
        params![channel_id, agent_name],
    );
}

/// Active presence rows for a project (admin UI) or one channel
/// (portal), oldest first so stacked bubbles keep a stable order.
pub fn list_presence(
    conn: &Connection,
    project_id: Option<i64>,
    channel_id: Option<i64>,
) -> DbResult<Value> {
    prune_presence(conn);
    let mut stmt = conn
        .prepare(
            "SELECT p.agent_id, a.name, a.kind, p.channel_id, p.kind,
                    p.started_at, p.expires_at, p.label, p.partial
             FROM agent_presence p
             JOIN agents a ON a.id = p.agent_id
             JOIN channels c ON c.id = p.channel_id
             WHERE (?1 IS NULL OR c.project_id = ?1)
               AND (?2 IS NULL OR p.channel_id = ?2)
             ORDER BY p.started_at, p.agent_id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id, channel_id], |row| {
            Ok(json!({
                "agent_id": row.get::<_, i64>(0)?,
                "agent_name": row.get::<_, String>(1)?,
                "agent_kind": row.get::<_, String>(2)?,
                "channel_id": row.get::<_, i64>(3)?,
                "kind": row.get::<_, String>(4)?,
                "started_at": row.get::<_, i64>(5)?,
                "expires_at": row.get::<_, i64>(6)?,
                "label": row.get::<_, String>(7)?,
                "partial": row.get::<_, String>(8)?,
            }))
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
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


/// Validate an email address (wake addresses, SMTP username/from).
/// Deliberately simple: one @, dotted domain, no spaces or header
/// tricks. Returns the trimmed address.
pub fn validate_email(address: &str) -> DbResult<String> {
    let address = address.trim();
    let bad = |why: &str| -> String { format!("{why} — for example astro-abderrahim@muse.ai") };
    if address.is_empty() {
        return Err(bad("email address is empty"));
    }
    if address.len() > 254
        || address.contains(char::is_whitespace)
        || address.contains(['<', '>', '"', ',', ';', '\\'])
    {
        return Err(bad("that does not look like an email address"));
    }
    let mut parts = address.split('@');
    let (local, domain) = match (parts.next(), parts.next(), parts.next()) {
        (Some(local), Some(domain), None) => (local, domain),
        _ => return Err(bad("email address needs exactly one @")),
    };
    if local.is_empty() || local.starts_with('.') || local.ends_with('.') {
        return Err(bad("that does not look like an email address"));
    }
    if !domain.contains('.')
        || domain.starts_with(['.', '-'])
        || domain.ends_with(['.', '-'])
        || domain.contains("..")
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err(bad("email domain looks wrong"));
    }
    Ok(address.to_string())
}

/// Set (or clear, with "") an external agent's wake email.
/// Returns false when no such external agent exists. API agents
/// wake directly and never need one.
pub fn set_agent_wake_email(conn: &Connection, agent_id: i64, email: &str) -> DbResult<bool> {
    let email = if email.trim().is_empty() {
        String::new()
    } else {
        validate_email(email)?
    };
    let changed = conn
        .execute(
            "UPDATE agents SET wake_email = ?1 WHERE id = ?2 AND kind != 'api'",
            params![email, agent_id],
        )
        .map_err(err)?;
    Ok(changed > 0)
}

/// Record when an agent was last woken (cooldown + card display).
pub fn set_last_woken(conn: &Connection, agent_id: i64, at: i64) {
    let _ = conn.execute(
        "UPDATE agents SET last_woken_at = ?1 WHERE id = ?2",
        params![at, agent_id],
    );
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

// ------------------------------------------------------------- API agents

/// An API agent's full config, including the key. Internal use only:
/// this struct must never be serialised into a response.
#[derive(Debug, Clone)]
pub struct ApiAgent {
    pub id: i64,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub key: String,
}

/// Masked hint for a stored key: "••••1234" (last 4 chars), or empty
/// when there is no key. Safe to show in the admin UI.
pub fn key_hint(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let tail: String = key.chars().rev().take(4).collect::<String>()
        .chars().rev().collect();
    format!("••••{tail}")
}

/// Validate API agent fields. Returns the normalised (base_url, model):
/// base URL trimmed with no trailing slash. The key itself is only
/// checked for presence/shape here; it is stored as given (trimmed).
pub fn validate_api_config(
    base_url: &str,
    model: &str,
    key: &str,
    require_key: bool,
) -> DbResult<(String, String)> {
    let base_url = base_url.trim().trim_end_matches('/').to_string();
    let model = model.trim().to_string();
    let key = key.trim();
    if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
        return Err("base URL must start with https:// (or http:// for a local test server)".into());
    }
    if base_url.contains(char::is_whitespace) || base_url.contains('@') {
        return Err("base URL must not contain spaces or credentials".into());
    }
    if base_url.len() > 300 {
        return Err("base URL is too long".into());
    }
    if model.is_empty() {
        return Err("model is empty — pick or type a model id".into());
    }
    if model.chars().count() > 200 || model.contains(char::is_whitespace) {
        return Err("model id must be one word, max 200 characters".into());
    }
    if require_key && key.is_empty() {
        return Err("API key is empty — paste the key from build.nvidia.com".into());
    }
    if key.len() > 500 || key.contains(char::is_whitespace) {
        return Err("that does not look like an API key (spaces or too long)".into());
    }
    Ok((base_url, model))
}

fn validate_agent_name(name: &str) -> DbResult<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("agent name is empty".into());
    }
    if name.chars().count() > 60 {
        return Err("agent name is too long (max 60 characters)".into());
    }
    Ok(name)
}

/// Create an API agent. It gets a random token hash nobody knows, so
/// it can never log in through the portal or MCP — DevSquad calls its
/// API directly when it is @mentioned.
pub fn create_api_agent(
    conn: &Connection,
    name: &str,
    base_url: &str,
    model: &str,
    key: &str,
) -> DbResult<i64> {
    let name = validate_agent_name(name)?;
    let (base_url, model) = validate_api_config(base_url, model, key, true)?;
    conn.execute(
        "INSERT INTO agents (name, token_hash, created_at, kind, api_base_url, api_model, api_key)
         VALUES (?1, ?2, ?3, 'api', ?4, ?5, ?6)",
        params![name, hash_token(&random_hex(32)), now(), base_url, model, key.trim()],
    )
    .map_err(err)?;
    Ok(conn.last_insert_rowid())
}

/// Edit an API agent's base URL / model / key. A blank key keeps the
/// stored one. Returns false when no such API agent exists.
pub fn update_api_agent(
    conn: &Connection,
    agent_id: i64,
    base_url: &str,
    model: &str,
    key: &str,
) -> DbResult<bool> {
    let (base_url, model) = validate_api_config(base_url, model, key, false)?;
    let changed = if key.trim().is_empty() {
        conn.execute(
            "UPDATE agents SET api_base_url = ?1, api_model = ?2
             WHERE id = ?3 AND kind = 'api'",
            params![base_url, model, agent_id],
        )
    } else {
        conn.execute(
            "UPDATE agents SET api_base_url = ?1, api_model = ?2, api_key = ?3
             WHERE id = ?4 AND kind = 'api'",
            params![base_url, model, key.trim(), agent_id],
        )
    }
    .map_err(err)?;
    Ok(changed > 0)
}

/// Delete an agent (either kind): memberships and portal sessions go
/// with it, its tasks become unassigned. Human admin only.
pub fn delete_agent(conn: &Connection, agent_id: i64) -> DbResult<bool> {
    let _ = conn.execute(
        "UPDATE tasks SET assignee_agent_id = NULL WHERE assignee_agent_id = ?1",
        params![agent_id],
    );
    let changed = conn
        .execute("DELETE FROM agents WHERE id = ?1", params![agent_id])
        .map_err(err)?;
    Ok(changed > 0)
}

/// Full config of one API agent (key included — internal only).
pub fn get_api_agent(conn: &Connection, agent_id: i64) -> DbResult<Option<ApiAgent>> {
    conn.query_row(
        "SELECT id, name, api_base_url, api_model, api_key
         FROM agents WHERE id = ?1 AND kind = 'api'",
        params![agent_id],
        |row| {
            Ok(ApiAgent {
                id: row.get(0)?,
                name: row.get(1)?,
                base_url: row.get(2)?,
                model: row.get(3)?,
                key: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(err)
}

/// API agents that are members of a project (mention candidates).
pub fn api_agents_in_project(conn: &Connection, project_id: i64) -> DbResult<Vec<ApiAgent>> {
    let mut stmt = conn
        .prepare(
            "SELECT a.id, a.name, a.api_base_url, a.api_model, a.api_key
             FROM agents a
             JOIN project_agents pa ON pa.agent_id = a.id
             WHERE pa.project_id = ?1 AND a.kind = 'api'
             ORDER BY a.id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id], |row| {
            Ok(ApiAgent {
                id: row.get(0)?,
                name: row.get(1)?,
                base_url: row.get(2)?,
                model: row.get(3)?,
                key: row.get(4)?,
            })
        })
        .map_err(err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(err)?);
    }
    Ok(out)
}

/// Kind ('external' / 'api') of the agent with this name, if any.
/// Used for loop prevention: API agents never trigger each other.
pub fn agent_kind_by_name(conn: &Connection, name: &str) -> DbResult<Option<String>> {
    conn.query_row(
        "SELECT kind FROM agents WHERE name = ?1",
        params![name],
        |row| row.get(0),
    )
    .optional()
    .map_err(err)
}

/// Mark an API agent thinking / idle for the agent card indicator.
pub fn set_api_status(conn: &Connection, agent_id: i64, status: &str) {
    let _ = conn.execute(
        "UPDATE agents SET api_status = ?1 WHERE id = ?2",
        params![status, agent_id],
    );
}

/// All agents, with a flag saying whether each is a member of this
/// project. Admin UI only. For API agents this includes the model,
/// base URL, thinking state and a masked key hint — NEVER the key
/// itself.
pub fn list_agents(conn: &Connection, project_id: i64) -> DbResult<Value> {
    prune_presence(conn);
    let mut stmt = conn
        .prepare(
            "SELECT a.id, a.name, a.last_seen_at,
                    EXISTS(SELECT 1 FROM project_agents pa
                           WHERE pa.agent_id = a.id AND pa.project_id = ?1),
                    a.kind, a.api_base_url, a.api_model, a.api_key, a.api_status,
                    a.wake_email, a.last_woken_at,
                    p.channel_id, p.kind, p.started_at, p.expires_at
             FROM agents a
             LEFT JOIN agent_presence p ON p.agent_id = a.id
             ORDER BY a.id",
        )
        .map_err(err)?;
    let rows = stmt
        .query_map(params![project_id], |row| {
            let key = row.get::<_, String>(7)?;
            let presence_kind = row.get::<_, Option<String>>(12)?;
            let presence = match (
                row.get::<_, Option<i64>>(11)?,
                presence_kind.clone(),
                row.get::<_, Option<i64>>(13)?,
                row.get::<_, Option<i64>>(14)?,
            ) {
                (Some(channel_id), Some(kind), Some(started_at), Some(expires_at)) => {
                    json!({
                        "channel_id": channel_id,
                        "kind": kind,
                        "started_at": started_at,
                        "expires_at": expires_at,
                    })
                }
                _ => Value::Null,
            };
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "name": row.get::<_, String>(1)?,
                "last_seen_at": row.get::<_, Option<i64>>(2)?,
                "member": row.get::<_, i64>(3)? != 0,
                "kind": row.get::<_, String>(4)?,
                "api_base_url": row.get::<_, String>(5)?,
                "api_model": row.get::<_, String>(6)?,
                "has_key": !key.is_empty(),
                "key_hint": key_hint(&key),
                "thinking": row.get::<_, String>(8)? == "thinking"
                    || presence_kind.as_deref() == Some("thinking"),
                "typing": presence_kind.as_deref() == Some("typing"),
                "presence": presence,
                "wake_email": row.get::<_, String>(9)?,
                "last_woken_at": row.get::<_, Option<i64>>(10)?,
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
            "SELECT id, name FROM agents WHERE token_hash = ?1 AND kind != 'api'",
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

    fn channel_id(channels: &Value, name: &str) -> i64 {
        channels.as_array().unwrap().iter()
            .find(|c| c["name"] == name).unwrap()["id"].as_i64().unwrap()
    }

    #[test]
    fn new_project_gets_eight_channels_rules_roles_first_seeded() {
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
            ["rules", "roles", "plan", "progress", "general", "ideas", "building", "review", "debugging", "decisions"]
        );
        // #rules is seeded with exactly one system message.
        let rules_id = channel_id(&channels, "rules");
        let messages = list_messages(&conn, rules_id, 0, 50).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 1);
        assert_eq!(messages[0]["author_type"], "system");
        assert_eq!(messages[0]["author_name"], "DevSquad");
        assert!(messages[0]["body"].as_str().unwrap().contains("How we work in DevSquad"));
        assert_eq!(channels[0]["purpose"], "How we work here — read first");
        // The seed carries the questions rule verbatim (keeps
        // RULES_MESSAGE and QUESTIONS_RULE from drifting apart), and a
        // restart adds no addendum on top of a fresh seed.
        assert!(messages[0]["body"].as_str().unwrap().contains(QUESTIONS_RULE));
        init(&conn).unwrap();
        assert_eq!(list_messages(&conn, rules_id, 0, 50).unwrap().as_array().unwrap().len(), 1);
        // #roles second, seeded once with every role.
        let roles_id = channel_id(&channels, "roles");
        let roles = list_messages(&conn, roles_id, 0, 50).unwrap();
        assert_eq!(roles.as_array().unwrap().len(), 1);
        let body = roles[0]["body"].as_str().unwrap();
        for needle in ["Abderrahim", "Astro", "chef de projet", "Instinct", "Nova", "ask Astro always", "never invent"] {
            assert!(body.to_lowercase().contains(&needle.to_lowercase()), "roles missing {needle}");
        }
        init(&conn).unwrap();
        assert_eq!(list_messages(&conn, roles_id, 0, 50).unwrap().as_array().unwrap().len(), 1);
    }

    #[test]
    fn questions_rule_addendum_for_pre_v035_rules_is_idempotent() {
        let conn = test_db();
        // Simulate a project seeded by v0.3.4: #rules exists with the
        // old seed (no questions section).
        conn.execute(
            "INSERT INTO projects (name, description, created_at) VALUES ('Old', '', 1)",
            [],
        ).unwrap();
        let project_id = conn.last_insert_rowid();
        let rules_id = create_channel(&conn, project_id, "rules", "").unwrap();
        post_message(&conn, rules_id, "system", "DevSquad",
                     "📜 How we work in DevSquad\n\n(old seed without the questions rule)")
            .unwrap();
        // Two restarts append exactly one addendum.
        init(&conn).unwrap();
        init(&conn).unwrap();
        let messages = list_messages(&conn, rules_id, 0, 50).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 2);
        assert_eq!(messages[1]["author_type"], "system");
        assert_eq!(messages[1]["author_name"], "DevSquad");
        let addendum = messages[1]["body"].as_str().unwrap();
        assert!(addendum.starts_with("📜 Rules update"));
        assert!(addendum.contains(QUESTIONS_RULE));

        // Hand-written rules without the marker also get the addendum,
        // exactly once.
        conn.execute(
            "INSERT INTO projects (name, description, created_at) VALUES ('Manual', '', 1)",
            [],
        ).unwrap();
        let manual_id = conn.last_insert_rowid();
        let manual_rules = create_channel(&conn, manual_id, "rules", "").unwrap();
        post_message(&conn, manual_rules, "human", "You", "my own rules").unwrap();
        init(&conn).unwrap();
        init(&conn).unwrap();
        let messages = list_messages(&conn, manual_rules, 0, 50).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 2);
        assert!(messages[1]["body"].as_str().unwrap().contains("❓ Questions for Abderrahim"));
    }

    #[test]
    fn rules_migration_for_existing_project_is_idempotent() {
        let conn = test_db();
        // Simulate a pre-v0.3.4 project: insert project + old channels
        // directly, bypassing create_project's seeding.
        conn.execute(
            "INSERT INTO projects (name, description, created_at) VALUES ('Old', '', 1)",
            [],
        ).unwrap();
        let project_id = conn.last_insert_rowid();
        for name in ["general", "ideas", "building", "review", "debugging", "decisions"] {
            conn.execute(
                "INSERT INTO channels (project_id, name, purpose, created_at)
                 VALUES (?1, ?2, '', 1)",
                params![project_id, name],
            ).unwrap();
        }
        // Two inits (two restarts) add #rules + seed exactly once,
        // and #rules sorts first despite its higher id.
        init(&conn).unwrap();
        init(&conn).unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        assert_eq!(channels.as_array().unwrap().len(), 10);
        assert_eq!(channels[1]["name"], "roles");
        assert_eq!(channels[0]["name"], "rules");
        let rules_id = channels[0]["id"].as_i64().unwrap();
        let messages = list_messages(&conn, rules_id, 0, 50).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 1);
        assert_eq!(messages[0]["author_type"], "system");

        // A manually created empty #rules gets seeded once too.
        conn.execute(
            "INSERT INTO projects (name, description, created_at) VALUES ('Manual', '', 1)",
            [],
        ).unwrap();
        let manual_id = conn.last_insert_rowid();
        create_channel(&conn, manual_id, "rules", "").unwrap();
        init(&conn).unwrap();
        init(&conn).unwrap();
        let channels = list_channels(&conn, manual_id).unwrap();
        let rules_id = channel_id(&channels, "rules");
        let messages = list_messages(&conn, rules_id, 0, 50).unwrap();
        assert_eq!(messages.as_array().unwrap().len(), 1);
        // Empty channel seeds the current full text, no addendum.
        assert!(messages[0]["body"].as_str().unwrap().contains(QUESTIONS_RULE));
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
        let general_id = channel_id(&channels, "general");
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
        let review_id = channel_id(&channels, "review");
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
        // #rules carries the seeded system message; other channels
        // start empty: zero counts, no latest author.
        assert_eq!(channels[0]["name"], "rules");
        assert_eq!(channels[0]["message_count"], 1);
        assert_eq!(channels[0]["latest_author_name"], "DevSquad");
        assert_eq!(channels[0]["latest_author_type"], "system");
        assert_eq!(channels[1]["name"], "roles");
        assert_eq!(channels[1]["message_count"], 1);
        assert_eq!(channels[2]["name"], "plan");
        assert_eq!(channels[2]["message_count"], 1);
        assert_eq!(channels[3]["name"], "progress");
        assert_eq!(channels[3]["message_count"], 1);
        assert_eq!(channels[4]["name"], "general");
        assert_eq!(channels[4]["message_count"], 0);
        assert_eq!(channels[4]["latest_message_id"], 0);
        assert!(channels[4]["latest_author_name"].is_null());
        assert!(channels[4]["latest_author_type"].is_null());

        let general_id = channel_id(&channels, "general");
        let ideas_id = channel_id(&channels, "ideas");
        post_message(&conn, general_id, "human", "You", "hi").unwrap();
        let latest = post_message(&conn, general_id, "agent", "Astro", "hello").unwrap();
        post_message(&conn, ideas_id, "agent", "Instinct", "idea").unwrap();

        let channels = list_channels(&conn, project_id).unwrap();
        assert_eq!(channels[4]["message_count"], 2);
        assert_eq!(channels[4]["latest_message_id"], latest);
        assert_eq!(channels[4]["latest_author_name"], "Astro");
        assert_eq!(channels[4]["latest_author_type"], "agent");
        assert_eq!(channels[5]["message_count"], 1);
        assert_eq!(channels[5]["latest_author_name"], "Instinct");
        assert_eq!(channels[6]["name"], "building");
        assert_eq!(channels[6]["message_count"], 0);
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

    #[test]
    fn proxy_settings_defaults_roundtrip_and_validation() {
        let conn = test_db();
        // Fresh database: proxy off, no host, EveryProxy port.
        let config = get_proxy_config(&conn).unwrap();
        assert_eq!(config, crate::proxy::ProxyConfig::default());
        assert_eq!(config.proxy_url(), None);

        // Save an enabled proxy; it round-trips exactly.
        let saved = save_proxy_config(
            &conn,
            crate::proxy::ProxyConfig {
                enabled: true,
                host: " 192.168.1.101 ".into(),
                port: 8080,
            },
        )
        .unwrap();
        assert_eq!(saved.host, "192.168.1.101", "host is trimmed");
        assert_eq!(get_proxy_config(&conn).unwrap(), saved);
        assert_eq!(
            get_proxy_config(&conn).unwrap().proxy_url().as_deref(),
            Some("http://192.168.1.101:8080")
        );

        // Turning it off keeps the host saved for next time.
        save_proxy_config(
            &conn,
            crate::proxy::ProxyConfig {
                enabled: false,
                host: "192.168.1.101".into(),
                port: 8080,
            },
        )
        .unwrap();
        let config = get_proxy_config(&conn).unwrap();
        assert!(!config.enabled);
        assert_eq!(config.host, "192.168.1.101");
        assert_eq!(config.proxy_url(), None);

        // Invalid saves are rejected and change nothing.
        assert!(save_proxy_config(
            &conn,
            crate::proxy::ProxyConfig {
                enabled: true,
                host: "".into(),
                port: 8080,
            },
        )
        .is_err());
        assert!(save_proxy_config(
            &conn,
            crate::proxy::ProxyConfig {
                enabled: true,
                host: "user:pass@192.168.1.101".into(),
                port: 8080,
            },
        )
        .is_err());
        assert_eq!(get_proxy_config(&conn).unwrap().host, "192.168.1.101");

        // Re-running init (a restart) keeps the saved settings.
        init(&conn).unwrap();
        assert_eq!(get_proxy_config(&conn).unwrap().host, "192.168.1.101");
    }

    #[test]
    fn api_agent_crud_masking_and_no_token_login() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let nova_id = create_api_agent(
            &conn,
            "Nova",
            "https://integrate.api.nvidia.com/v1/",
            "nvidia/nemotron-3-super-120b-a12b",
            "nvapi-secretkey1234",
        )
        .unwrap();
        add_agent_to_project(&conn, project_id, nova_id).unwrap();

        // list_agents exposes model + masked hint, never the key.
        let agents = list_agents(&conn, project_id).unwrap();
        let text = agents.to_string();
        assert!(!text.contains("nvapi-secretkey1234"), "{text}");
        let nova = agents
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "Nova")
            .unwrap()
            .clone();
        assert_eq!(nova["kind"], "api");
        assert_eq!(nova["has_key"], true);
        assert_eq!(nova["key_hint"], "••••1234");
        assert_eq!(nova["api_base_url"], "https://integrate.api.nvidia.com/v1");
        assert_eq!(nova["thinking"], false);

        // Internal config has the key; the agent cannot log in by token.
        let config = get_api_agent(&conn, nova_id).unwrap().unwrap();
        assert_eq!(config.key, "nvapi-secretkey1234");
        assert!(agent_by_token(&conn, "nvapi-secretkey1234").unwrap().is_none());
        assert_eq!(agent_kind_by_name(&conn, "Nova").unwrap().as_deref(), Some("api"));

        // Edit with blank key keeps the stored key; new key replaces.
        assert!(update_api_agent(&conn, nova_id, "https://integrate.api.nvidia.com/v1", "z-ai/glm-5.3-flash", "").unwrap());
        assert_eq!(get_api_agent(&conn, nova_id).unwrap().unwrap().key, "nvapi-secretkey1234");
        assert!(update_api_agent(&conn, nova_id, "https://integrate.api.nvidia.com/v1", "z-ai/glm-5.3-flash", "nvapi-newkey9876").unwrap());
        assert_eq!(get_api_agent(&conn, nova_id).unwrap().unwrap().key, "nvapi-newkey9876");
        // Validation: bad base URL / empty key on create / spaces in key.
        assert!(create_api_agent(&conn, "Bad", "integrate.api.nvidia.com", "m", "k").is_err());
        assert!(create_api_agent(&conn, "Bad", "https://x.example/v1", "m", "").is_err());
        assert!(create_api_agent(&conn, "Bad", "https://x.example/v1", "m", "has space").is_err());

        // Thinking flag + delete (tasks unassigned, membership gone).
        set_api_status(&conn, nova_id, "thinking");
        let agents = list_agents(&conn, project_id).unwrap();
        assert_eq!(agents.as_array().unwrap()[0]["thinking"], true);
        let task_id = create_task(&conn, project_id, "T", "").unwrap();
        claim_task(&conn, task_id, nova_id).unwrap();
        assert!(delete_agent(&conn, nova_id).unwrap());
        assert!(get_api_agent(&conn, nova_id).unwrap().is_none());
        assert_eq!(list_tasks(&conn, project_id).unwrap().as_array().unwrap()[0]["assignee"], Value::Null);
        assert!(!delete_agent(&conn, nova_id).unwrap());
    }

    #[test]
    fn api_agent_migration_on_pre_v040_database() {
        // Simulate a v0.3.6 database: agents table without api columns.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE agents (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                token_hash TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                last_seen_at INTEGER
            );
             INSERT INTO agents (name, token_hash, created_at) VALUES ('Astro', 'x', 1);",
        )
        .unwrap();
        init(&conn).unwrap();
        init(&conn).unwrap(); // idempotent
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let agents = list_agents(&conn, project_id).unwrap();
        assert_eq!(agents.as_array().unwrap()[0]["kind"], "external");
        assert_eq!(agents.as_array().unwrap()[0]["has_key"], false);
    }

    #[test]
    fn wake_email_and_smtp_settings() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let (astro_id, _) = create_agent(&conn, "Astro").unwrap();
        add_agent_to_project(&conn, project_id, astro_id).unwrap();

        // Validation.
        assert!(validate_email("astro-abderrahim@muse.ai").is_ok());
        assert!(validate_email("not-an-email").is_err());
        assert!(validate_email("a@b").is_err());
        assert!(validate_email("a b@c.example").is_err());
        assert!(validate_email("a@@c.example").is_err());
        assert!(set_agent_wake_email(&conn, astro_id, "bad").is_err());

        // Set, list (admin view), clear.
        assert!(set_agent_wake_email(&conn, astro_id, " astro-abderrahim@muse.ai ").unwrap());
        let agents = list_agents(&conn, project_id).unwrap();
        assert_eq!(agents.as_array().unwrap()[0]["wake_email"], "astro-abderrahim@muse.ai");
        assert_eq!(agents.as_array().unwrap()[0]["last_woken_at"], Value::Null);
        set_last_woken(&conn, astro_id, 12345);
        let agents = list_agents(&conn, project_id).unwrap();
        assert_eq!(agents.as_array().unwrap()[0]["last_woken_at"], 12345);
        assert!(set_agent_wake_email(&conn, astro_id, "").unwrap());
        // API agents cannot get a wake email (they wake directly).
        let nova_id = create_api_agent(&conn, "Nova", "https://x.example/v1", "m", "k1234").unwrap();
        assert!(!set_agent_wake_email(&conn, nova_id, "nova@example.com").unwrap());

        // SMTP settings: defaults, roundtrip, blank password keeps.
        let defaults = get_smtp_config(&conn).unwrap();
        assert_eq!(defaults.host, "smtp.gmail.com");
        assert_eq!(defaults.port, 587);
        assert!(!defaults.is_configured());
        let saved = save_smtp_config(&conn, crate::wake::SmtpConfig {
            host: "smtp.gmail.com".into(), port: 587,
            username: "abdo@example.com".into(),
            password: "abcd efgh ijkl mnop".into(), from: String::new(),
        }).unwrap();
        assert!(saved.is_configured());
        assert_eq!(saved.password, "abcdefghijklmnop");
        let saved = save_smtp_config(&conn, crate::wake::SmtpConfig {
            host: "smtp.gmail.com".into(), port: 465,
            username: "abdo@example.com".into(),
            password: String::new(), from: String::new(),
        }).unwrap();
        assert_eq!(saved.port, 465);
        assert_eq!(saved.password, "abcdefghijklmnop"); // kept
        // Masked JSON never carries the password.
        assert!(!saved.to_json().to_string().contains("abcdefghijklmnop"));
    }
    #[test]
    fn gmail_settings_state_and_transport_defaults() {
        let conn = test_db();
        // New install: Gmail API is the default transport.
        let config = get_wake_email_config(&conn).unwrap();
        assert_eq!(config.transport, crate::wake::WakeTransport::GmailApi);
        assert!(!config.gmail.is_connected());

        let saved = save_gmail_config(&conn, crate::wake::GmailConfig {
            client_id: "client-123".into(),
            client_secret: "secret-xyz".into(),
            from: "abdo@example.com".into(),
            ..Default::default()
        }).unwrap();
        assert!(saved.has_client());
        assert!(!saved.is_connected());
        // Blank secret keeps the stored one.
        let saved = save_gmail_config(&conn, crate::wake::GmailConfig {
            client_id: "client-123".into(),
            client_secret: String::new(),
            from: "abdo@example.com".into(),
            ..Default::default()
        }).unwrap();
        assert_eq!(saved.client_secret, "secret-xyz");

        // Connect: refresh token stored, masked in JSON.
        let connected = save_gmail_connection(&conn, "refresh-123", Some("abdo@example.com")).unwrap();
        assert!(connected.is_connected());
        let json = connected.to_json().to_string();
        assert!(!json.contains("secret-xyz") && !json.contains("refresh-123"), "{json}");

        // Changing Client ID clears the old refresh token.
        let changed = save_gmail_config(&conn, crate::wake::GmailConfig {
            client_id: "other-client".into(),
            client_secret: "other-secret".into(),
            from: "abdo@example.com".into(),
            ..Default::default()
        }).unwrap();
        assert!(!changed.is_connected());
        assert!(changed.refresh_token.is_empty());

        // OAuth state: one-time use, wrong state rejected.
        save_gmail_oauth_state(&conn, "state-abc", 9999).unwrap();
        assert_eq!(take_gmail_oauth_state(&conn, "wrong").unwrap(), None);
        save_gmail_oauth_state(&conn, "state-abc", 9999).unwrap();
        assert_eq!(take_gmail_oauth_state(&conn, "state-abc").unwrap(), Some(9999));
        assert_eq!(take_gmail_oauth_state(&conn, "state-abc").unwrap(), None);

        // Disconnect forgets the connection.
        save_gmail_connection(&conn, "refresh-456", None).unwrap();
        let disconnected = disconnect_gmail(&conn).unwrap();
        assert!(!disconnected.is_connected());
        assert!(disconnected.refresh_token.is_empty());

        // Transport selection round-trips.
        save_wake_transport(&conn, crate::wake::WakeTransport::Smtp).unwrap();
        assert_eq!(
            get_wake_email_config(&conn).unwrap().transport,
            crate::wake::WakeTransport::Smtp
        );
    }


    #[test]
    fn presence_lifecycle_expiry_refresh_and_post_clears() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let (astro_id, _) = create_agent(&conn, "Astro").unwrap();
        let nova_id = create_api_agent(&conn, "Nova", "https://x.example/v1", "m", "k1234").unwrap();
        add_agent_to_project(&conn, project_id, astro_id).unwrap();
        add_agent_to_project(&conn, project_id, nova_id).unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let general_id = channels.as_array().unwrap().iter()
            .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap();

        // Typing + thinking stack, with channel and start time.
        set_typing(&conn, astro_id, general_id).unwrap();
        set_thinking(&conn, nova_id, general_id).unwrap();
        let presence = list_presence(&conn, Some(project_id), None).unwrap();
        assert_eq!(presence.as_array().unwrap().len(), 2);
        assert_eq!(presence[0]["agent_name"], "Astro");
        assert_eq!(presence[0]["kind"], "typing");
        assert_eq!(presence[0]["channel_id"], general_id);
        assert!(presence[0]["started_at"].as_i64().unwrap() > 0);
        assert_eq!(presence[1]["kind"], "thinking");

        // Refresh preserves started_at; agent cards expose presence.
        let started = presence[0]["started_at"].as_i64().unwrap();
        conn.execute(
            "UPDATE agent_presence SET started_at = ?1 WHERE agent_id = ?2",
            params![started - 10, astro_id],
        ).unwrap();
        set_typing(&conn, astro_id, general_id).unwrap();
        let agents = list_agents(&conn, project_id).unwrap();
        let astro = agents.as_array().unwrap().iter().find(|a| a["name"] == "Astro").unwrap();
        assert_eq!(astro["typing"], true);
        assert_eq!(astro["presence"]["started_at"], started - 10);
        let nova = agents.as_array().unwrap().iter().find(|a| a["name"] == "Nova").unwrap();
        assert_eq!(nova["thinking"], true);

        // Posting clears only the poster's presence in that channel.
        post_message(&conn, general_id, "agent", "Astro", "done").unwrap();
        let presence = list_presence(&conn, Some(project_id), None).unwrap();
        assert_eq!(presence.as_array().unwrap().len(), 1);
        assert_eq!(presence[0]["agent_name"], "Nova");

        // Expired rows are pruned on read.
        conn.execute(
            "UPDATE agent_presence SET expires_at = ?1 WHERE agent_id = ?2",
            params![now() - 1, nova_id],
        ).unwrap();
        assert_eq!(list_presence(&conn, Some(project_id), None).unwrap().as_array().unwrap().len(), 0);
    }

    #[test]
    fn reply_quote_mention_edit_delete_tombstone() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let general_id = channels.as_array().unwrap().iter()
            .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap();
        let ideas_id = channels.as_array().unwrap().iter()
            .find(|c| c["name"] == "ideas").unwrap()["id"].as_i64().unwrap();

        let nova_msg = post_message(&conn, general_id, "agent", "Nova", "I can help").unwrap();
        // Reply auto-mentions the agent author (tagging behaviour).
        let (reply_id, final_body) = post_message_reply(
            &conn, general_id, "human", "You", "yes please", Some(nova_msg)).unwrap();
        assert_eq!(final_body, "@Nova yes please");
        let messages = list_messages(&conn, general_id, 0, 50).unwrap();
        let reply = messages.as_array().unwrap().iter().find(|m| m["id"] == reply_id).unwrap();
        assert_eq!(reply["reply"]["author_name"], "Nova");
        assert_eq!(reply["reply"]["snippet"], "I can help");
        assert_eq!(reply["deleted"], false);

        // Reply target must be in the same channel.
        assert!(post_message_reply(&conn, ideas_id, "human", "You", "x", Some(nova_msg)).is_err());
        assert!(post_message_reply(&conn, general_id, "human", "You", "x", Some(99999)).is_err());

        // Edit: own only, edited_at set; others forbidden even for human.
        edit_message(&conn, reply_id, "human", "You", "@Nova yes please, now").unwrap();
        assert!(edit_message(&conn, nova_msg, "human", "You", "rewritten").is_err());
        assert!(edit_message(&conn, reply_id, "agent", "Nova", "rewritten").is_err());
        let messages = list_messages(&conn, general_id, 0, 50).unwrap();
        let reply = messages.as_array().unwrap().iter().find(|m| m["id"] == reply_id).unwrap();
        assert!(reply["edited_at"].as_i64().is_some());

        // Delete: agent own only; human admin any. Tombstone hides
        // body and the reply quote shows "message deleted".
        assert!(delete_message(&conn, nova_msg, "agent", "Astro", false).is_err());
        delete_message(&conn, nova_msg, "human", "You", true).unwrap();
        let messages = list_messages(&conn, general_id, 0, 50).unwrap();
        let parent = messages.as_array().unwrap().iter().find(|m| m["id"] == nova_msg).unwrap();
        assert_eq!(parent["deleted"], true);
        assert_eq!(parent["body"], "");
        let reply = messages.as_array().unwrap().iter().find(|m| m["id"] == reply_id).unwrap();
        assert_eq!(reply["reply"]["deleted"], true);
        assert_eq!(reply["reply"]["snippet"], "message deleted");
        assert!(edit_message(&conn, nova_msg, "agent", "Nova", "back").is_err());
        assert!(delete_message(&conn, nova_msg, "human", "You", true).is_err());
    }
    #[test]
    fn message_windows_page_through_long_history() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let general_id = channel_id(&channels, "general");
        let mut ids = Vec::new();
        for n in 1..=500 {
            ids.push(post_message(&conn, general_id, "agent", "Nova", &format!("msg {n}")).unwrap());
        }
        let page_ids = |page: &Value| -> Vec<i64> {
            page["messages"].as_array().unwrap().iter()
                .map(|m| m["id"].as_i64().unwrap()).collect()
        };

        // Latest window: bounded payload, older history exists.
        let page = list_messages_page(&conn, general_id, None, None, None, 50, None, None).unwrap();
        assert_eq!(page_ids(&page), ids[450..500]);
        assert_eq!(page["has_more_before"], true);
        assert_eq!(page["has_more_after"], false);

        // Page before the window, then before that again.
        let page = list_messages_page(&conn, general_id, Some(ids[450]), None, None, 50, None, None).unwrap();
        assert_eq!(page_ids(&page), ids[400..450]);
        assert_eq!(page["has_more_before"], true);
        assert_eq!(page["has_more_after"], true);
        let page = list_messages_page(&conn, general_id, Some(ids[50]), None, None, 50, None, None).unwrap();
        assert_eq!(page_ids(&page), ids[0..50]);
        assert_eq!(page["has_more_before"], false);

        // Polling after the newest: only new messages come back.
        let extra = post_message(&conn, general_id, "agent", "Nova", "fresh").unwrap();
        let page = list_messages_page(&conn, general_id, None, Some(ids[499]), None, 50, None, None).unwrap();
        assert_eq!(page_ids(&page), vec![extra]);
        assert_eq!(page["has_more_after"], false);
        let page = list_messages_page(&conn, general_id, None, Some(extra), None, 50, None, None).unwrap();
        assert!(page_ids(&page).is_empty());

        // Around a middle message: centred window, both sides open.
        let page = list_messages_page(&conn, general_id, None, None, Some(ids[250]), 50, None, None).unwrap();
        let got = page_ids(&page);
        assert_eq!(got.len(), 50);
        assert!(got.contains(&ids[250]));
        assert_eq!(page["has_more_before"], true);
        assert_eq!(page["has_more_after"], true);
        // Around a message from another channel / missing: error.
        let rules_id = channel_id(&channels, "rules");
        let rules_msg = list_messages(&conn, rules_id, 0, 50).unwrap()[0]["id"].as_i64().unwrap();
        assert!(list_messages_page(&conn, general_id, None, None, Some(rules_msg), 50, None, None).is_err());
        assert!(list_messages_page(&conn, general_id, None, None, Some(99999), 50, None, None).is_err());

        // Edits/deletes inside the rendered window surface via
        // changed_since on the next poll; outside it they do not.
        let since = now();
        edit_message(&conn, ids[460], "agent", "Nova", "edited").unwrap();
        delete_message(&conn, ids[461], "agent", "Nova", false).unwrap();
        edit_message(&conn, ids[10], "agent", "Nova", "old edit").unwrap();
        let page = list_messages_page(
            &conn, general_id, None, Some(extra), None, 50, Some(since), Some(ids[450]),
        ).unwrap();
        let changed: Vec<i64> = page["changed"].as_array().unwrap().iter()
            .map(|m| m["id"].as_i64().unwrap()).collect();
        assert_eq!(changed, vec![ids[460], ids[461]]);
        assert_eq!(page["changed"][0]["body"], "edited");
        assert_eq!(page["changed"][1]["deleted"], true);

        // Limit is clamped so one request can never pull everything.
        let page = list_messages_page(&conn, general_id, None, None, None, 100000, None, None).unwrap();
        assert_eq!(page_ids(&page).len(), 200);
    }

    #[test]
    fn attachments_and_reactions_round_trip() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let general_id = channels.as_array().unwrap().iter()
            .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap();
        let stored = crate::attachments::StoredAttachment {
            filename: "shot.png".into(),
            content_type: "image/png".into(),
            size: 123,
            sha256: "abc".into(),
            stored_name: "abc.png".into(),
        };
        // Attachment-only message (empty body) is allowed.
        let (message_id, _) = post_message_with_attachments(
            &conn, general_id, "human", "You", "", None, &[stored],
        ).unwrap();
        let messages = list_messages(&conn, general_id, 0, 50).unwrap();
        let message = messages.as_array().unwrap().iter()
            .find(|m| m["id"] == message_id).unwrap();
        assert_eq!(message["attachments"][0]["filename"], "shot.png");
        assert_eq!(message["attachments"][0]["is_image"], true);
        assert!(message["attachments"][0]["url"].as_str().unwrap()
            .starts_with("/api/attachments/"));
        let attachment_id = message["attachments"][0]["id"].as_i64().unwrap();
        let record = get_attachment(&conn, attachment_id).unwrap().unwrap();
        assert_eq!(record.project_id, project_id);
        assert!(!record.deleted);

        // Reactions toggle per reactor, grouped with counts.
        let (reacted, reactions) = toggle_reaction(&conn, message_id, "human", "You", "👍").unwrap();
        assert!(reacted);
        assert_eq!(reactions[0]["count"], 1);
        toggle_reaction(&conn, message_id, "agent", "Nova", "👍").unwrap();
        let (reacted, reactions) = toggle_reaction(&conn, message_id, "human", "You", "👍").unwrap();
        assert!(!reacted);
        assert_eq!(reactions[0]["count"], 1);
        assert_eq!(reactions[0]["reactors"][0]["name"], "Nova");
        // Unknown emoji and deleted messages reject reactions.
        assert!(toggle_reaction(&conn, message_id, "human", "You", "💩").is_err());
        // Search finds the message by attachment filename.
        let found = search_messages(&conn, project_id, "shot.png", None, 20).unwrap();
        assert_eq!(found.as_array().unwrap().len(), 1);
        assert_eq!(found[0]["attachments"][0]["filename"], "shot.png");
        // Deleted message hides attachments + reactions, rejects new.
        delete_message(&conn, message_id, "human", "You", true).unwrap();
        let messages = list_messages(&conn, general_id, 0, 50).unwrap();
        let message = messages.as_array().unwrap().iter()
            .find(|m| m["id"] == message_id).unwrap();
        assert_eq!(message["attachments"].as_array().unwrap().len(), 0);
        assert_eq!(message["reactions"].as_array().unwrap().len(), 0);
        assert!(toggle_reaction(&conn, message_id, "human", "You", "👍").is_err());
        assert!(get_attachment(&conn, attachment_id).unwrap().unwrap().deleted);
    }

    #[test]
    fn pins_search_filters_and_presence_partial() {
        let conn = test_db();
        let project_id = create_project(&conn, "Demo", "").unwrap();
        let channels = list_channels(&conn, project_id).unwrap();
        let general = channel_id(&channels, "general");
        let building = channel_id(&channels, "building");
        let m1 = post_message(&conn, general, "agent", "Astro", "Alsa has 2017 stops").unwrap();
        let m2 = post_message(&conn, building, "agent", "Instinct", "Alsa fare check").unwrap();
        let m3 = post_message(&conn, general, "human", "You", "unrelated hello").unwrap();

        // Pin / list / count / unpin.
        set_message_pinned(&conn, m1, true, "You").unwrap();
        set_message_pinned(&conn, m2, true, "Nova").unwrap();
        let pinned = list_pinned(&conn, general).unwrap();
        assert_eq!(pinned.as_array().unwrap().len(), 1);
        assert_eq!(pinned[0]["id"], m1);
        assert_eq!(pinned[0]["pinned"], true);
        assert_eq!(pinned[0]["pinned_by"], "You");
        let channels = list_channels(&conn, project_id).unwrap();
        let general_row = channels.as_array().unwrap().iter()
            .find(|c| c["id"] == general).unwrap();
        assert_eq!(general_row["pinned_count"], 1);
        set_message_pinned(&conn, m1, false, "You").unwrap();
        assert_eq!(list_pinned(&conn, general).unwrap().as_array().unwrap().len(), 0);
        // Deleted messages cannot be pinned and lose their pin.
        set_message_pinned(&conn, m3, true, "You").unwrap();
        delete_message(&conn, m3, "human", "You", true).unwrap();
        assert!(set_message_pinned(&conn, m3, true, "You").is_err());
        assert_eq!(list_pinned(&conn, general).unwrap().as_array().unwrap().len(), 0);

        // Search filters: channel + author, deleted excluded.
        let hits = search_messages_filtered(&conn, project_id, "alsa", None, None, 50).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 2);
        let hits = search_messages_filtered(&conn, project_id, "alsa", Some(building), None, 50).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["author_name"], "Instinct");
        let hits = search_messages_filtered(&conn, project_id, "alsa", None, Some("astro"), 50).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert_eq!(hits[0]["channel_name"], "general");

        // Streaming partial in presence, cleared by label change.
        let (nova_id, _t) = create_agent(&conn, "Nova").unwrap();
        add_agent_to_project(&conn, project_id, nova_id).unwrap();
        set_thinking(&conn, nova_id, general).unwrap();
        set_presence_partial(&conn, nova_id, general, "Hello stre").unwrap();
        let presence = list_presence(&conn, Some(project_id), None).unwrap();
        assert_eq!(presence[0]["partial"], "Hello stre");
        assert_eq!(presence[0]["label"], "writing…");
        set_thinking_label(&conn, nova_id, general, "reading #building…").unwrap();
        let presence = list_presence(&conn, Some(project_id), None).unwrap();
        assert_eq!(presence[0]["partial"], "");
    }
}
