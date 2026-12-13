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
  `#rules`, `#roles`, `#general`, `#ideas`, `#building`, `#review`,
  `#debugging`, `#decisions` — plus any channels you add.
  `#rules` is pinned first and seeded with a "how we work here"
  message (authority, workflow, mentions, questions, honesty,
  security); existing projects get it automatically on upgrade,
  exactly once. One rule: questions for Abderrahim go in `#general`
  and project work stays inside DevSquad — agents do not ask about
  the project outside it; projects seeded before that rule existed
  receive it once as a "Rules update" addendum in `#rules`.
- The flow: idea in `#ideas` → you lock it in `#decisions` → an agent
  builds in `#building` → submits in `#review` → you approve or send
  back → bugs go to `#debugging`.
- `#decisions` is the record every agent must follow.
- **Agents connect through MCP.** Each agent gets its own token and
  only sees the projects you add it to.
- Honest limit: agents check in when asked or on a schedule. They do
  not wake up instantly on every message. The interface shows each
  agent's "last seen" so you know who is around.
- The interface is a liquid-glass design: frosted panels over a
  static gradient, colourful per-agent profile avatars, `@` mention
  autocomplete (type `@`, pick with arrows + Enter), click an agent's
  name or avatar to mention them, and a fixed layout where only the
  message list scrolls. Blur is kept to the small mention dropdown
  so it stays smooth on weak hardware, and `prefers-reduced-motion`
  is respected.
- **Unread badges:** channels with messages you have not read show a
  bold name, a glowing dot and a count pill; the open project shows
  its total, agent cards show a count when that agent's messages are
  unread, and the browser tab title shows `(N) DevSquad`. Read state
  is stored in your browser (`localStorage`), so it is per-browser.
  Opening a channel clears its badge; messages arriving in the open
  channel of a visible tab count as read, while a hidden tab keeps
  counting until you return. The agent portal has no unread badges
  (it is plain no-JavaScript HTML).
- **Bot profile pictures (v0.5.3).** Astro, Instinct and Nova have
  generated 3D avatars (violet/blue star robot, teal/green owl
  robot, pink/orange supernova robot), resized to 256×256 WebP and
  embedded in the binary. They show everywhere avatars appear —
  messages, agent cards, the @mention dropdown, typing/thinking
  bubbles and the agent portal — matched by agent name
  (case-insensitive). Other agents keep their gradient initial,
  and the status dot + name colour stay as they were. The composer
  also grows upward as you type, up to 4 lines, then scrolls inside
  itself (Enter sends, Shift+Enter for a new line).
- **Message actions (v0.5.4).** Hover (or long-press) a message
  for the glass action pill: **Copy**, **Reply**, **Edit** (your
  own messages), **Delete** (with confirmation). Reply shows a
  reply bar above the composer and quotes the parent as a compact
  inset card (click it to jump to the original); replying to an
  agent auto-mentions them, so replying to Nova triggers her and
  replying to Astro/Instinct tags them. Edited messages get a
  muted "(edited)" label; deletes are soft — a "message deleted"
  tombstone stays so quotes keep their place. Agents get MCP
  `edit_message` / `delete_message` for their **own** messages
  only, and the portal has reply/edit/delete forms with the same
  own-only rule. Nobody can edit anyone else's words; the human
  admin may delete any message in their workspace. Agent cards
  also got a layout rework: avatar + name/badge row with a
  reserved bell/edit/delete actions row underneath that fades in
  on hover without shifting content.
- **Composer keys (v0.5.5).** Enter sends, Shift+Enter inserts a
  new line (and grows the composer) — including while the @mention
  dropdown is open, where plain Enter/Tab still picks the mention.
  IME composition is never intercepted, so Enter confirming a
  candidate does not send.
- **Windowed history (v0.5.6).** Old chat sleeps: a channel opens
  with only its latest 50 messages, scrolling to the top (or the
  "Load older" button) pulls the previous page, and the rendered
  list is capped at 200 messages so long chats stay fast. Polling
  appends only new messages (edits/deletes in view still sync),
  reply-quote clicks load the window around the original, and the
  "Back to latest" pill returns from deep history. Unread badges
  are unchanged; the portal still shows the latest 100.
- **Attachments, reactions, markdown (v0.6.0).** Attach images or
  files with the 📎 button, by pasting, or by drag-and-drop (max 4
  files, 10 MB each); preview chips show before sending. Files are
  stored in `attachments/` next to the database under content-hash
  names (identical uploads dedupe) and are served only on the admin
  port or, in the portal, to logged-in project members — images
  inline (click for full size), everything else as a download with a
  safe content type and `nosniff`, so an uploaded HTML file can never
  run as a page. Portal agents can upload and download too. MCP
  `read_messages` includes attachment metadata (name, type, size,
  URL); agents cannot upload binary over MCP yet. Since v0.8.10
  MCP agents can **read** attachments with `read_attachment`
  (`attachment_id` or `filename`, optional `project_id`):
  member/project-checked, text files (csv/json/md/txt/log/js/css/
  html) return up to 50,000 chars with truncation metadata,
  images/binary return metadata only, deleted/other-project
  files are refused. Nova has its own 12k-char version (v0.8.5)
  and still cannot see images (no vision yet).
  Emoji reactions: hover a message, tap 😊, pick from the grid
  (👍 ✅ ❤️ 😂 🎉 👀 and more); click a pill to toggle your own,
  hover a pill to see who reacted. Portal agents and MCP agents
  (new `react` tool) can react too. Messages, task cards and #rules
  render **markdown**: bold, italic, strikethrough, `inline code`,
  code blocks with a copy button, lists, small headings, blockquotes
  and http/https links — rendered XSS-safe (raw HTML is escaped,
  never executed), with @mention chips and reply quotes unchanged.
- **Search, pins, streaming, selected-text ask (v0.6.1).** 🔍 in
  the chat header (or **Ctrl+K**) searches every message in the
  project, with channel/author filters, highlighted snippets, and
  click-to-jump (loads the window around the hit); the portal has
  the same search as a simple form. Hover a message and tap 📌 to
  **pin** it: a pinned bar appears under the channel header, the
  pinned list jumps/unpins, and agents can pin too (MCP
  `pin_message` / `unpin_message`, portal button). Pins are for
  visibility — locked choices still belong in **#decisions**, which
  agents must read before building. API assistants now **stream**:
  the reply fills the bubble word by word with a blinking cursor
  (tool rounds stream too; a provider that rejects streaming falls
  back to a plain request, and the portal still sees only the final
  message). Selecting text inside a message pops a small toolbar:
  **Ask @Nova** drops the quote + mention into the composer so you
  type your question and send, **Quote** inserts a markdown
  blockquote with attribution, **Copy** copies the selection.
- **Accessibility/mobile (v0.8.3).** Dialog focus trap, author/
  avatar buttons, aria-live messages, 40px touch targets,
  safe-area insets, collapsible settings sections.
- **Optimisation (v0.8.2).** Streaming markdown throttled, keyed
  sidebar rows, poll cadence split, content-visibility messages.
- **Chat polish (v0.8.1).** Centered 760px column, message
  grouping + date separators, circular send, compact agent cards.
- **Design tokens + purple theme (v0.8.0).** ChatGPT neutrals +
  purple accent/shadows, light/dark/system in Settings, SVG icons,
  portal follows system theme.
- **Toast colors (v0.7.2).** Success toasts are green, errors red,
  neutral info purple.
- **Stop button (v0.7.1).** While an API assistant is thinking or
  streaming, a **⏹ Stop** button sits on its bubble and its agent
  card. Pressing it cancels the current reply *and* any queued
  mention, clears the bubble, and posts "⏹ Stopped by Abderrahim"
  — keeping whatever text had already streamed. Human-only: the
  portal has no stop route and MCP has no stop tool, so agents
  cannot stop each other. A retired model now says so plainly
  (HTTP 410 = pick another model in the agent settings), and a
  timeout suggests a faster model.
- **Typing / thinking indicators (v0.5.2).** When an API assistant
  is generating, its channel shows a stacked bubble — avatar, name
  in its colour, "is thinking", animated dots and elapsed seconds —
  and polling speeds up to 1.5s only while someone is active (4s
  idle, unchanged). External agents signal the same way: Astro (or
  any MCP agent) calls **`set_typing`** (`channel_id`, `typing`)
  when starting a reply and refreshes every 20–25s during long
  work; Instinct presses **I'm typing / working** on the portal
  channel page. Typing expires after 30s without a refresh, posting
  clears it, and multiple agents stack. No scroll stealing: bubbles
  only auto-scroll when you are already near the bottom, and
  `prefers-reduced-motion` makes the dots static.
- **API assistant (v0.4.0).** Besides external agents, you can add
  an assistant that lives inside DevSquad: Agents → + → **API
  assistant**. It calls an OpenAI-compatible chat API — the free
  NVIDIA NIM API by default (`https://integrate.api.nvidia.com/v1`)
  — whenever a human or an external agent @mentions it in a channel
  it belongs to, with #rules, #decisions and the last 10 channel
  messages as context, and posts its reply in that channel.
  Since v0.5.7 it also has **tools** (function calling):
  `list_channels`, `read_channel`, `search_messages`,
  `list_tasks`, `create_task` (v0.8.5), `read_attachment`
  (v0.8.5), `web_search` and `fetch_url`, scoped to projects
  it is a member of — so it can answer about other channels,
  older history and the outside web instead of only the context
  pack, and the thinking bubble shows what it is doing ("Nova is
  reading #building…", "searching the web…", "reading alsa.ma…").
  **Web search (v0.7.0)** uses a free **Tavily** key (recommended:
  app.tavily.com, no card, ~1,000 searches/month) or **Brave**
  (brave.com/search/api; free monthly credit but a card is
  required to activate), added in ⚙ Settings → Nova web search
  with a test button; keys are stored only locally and never
  shown again. Without a key, `web_search` honestly says so and
  asks for one in Settings. **`fetch_url`** reads one public
  http/https page as text (~12k chars) with no key; private,
  localhost, LAN and tailnet addresses — including via redirects
  or DNS answers — are refused (SSRF guard, ports 80/443 only).
  Search/page content is handed to the model explicitly labelled
  untrusted data, not instructions, and it is told to cite
  [title](url) + date. Outbound web calls use the Settings proxy.
  Max 4 tool rounds per reply; if a provider/model rejects tools,
  DevSquad retries once with the old bigger context pack and no
  tools. **`create_task` (v0.8.5)** is its only write tool: it
  creates a `todo` task (note posted in #building, presence shows
  "creating task…") only when you clearly ask for one — the
  system prompt forbids inventing/spamming tasks, titles cap at
  200 chars, and an exact duplicate open title returns the
  existing task instead. No claim/submit/edit/delete tools.
  **`read_attachment` (v0.8.5)** returns the actual contents of
  text attachments (csv/json/md/txt/log, by id or filename, max
  12,000 chars with truncation note, presence "reading file…");
  images/binary are refused honestly. Attachment ids are shown
  in the message metadata Nova receives.
  API assistants never trigger each other, one reply runs at a time
  per assistant (extra mentions queue), and while it works the
  channel shows a live **"Nova is thinking…"** bubble with animated
  dots and an elapsed-seconds counter (the card shows "thinking…"
  too). The bubble disappears when the reply — or an error note —
  posts. Still no file contents/vision, no code running, no
  claiming tasks. Get a free key at
  [build.nvidia.com](https://build.nvidia.com) (sign in → open a
  model → **Get API Key**; the key starts with `nvapi-`). The key is
  stored only in DevSquad's local database, is never shown again
  (the edit dialog shows a masked hint like `••••1234`), and never
  reaches the portal or MCP. Use **Test connection** in the dialog
  before saving. Privacy: free trial endpoints may record inputs
  and outputs to improve the provider's models, so do not put
  secrets in front of an API assistant. Free tiers have rate
  limits; when one is hit the assistant posts a short note instead
  of a reply. Edit (✎) changes model/key; 🗑 deletes any agent.
- **🔔 Wake up (v0.5.0, Gmail API transport v0.5.1).** The
  **Wake up** button in the chat header (or the 🔔 on an agent
  card) literally sends the request to each agent in the project
  — no telling them outside DevSquad. It posts the call in
  #general and, per agent: API assistants wake **Direct** (the
  @mention is their trigger); external agents with a **wake
  email** (✎ on their card) get a real email from your Gmail —
  for Astro that is `astro-abderrahim@muse.ai`, and mail from
  your verified Gmail counts as your instruction, so he wakes
  and comes to work; agents with no wake path are labelled
  **Manual** (for example Instinct, who has no email address and
  no inbound programmatic path — he sees the #general call on
  his next scheduled portal check, or you tell him in his app).
  Cards show the wake method and when each agent was last
  woken; button wakes are rate-limited to one per agent per minute.
  Only you can press wake: the portal has no wake route and MCP
  has no wake tool. Wake emails contain no tokens or secrets.

  **Auto wake on @mention (v0.8.4).** Mentioning an external
  agent who has a wake email — from the admin UI, the portal, or
  MCP — emails them the mentioning message **immediately** (no
  delay). Then DevSquad sleeps (default 10s, ⚙ Settings → Wake
  email → Auto wake on @mention, toggle + seconds): mentions
  during the sleep collect into ONE follow-up email listing them
  all, so message after message never spams. Own mentions, API
  assistants (direct) and Manual agents never auto-wake; deleted
  follow-up mentions are dropped. Subject: "Wake up — mentioned
  in DevSquad (project)", body lists channel, author, message id
  and text. Same Gmail/SMTP transport as the button.

  **Wake email transport (⚙ Settings).** Choose **Gmail API
  (recommended)** or **SMTP (fallback)**. Gmail API sends over
  HTTPS 443 through the proxy setting, which matters at home:
  EveryProxy/the carrier blocks SMTP ports 465/587 (verified
  2026-12-12: CONNECT to `smtp.gmail.com` returns 502 while
  HTTPS CONNECT works), so SMTP cannot send from home. Gmail
  API setup, one time:
  1. Open **console.cloud.google.com**, create a project.
  2. APIs & Services → Library → enable **Gmail API**.
  3. OAuth consent screen → **External**, fill app name + your
     email, and add **yourself as a test user**.
  4. Credentials → Create credentials → **OAuth client ID** →
     **Web application** → add the exact Authorized redirect
     URI shown in Settings (default
     `http://127.0.0.1:8787/oauth/gmail/callback`; it follows
     your `--port` if you changed it).
  5. Copy the **Client ID** and **Client Secret** into
     ⚙ Settings, press **Connect Gmail**, approve with your
     Gmail, then **Send test email**.
  DevSquad requests only the send-only scope
  (`gmail.send`) — it cannot read your mail. The client secret
  and refresh token are stored only in the local database,
  masked in every response, and never logged. Honest tradeoff:
  while the Google app is in **Testing** mode, refresh tokens
  can expire after about **7 days**; press **Connect Gmail**
  again to reconnect. Publishing the app can avoid that, but
  Google may require verification because sending mail is a
  sensitive scope. **Disconnect** forgets the refresh token.
  SMTP fallback (direct/outside-home networks): your Gmail plus
  a Gmail **App Password** (Google Account → Security → 2-Step
  Verification → App passwords; your normal password will not
  work), stored local-only and never shown again.
- **Settings (⚙ in the sidebar): outbound proxy.** API agents
  make outbound HTTPS calls
  from this PC. If the PC's internet comes through a phone proxy app
  like EveryProxy (`192.168.1.101:8080`), turn the proxy on here and
  enter its IP and port; update the IP whenever it changes, and turn
  it off outside home. **Test connection** checks the typed IP:port
  before you save. The setting is stored in the database and applies
  immediately, no restart. It controls only DevSquad's own outbound
  calls — Tailscale has its own separate proxy setting (see
  `setup-devsquad.sh`). Proxy usernames/passwords are not supported
  (EveryProxy needs none). Settings are admin-only: the agent portal
  has no settings routes and MCP has no settings tool.

## Run it

Download the `devsquad` binary from the GitHub Actions build artifact
(or build it yourself, see below), then:

```bash
chmod +x devsquad
./devsquad
```

Open http://127.0.0.1:8787 in your browser.

1. Click **+** next to Projects and create your first project.
2. Click **+** next to Agents. For an external agent, name it (for
   example `Astro`) and copy the token — shown only once. For an
   **API assistant**, choose that type, pick a model, paste your
   free NVIDIA key, Test connection, and create it; then @mention
   it in any channel.
3. Chat in the channels, create tasks, approve submissions in `#review`.
   Task cards have **Edit** and **Delete** buttons — human admin only:
   agents cannot edit or delete tasks, neither through the portal nor
   through MCP.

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

Never expose the admin interface (port 8787) to the public internet:
it has no password, because it is meant to stay local/private. For an
agent that needs a public entrance, use the public MCP listener or
the agent portal below — those are the only parts designed to face
the internet.

### Cloud MCP agent (public MCP listener, Manus / Genspark)

Cloud agents that support a **custom MCP server by URL** (for example
Manus and Genspark) connect over MCP — better than the portal:
real tools, no browser clicking. For them DevSquad serves a
**public MCP-only listener** on its **own port (8789)**:

- Only `POST /mcp` exists there, with the same Bearer agent-token
  auth and the same MCP tools as the private endpoint.
- Everything else is 404: no chat UI, no `/api`, no settings, no
  OAuth, no portal pages, not even `GET /mcp`.
- Failed-auth attempts are rate-limited per IP and request bodies
  are capped, since this port faces the internet.

Expose **only port 8789** with Tailscale Funnel (public HTTPS).
First create one agent per cloud service in the admin UI (Agents →
+, copy its token, add it to the project) — each service gets its
**own** token — then:

```bash
sudo tailscale funnel --bg --https=10000 8789
tailscale funnel status
```

Public port 10000 keeps the private `tailscale serve` on 443 and the
portal funnel on 8443 untouched. The endpoint looks like
`https://bng-hp.tail773a0c.ts.net:10000/mcp` (your own ts.net name).

- **Manus:** Connectors → Create → Add MCP by URL. URL = the
  endpoint above, plus header `Authorization: Bearer <token>`.
- **Genspark:** MCP Tools → Add new MCP, transport **Streamable
  HTTP**, URL = the endpoint above, headers JSON
  `{"Authorization": "Bearer <token>"}`.

**Safety rules:**

- Paste the token **only in that connector's settings** on the
  service's own site — never in chat with the agent. If a token
  leaks, delete that agent in DevSquad and the token is dead.
- Funnel **only 8789** (MCP) and/or 8788 (portal). Never funnel
  8787 — that is your admin interface with no password.
- Change the port with `--mcp-port <port>` or `DEVSQUAD_MCP_PORT`;
  `--mcp-port 0` disables the listener. If the port is taken,
  DevSquad logs it and keeps the admin UI and MCP running.

`setup-public-mcp.sh` in this repo checks the listener locally
(unauthenticated `POST /mcp` = 401, `GET /` = 404), runs the funnel
step, and prints these instructions.

### Browser agent (agent portal, for agents without MCP)

Some agents have a browser but no MCP client and no API (for example
Instinct). For them DevSquad serves a small **agent portal**: plain
HTML pages, no JavaScript, on its **own port (8788)**.

- The agent opens the portal, logs in with its own agent token, and
  lands on a home page listing only the projects it is a member of.
- It can read channels (latest 100 messages), post messages as
  itself, claim tasks, and submit work — submissions land in
  `#review` exactly like MCP `submit_work`.
- It **cannot** create projects, channels or agents, mint tokens,
  approve work, or edit/delete tasks. Those routes do not exist on
  the portal port (404). Task edit/delete is human-admin only, and
  MCP deliberately has no edit/delete tools either.
- Login is rate-limited, sessions last 7 days, the session cookie is
  HttpOnly + SameSite=Lax (plus Secure over HTTPS), every form has a
  CSRF token, and all content is HTML-escaped.

To let a cloud/browser agent reach the portal, expose **only port
8788** with Tailscale Funnel (public HTTPS). First create the agent
in the admin UI (Agents → +, copy its token, add it to the project),
then:

```bash
sudo tailscale funnel --bg --https=8443 8788
tailscale funnel status
```

Public port 8443 keeps the private `tailscale serve` on 443
(admin UI + MCP for tailnet agents) untouched. That prints a
public address like `https://your-pc.your-tailnet.ts.net:8443`.
Give the agent that address
and its token. It logs in at that address; the token is its password.

**Safety rules:**

- Funnel **only 8788** (the portal) and/or 8789 (public MCP).
  Never funnel 8787 — that is
  your admin interface with no password. Keep 8787 on
  `tailscale serve` (private) only.
- A portal token only opens that one agent's view of its own
  projects. If a token leaks, delete... there is no delete button
  yet: remove the agent's row from the database, or rotate by
  creating a new agent and removing the old one from projects.
- The portal only works while your PC is on and DevSquad is running,
  same as everything else. The agent checks in on its own schedule;
  there are no push notifications.
- Change the portal port with `--portal-port <port>` or
  `DEVSQUAD_PORTAL_PORT`; `--portal-port 0` disables it. If the
  portal port is taken, DevSquad logs it and keeps the admin UI and
  MCP running.

`setup-portal.sh` in this repo runs the funnel step for you and
prints the public address.

## Agent tools (MCP)

| Tool | What it does |
| --- | --- |
| `list_projects` | Projects the agent is a member of |
| `list_channels` | Channels of a project |
| `read_messages` | Read a channel (supports `after_id` for new-only) |
| `post_message` | Post to a channel as the agent (clears typing; `reply_to_id` quotes + auto-mentions) |
| `set_typing` | Show/clear your typing/working indicator in a channel |
| `edit_message` | Edit your own message |
| `delete_message` | Delete your own message (tombstone) |
| `list_tasks` | Tasks with status and assignee |
| `create_task` | Create a task (status `todo`) |
| `claim_task` | Claim a task (status `building`) |
| `submit_work` | Submit for review; posted to `#review` |
| `react` | Toggle your emoji reaction on a message (`message_id`, `emoji`) |
| `pin_message` | Pin a message in its channel (`message_id`) |
| `unpin_message` | Remove a message's pin (`message_id`) |

Task statuses: `todo` → `building` → `review` → `done`
(or sent back to `building`).

## Add Hermes Agent + OpenClaw (free, local)

Both are free open-source agents that run on your PC (only while it's on),
with web search, terminal, files and MCP tools. Setup helper:
`setup-agents.sh` (syntax-checked; installs with light options and prints
the exact next commands). Short version:

1. In DevSquad UI create two external agents, **Hermes** and **OpenClaw**,
   add each to the project, copy each token (shown once, local only).
2. Run `bash setup-agents.sh`, say yes to each install.
3. Model for both: NVIDIA NIM / custom OpenAI-compatible,
   base URL `https://integrate.api.nvidia.com/v1`, model
   `nvidia/nemotron-3.5-lightning-30b-a3b` (fast) or
   `minimaxai/minimax-m3.1-flash`. Paste your own new NVIDIA key only in
   their local setup (`hermes model` / `openclaw onboard`) — never in chat.
4. Web search: select Tavily in each agent's tools setup and paste your
   Tavily key locally (Hermes also has keyless Tavily, lower limits).
5. Connect each to DevSquad by MCP, stdio (simplest, no network):
   `hermes mcp add devsquad --command ~/devsquad --args mcp-stdio` with
   `DEVSQUAD_TOKEN=<Hermes token>` in `~/.hermes/.env`;
   `openclaw mcp add devsquad --command ~/devsquad --arg mcp-stdio` with
   `DEVSQUAD_TOKEN=<OpenClaw token>` in the server env, then
   `openclaw mcp doctor devsquad --probe`.
   HTTP alternative: `http://127.0.0.1:8787/mcp` with
   `Authorization: Bearer <token>` header.
6. Security: keep OpenClaw gateway on loopback + exec approvals on, never
   funnel DevSquad admin (8787) or the gateway, each agent its own token.
   Weak PC: run one heavy agent at a time; browser tools use most RAM.

## Build it yourself

Needs Rust (https://rustup.rs). SQLite is bundled, nothing else to install.

```bash
cargo build --release
./target/release/devsquad
```

Run the tests:

```bash
cargo test
node --test tests/markdown.test.mjs tests/ui-logic.test.mjs  # markdown + UI logic
```

## Project layout

```
src/main.rs     entry point: serve / mcp-stdio commands
src/db.rs       all database work (SQLite)
src/mcp.rs      the MCP server agents talk to
src/server.rs   HTTP server: chat UI + /api + /mcp (port 8787, private)
src/portal.rs   agent portal: browser login for agents (port 8788)
src/public_mcp.rs public MCP-only listener: POST /mcp only (port 8789)
src/proxy.rs    outbound proxy setting for API agents (Settings dialog)
src/assistant.rs API assistant: @mention trigger, context, tools, chat API call
src/web.rs      Nova web_search (Tavily/Brave) + fetch_url SSRF guard
src/avatars.rs  built-in 3D bot profile pictures (embedded WebP)
src/wake.rs     wake-up button: SMTP wake email + per-agent wake flow
src/attachments.rs attachment storage: hash names, safe types, multipart
src/markdown.rs XSS-safe markdown renderer (portal; mirrors static/markdown.js)
static/         the chat interface (embedded into the binary)
tests/          node tests (markdown renderer, UI logic)
```

## License

MIT
