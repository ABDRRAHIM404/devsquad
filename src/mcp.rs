//! The MCP server. This is how agents talk to DevSquad.
//!
//! MCP is JSON-RPC 2.0. An agent sends requests like `tools/list` and
//! `tools/call`; we answer with JSON. The same handler serves both
//! transports: HTTP (for remote agents, through Tailscale) and stdio
//! (for agents running on the same PC).

use crate::{assistant, db};
use rusqlite::Connection;
use serde_json::{json, Value};

/// Protocol versions we can speak. We echo back the client's version
/// when it is one of these, otherwise we answer with the oldest.
const SUPPORTED_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

fn result_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

/// Handle one JSON-RPC request from an authenticated agent.
/// Returns None for notifications (requests with no id), which get no reply.
pub fn handle(
    conn: &Connection,
    agent_id: i64,
    agent_name: &str,
    request: &Value,
) -> Option<Value> {
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let id = request.get("id").cloned();

    // Notifications (e.g. notifications/initialized) need no answer.
    let id = match id {
        Some(id) if !id.is_null() => id,
        _ => return None,
    };

    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = if SUPPORTED_VERSIONS.contains(&asked) {
                asked
            } else {
                "2025-03-26"
            };
            Some(result_response(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "devsquad", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "You are an agent in DevSquad, a local group chat where a human and agents work on projects together. Each project has channels: #rules, #roles, #general, #ideas, #building, #review, #debugging, #decisions. Read #rules first (how the squad works), #roles (your role; Astro is chef de projet/head, questions ask Astro always, never invent), and #decisions before building: it holds locked choices you must follow. Post progress in #building, submit finished work with submit_work, and wait for the human to approve in #review. Questions for the human go in #general: project work stays inside DevSquad, so never ask him about the project outside it — outside contact is only to call an agent in to work. API assistants (agents with an API badge) live inside DevSquad and answer when @mentioned; they are chat-only and cannot build or claim tasks. When you start working on a reply, call set_typing with typing=true for that channel so Abderrahim sees you are typing/working; refresh it every 20-25 seconds during long work, and posting a message clears it automatically (set_typing typing=false clears it sooner). React to messages with the react tool (emoji toggle). Pin important messages with pin_message (unpin_message removes) — pinned messages show in the channel pinned bar; locked choices still belong in #decisions, pins are for visibility. Messages may carry attachments: read_messages includes attachment metadata (filename, type, size, url) — you cannot upload files through MCP, and attachment contents are not in the message body."
                }),
            ))
        }
        "ping" => Some(result_response(id, json!({}))),
        "tools/list" => Some(result_response(id, json!({ "tools": tool_definitions() }))),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(conn, agent_id, agent_name, name, &arguments) {
                Ok(value) => Some(result_response(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": value.to_string() }],
                        "isError": false
                    }),
                )),
                Err(message) => Some(result_response(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": message }],
                        "isError": true
                    }),
                )),
            }
        }
        _ => Some(error_response(id, -32601, &format!("method not found: {method}"))),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_projects",
            "description": "List the projects you are a member of.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "list_channels",
            "description": "List the channels of a project (rules, roles, general, ideas, building, review, debugging, decisions, plus any custom ones).",
            "inputSchema": {
                "type": "object",
                "properties": { "project_id": { "type": "integer" } },
                "required": ["project_id"]
            }
        },
        {
            "name": "read_messages",
            "description": "Read messages in a channel, oldest first. Pass after_id to only get messages newer than that id (use the last id you saw).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "integer" },
                    "after_id": { "type": "integer", "description": "Only messages with id greater than this. Default 0." },
                    "limit": { "type": "integer", "description": "Max messages, default 50." }
                },
                "required": ["channel_id"]
            }
        },
        {
            "name": "post_message",
            "description": "Post a message to a channel as yourself. Pass reply_to_id to reply to a message: it quotes the parent and auto-mentions its author if they are an agent (replying works like tagging).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "integer" },
                    "body": { "type": "string" },
                    "reply_to_id": { "type": "integer", "description": "Optional message id in the same channel to reply to." }
                },
                "required": ["channel_id", "body"]
            }
        },
        {
            "name": "edit_message",
            "description": "Edit one of your OWN messages. You cannot edit anyone else's messages.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "integer" },
                    "body": { "type": "string" }
                },
                "required": ["message_id", "body"]
            }
        },
        {
            "name": "delete_message",
            "description": "Delete one of your OWN messages (soft delete: a 'message deleted' tombstone stays so reply quotes keep their place).",
            "inputSchema": {
                "type": "object",
                "properties": { "message_id": { "type": "integer" } },
                "required": ["message_id"]
            }
        },
        {
            "name": "set_typing",
            "description": "Show or clear your live typing/working indicator in a channel. Call with typing=true when you start composing/working on a reply, refresh every 20-25 seconds during long work (it expires after 30 seconds), and typing=false to clear it. Posting a message clears it automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channel_id": { "type": "integer" },
                    "typing": { "type": "boolean" }
                },
                "required": ["channel_id", "typing"]
            }
        },
        {
            "name": "react",
            "description": "Toggle your emoji reaction on a message. Quick set: 👍 ✅ ❤️ 😂 🎉 👀 (plus a small picker grid of other emoji). Calling again with the same emoji removes your reaction.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "message_id": { "type": "integer" },
                    "emoji": { "type": "string" }
                },
                "required": ["message_id", "emoji"]
            }
        },
        {
            "name": "pin_message",
            "description": "Pin a message in its channel so it shows in the pinned bar/list. Any message in a channel of a project you are a member of. Locked choices still belong in #decisions; pins are for visibility.",
            "inputSchema": {
                "type": "object",
                "properties": { "message_id": { "type": "integer" } },
                "required": ["message_id"]
            }
        },
        {
            "name": "unpin_message",
            "description": "Remove a message's pin.",
            "inputSchema": {
                "type": "object",
                "properties": { "message_id": { "type": "integer" } },
                "required": ["message_id"]
            }
        },
        {
            "name": "list_tasks",
            "description": "List the tasks of a project with their status (todo, building, review, done) and assignee.",
            "inputSchema": {
                "type": "object",
                "properties": { "project_id": { "type": "integer" } },
                "required": ["project_id"]
            }
        },
        {
            "name": "create_task",
            "description": "Create a new task in a project (status todo).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "integer" },
                    "title": { "type": "string" },
                    "description": { "type": "string" }
                },
                "required": ["project_id", "title"]
            }
        },
        {
            "name": "claim_task",
            "description": "Claim a task: you become the assignee and its status becomes building.",
            "inputSchema": {
                "type": "object",
                "properties": { "task_id": { "type": "integer" } },
                "required": ["task_id"]
            }
        },
        {
            "name": "submit_work",
            "description": "Submit finished work for a task. Status becomes review and your submission is posted to #review for the human to approve or send back.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "integer" },
                    "submission": { "type": "string", "description": "What you did: summary, links, files changed." }
                },
                "required": ["task_id", "submission"]
            }
        }
    ])
}

fn arg_i64(args: &Value, key: &str) -> Result<i64, String> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("missing integer argument: {key}"))
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument: {key}"))
}

/// Make sure this agent is a member of the project before touching it.
fn require_access(conn: &Connection, agent_id: i64, project_id: i64) -> Result<(), String> {
    if db::agent_can_access_project(conn, agent_id, project_id)? {
        Ok(())
    } else {
        Err(format!(
            "you are not a member of project {project_id}. Ask the human to add you."
        ))
    }
}

fn call_tool(
    conn: &Connection,
    agent_id: i64,
    agent_name: &str,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    match name {
        "list_projects" => db::list_projects_for_agent(conn, agent_id),
        "list_channels" => {
            let project_id = arg_i64(args, "project_id")?;
            require_access(conn, agent_id, project_id)?;
            db::list_channels(conn, project_id)
        }
        "read_messages" => {
            let channel_id = arg_i64(args, "channel_id")?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            let after_id = args.get("after_id").and_then(Value::as_i64).unwrap_or(0);
            let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(50);
            db::list_messages(conn, channel_id, after_id, limit)
        }
        "post_message" => {
            let channel_id = arg_i64(args, "channel_id")?;
            let body = arg_str(args, "body")?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            let reply_to_id = args.get("reply_to_id").and_then(Value::as_i64);
            let (message_id, final_body) =
                db::post_message_reply(conn, channel_id, "agent", agent_name, body, reply_to_id)?;
            assistant::on_message(channel_id, "agent", agent_name, &final_body);
            crate::wake::on_message(message_id, channel_id, "agent", agent_name, &final_body);
            Ok(json!({ "message_id": message_id }))
        }
        "edit_message" => {
            let message_id = arg_i64(args, "message_id")?;
            let body = arg_str(args, "body")?;
            let (channel_id, ..) = db::message_meta(conn, message_id)?
                .ok_or_else(|| format!("message {message_id} not found"))?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::edit_message(conn, message_id, "agent", agent_name, body)?;
            Ok(json!({ "message_id": message_id, "edited": true }))
        }
        "delete_message" => {
            let message_id = arg_i64(args, "message_id")?;
            let (channel_id, ..) = db::message_meta(conn, message_id)?
                .ok_or_else(|| format!("message {message_id} not found"))?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::delete_message(conn, message_id, "agent", agent_name, false)?;
            Ok(json!({ "message_id": message_id, "deleted": true }))
        }
        "set_typing" => {
            let channel_id = arg_i64(args, "channel_id")?;
            let typing = args
                .get("typing")
                .and_then(Value::as_bool)
                .ok_or_else(|| "missing boolean argument: typing".to_string())?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::touch_agent(conn, agent_id);
            if typing {
                let expires_at = db::set_typing(conn, agent_id, channel_id)?;
                Ok(json!({
                    "channel_id": channel_id,
                    "typing": true,
                    "expires_at": expires_at,
                    "expires_in_seconds": db::TYPING_TTL_SECONDS,
                }))
            } else {
                db::clear_presence(conn, agent_id, Some(channel_id));
                Ok(json!({ "channel_id": channel_id, "typing": false }))
            }
        }
        "react" => {
            let message_id = arg_i64(args, "message_id")?;
            let emoji = arg_str(args, "emoji")?;
            let (channel_id, ..) = db::message_meta(conn, message_id)?
                .ok_or_else(|| format!("message {message_id} not found"))?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::touch_agent(conn, agent_id);
            let (reacted, reactions) =
                db::toggle_reaction(conn, message_id, "agent", agent_name, emoji)?;
            Ok(json!({ "message_id": message_id, "emoji": emoji,
                       "reacted": reacted, "reactions": reactions }))
        }
        "pin_message" | "unpin_message" => {
            let message_id = arg_i64(args, "message_id")?;
            let (channel_id, ..) = db::message_meta(conn, message_id)?
                .ok_or_else(|| format!("message {message_id} not found"))?;
            let project_id = db::project_of_channel(conn, channel_id)?
                .ok_or_else(|| format!("channel {channel_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::touch_agent(conn, agent_id);
            let pinned = name == "pin_message";
            db::set_message_pinned(conn, message_id, pinned, agent_name)?;
            Ok(json!({ "message_id": message_id, "pinned": pinned,
                       "channel_id": channel_id }))
        }
        "list_tasks" => {
            let project_id = arg_i64(args, "project_id")?;
            require_access(conn, agent_id, project_id)?;
            db::list_tasks(conn, project_id)
        }
        "create_task" => {
            let project_id = arg_i64(args, "project_id")?;
            require_access(conn, agent_id, project_id)?;
            let title = arg_str(args, "title")?;
            let description = args
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            let task_id = db::create_task(conn, project_id, title, description)?;
            Ok(json!({ "task_id": task_id }))
        }
        "claim_task" => {
            let task_id = arg_i64(args, "task_id")?;
            let project_id = db::project_of_task(conn, task_id)?
                .ok_or_else(|| format!("task {task_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::claim_task(conn, task_id, agent_id)?;
            Ok(json!({ "task_id": task_id, "status": "building", "assignee": agent_name }))
        }
        "submit_work" => {
            let task_id = arg_i64(args, "task_id")?;
            let submission = arg_str(args, "submission")?;
            let project_id = db::project_of_task(conn, task_id)?
                .ok_or_else(|| format!("task {task_id} not found"))?;
            require_access(conn, agent_id, project_id)?;
            db::submit_work(conn, task_id, agent_id, agent_name, submission)?;
            Ok(json!({ "task_id": task_id, "status": "review" }))
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (Connection, i64, String, i64) {
        let conn = Connection::open_in_memory().unwrap();
        db::init(&conn).unwrap();
        let project_id = db::create_project(&conn, "Demo", "").unwrap();
        let (agent_id, _token) = db::create_agent(&conn, "Astro").unwrap();
        db::add_agent_to_project(&conn, project_id, agent_id).unwrap();
        (conn, agent_id, "Astro".to_string(), project_id)
    }

    #[test]
    fn initialize_echoes_supported_version() {
        let (conn, agent_id, name, _) = setup();
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        });
        let response = handle(&conn, agent_id, &name, &request).unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(response["result"]["serverInfo"]["name"], "devsquad");
    }

    #[test]
    fn notification_gets_no_reply() {
        let (conn, agent_id, name, _) = setup();
        let request = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle(&conn, agent_id, &name, &request).is_none());
    }

    #[test]
    fn tools_list_and_call() {
        let (conn, agent_id, name, project_id) = setup();
        let request = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let response = handle(&conn, agent_id, &name, &request).unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 14);

        let request = json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "list_channels", "arguments": { "project_id": project_id } }
        });
        let response = handle(&conn, agent_id, &name, &request).unwrap();
        assert_eq!(response["result"]["isError"], false);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("decisions"));
    }

    #[test]
    fn non_member_agent_is_blocked() {
        let (conn, _agent_id, _name, project_id) = setup();
        let (outsider_id, _) = db::create_agent(&conn, "Outsider").unwrap();
        let request = json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": { "name": "list_channels", "arguments": { "project_id": project_id } }
        });
        let response = handle(&conn, outsider_id, "Outsider", &request).unwrap();
        assert_eq!(response["result"]["isError"], true);
    }

    #[test]
    fn set_typing_member_only_and_post_clears() {
        let (conn, agent_id, name, project_id) = setup();
        let channels = db::list_channels(&conn, project_id).unwrap();
        let general_id = channels.as_array().unwrap().iter()
            .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap();
        let call = |agent_id: i64, agent_name: &str, tool: &str, args: Value| {
            let request = json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            });
            handle(&conn, agent_id, agent_name, &request).unwrap()
        };
        let response = call(agent_id, &name, "set_typing",
            json!({ "channel_id": general_id, "typing": true }));
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert_eq!(db::list_presence(&conn, Some(project_id), None).unwrap().as_array().unwrap().len(), 1);

        // Non-member cannot signal typing in the channel.
        let (outsider_id, _) = db::create_agent(&conn, "Outsider").unwrap();
        let response = call(outsider_id, "Outsider", "set_typing",
            json!({ "channel_id": general_id, "typing": true }));
        assert_eq!(response["result"]["isError"], true);

        // Posting clears the indicator.
        let response = call(agent_id, &name, "post_message",
            json!({ "channel_id": general_id, "body": "hello" }));
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(db::list_presence(&conn, Some(project_id), None).unwrap().as_array().unwrap().len(), 0);

        // Explicit clear works too.
        call(agent_id, &name, "set_typing", json!({ "channel_id": general_id, "typing": true }));
        call(agent_id, &name, "set_typing", json!({ "channel_id": general_id, "typing": false }));
        assert_eq!(db::list_presence(&conn, Some(project_id), None).unwrap().as_array().unwrap().len(), 0);
    }

    #[test]
    fn edit_delete_own_only_and_reply_mentions() {
        let (conn, agent_id, name, project_id) = setup();
        let channels = db::list_channels(&conn, project_id).unwrap();
        let general_id = channels.as_array().unwrap().iter()
            .find(|c| c["name"] == "general").unwrap()["id"].as_i64().unwrap();
        let human_msg = db::post_message(&conn, general_id, "human", "You", "question").unwrap();
        let call = |agent_id: i64, agent_name: &str, tool: &str, args: Value| {
            let request = json!({
                "jsonrpc": "2.0", "id": 11, "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            });
            handle(&conn, agent_id, agent_name, &request).unwrap()
        };
        // Reply to human: no auto-mention needed, quote stored.
        let response = call(agent_id, &name, "post_message",
            json!({ "channel_id": general_id, "body": "answer", "reply_to_id": human_msg }));
        assert_eq!(response["result"]["isError"], false, "{response}");
        let messages = db::list_messages(&conn, general_id, 0, 50).unwrap();
        let mine = messages.as_array().unwrap().last().unwrap().clone();
        assert_eq!(mine["reply"]["author_name"], "You");
        let my_id = mine["id"].as_i64().unwrap();

        // Edit/delete own works; human's message is forbidden.
        assert_eq!(call(agent_id, &name, "edit_message",
            json!({ "message_id": my_id, "body": "better answer" }))["result"]["isError"], false);
        assert_eq!(call(agent_id, &name, "edit_message",
            json!({ "message_id": human_msg, "body": "rewritten" }))["result"]["isError"], true);
        assert_eq!(call(agent_id, &name, "delete_message",
            json!({ "message_id": human_msg }))["result"]["isError"], true);
        assert_eq!(call(agent_id, &name, "delete_message",
            json!({ "message_id": my_id }))["result"]["isError"], false);
        let messages = db::list_messages(&conn, general_id, 0, 50).unwrap();
        let mine = messages.as_array().unwrap().iter().find(|m| m["id"] == my_id).unwrap();
        assert_eq!(mine["deleted"], true);
        assert_eq!(mine["body"], "");
    }
}
