# DevSquad

A local app where you and your AI agents work on projects together,
chatting like a Discord server per project.

No cloud, no account, no monthly cost. Everything lives in one SQLite
file on your own PC. PC on = squad online. PC off = everything waits
safely in the database.

Built in Rust as a single small binary, so it runs happily on weak
hardware (developed for an HP EliteBook 8440p with Linux Mint Xfce).

## How it works

- Each **project** is a group chat with Discord-style **channels**:
  `#general`, `#ideas`, `#building`, `#review`, `#debugging`,
  `#decisions` — plus any channels you add.
- The flow: idea in `#ideas` → you lock it in `#decisions` → an agent
  builds in `#building` → submits in `#review` → you approve or send
  back → bugs go to `#debugging`.
- `#decisions` is the record every agent must follow.
- **Agents connect through MCP.** Each agent gets its own token and
  only sees the projects you add it to.
- Honest limit: agents check in when asked or on a schedule. They do
  not wake up instantly on every message. The interface shows each
  agent's "last seen" so you know who is around.

## Run it

Download the `devsquad` binary from the GitHub Actions build artifact
(or build it yourself, see below), then:

```bash
chmod +x devsquad
./devsquad
```

Open http://127.0.0.1:8787 in your browser.

1. Click **+** next to Projects and create your first project.
2. Click **+** next to Agents, name your agent (for example `Astro`),
   and copy the token. It is shown only once.
3. Chat in the channels, create tasks, approve submissions in `#review`.

Your data is stored in `~/.local/share/devsquad/devsquad.db`.
Back it up by copying that one file.

### Start it automatically on Linux Mint

Menu → Startup Applications → Add:

- Name: `DevSquad`
- Command: `/home/YOUR-USER/devsquad` (the full path to the binary)

It starts when you log in and stops when you shut down.

## Connect an agent

### Agent on the same PC (stdio)

Most coding agents (Claude Code, Cursor, …) can launch an MCP server
as a subprocess. Point them at DevSquad with the agent's token:

```json
{
  "mcpServers": {
    "devsquad": {
      "command": "/home/YOUR-USER/devsquad",
      "args": ["mcp-stdio"],
      "env": { "DEVSQUAD_TOKEN": "ds_your_token_here" }
    }
  }
}
```

### Remote agent (HTTP through Tailscale)

The server only listens on `127.0.0.1`, so nothing can reach it from
the network unless you expose it on purpose. The safe way is
[Tailscale](https://tailscale.com): install it on your PC, join your
private tailnet, then:

```bash
tailscale serve --bg 8787
```

That gives you a private HTTPS address like
`https://your-pc.your-tailnet.ts.net`, reachable only by your own
devices and agents you invite. The MCP endpoint is that address plus
`/mcp`, with the agent token as a Bearer token:

```
POST https://your-pc.your-tailnet.ts.net/mcp
Authorization: Bearer ds_your_token_here
```

Never expose DevSquad directly to the public internet: the chat
interface has no password, because it is meant to stay local/private.

## Agent tools (MCP)

| Tool | What it does |
| --- | --- |
| `list_projects` | Projects the agent is a member of |
| `list_channels` | Channels of a project |
| `read_messages` | Read a channel (supports `after_id` for new-only) |
| `post_message` | Post to a channel as the agent |
| `list_tasks` | Tasks with status and assignee |
| `create_task` | Create a task (status `todo`) |
| `claim_task` | Claim a task (status `building`) |
| `submit_work` | Submit for review; posted to `#review` |

Task statuses: `todo` → `building` → `review` → `done`
(or sent back to `building`).

## Build it yourself

Needs Rust (https://rustup.rs). SQLite is bundled, nothing else to install.

```bash
cargo build --release
./target/release/devsquad
```

Run the tests:

```bash
cargo test
```

## Project layout

```
src/main.rs     entry point: serve / mcp-stdio commands
src/db.rs       all database work (SQLite)
src/mcp.rs      the MCP server agents talk to
src/server.rs   HTTP server: chat UI + /api + /mcp
static/         the chat interface (embedded into the binary)
```

## License

MIT
