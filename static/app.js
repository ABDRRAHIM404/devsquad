// DevSquad interface logic (liquid glass UI).
// State: which project and channel are open. The page polls the open
// channel, tasks and agents every few seconds. Chat history is
// windowed (v0.5.6): only the latest page renders, older pages load
// on scroll-up, polling appends new messages only, and the rendered
// DOM is capped — a long chat sleeps instead of slowing the page.

const state = {
  projects: [],
  channels: [],
  agents: [],
  projectId: null,
  channelId: null,
  renderedChannelId: null,
  windowOldestId: 0, // oldest rendered message id (0 = none)
  windowNewestId: 0, // newest rendered message id
  hasMoreBefore: false, // older history exists above the window
  detached: false, // window does not include the latest messages
  loadingOlder: false,
  changedSince: 0, // server time of last poll, for edit/delete sync
  tasksSignature: "",
  agentsSignature: "",
  channelsSignature: "",
  unreadByChannel: {}, // channel_id -> unread count (current project)
  unreadByAgent: {}, // agent name -> unread count (latest-author attribution)
  totalUnread: 0,
  presence: [], // live typing/thinking rows for the open project
  presenceSignature: "",
  messagesById: {}, // id -> message (rendered window only)
  replyTo: null, // message being replied to, or null
  pendingAttachments: [], // {file, previewUrl} waiting to send
};

const $ = (id) => document.getElementById(id);
// ------------------------------------------------------------- theme (v0.8.0)
// ChatGPT neutrals + purple accent; system/light/dark in Settings,
// stored in localStorage, resolved onto <html data-theme>.
const THEME_KEY = "devsquad:theme";
function resolveTheme(choice, systemDark) {
  if (choice === "light" || choice === "dark") return choice;
  return systemDark ? "dark" : "light";
}
function applyTheme() {
  const choice = localStorage.getItem(THEME_KEY) || "system";
  const dark = window.matchMedia("(prefers-color-scheme: dark)").matches;
  document.documentElement.dataset.theme = resolveTheme(choice, dark);
  const select = $("settings-theme");
  if (select) select.value = choice;
}
applyTheme();
window.matchMedia("(prefers-color-scheme: dark)")
  .addEventListener?.("change", applyTheme);
document.addEventListener("DOMContentLoaded", () => {
  applyTheme();
  $("settings-theme")?.addEventListener("change", (event) => {
    localStorage.setItem(THEME_KEY, event.target.value);
    applyTheme();
  });
});

// Inline SVG icon set (v0.8.0) replacing emoji UI icons.
const ICON_PATHS = {
  smile: '<circle cx="12" cy="12" r="9"/><path d="M8 14s1.5 2 4 2 4-2 4-2"/><path d="M9 9h.01M15 9h.01"/>',
  copy: '<rect x="9" y="9" width="12" height="12" rx="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>',
  reply: '<path d="M9 17l-5-5 5-5"/><path d="M4 12h9a7 7 0 0 1 7 7v1"/>',
  pin: '<path d="M12 17v5"/><path d="M9 3h6l1 7 3 3H5l3-3z"/>',
  edit: '<path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/>',
  trash: '<path d="M3 6h18"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/>',
  bell: '<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>',
  stop: '<rect x="6" y="6" width="12" height="12" rx="2"/>',
};
function icon(name) {
  return `<svg class="icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICON_PATHS[name] || ""}</svg>`;
}

const input = $("message-input");
const messagesBox = $("messages");

// ------------------------------------------------------------- colour profiles
// Every name hashes to one of these gradients, so an agent keeps the
// same cute profile colour in chat, the sidebar and the @mention list.
const PALETTE = [
  { gradient: "linear-gradient(135deg,#a78bfa,#6d28d9)", text: "#c4b5fd" },
  { gradient: "linear-gradient(135deg,#38bdf8,#2563eb)", text: "#7dd3fc" },
  { gradient: "linear-gradient(135deg,#34d399,#059669)", text: "#6ee7b7" },
  { gradient: "linear-gradient(135deg,#fbbf24,#f97316)", text: "#fcd34d" },
  { gradient: "linear-gradient(135deg,#f472b6,#db2777)", text: "#f9a8d4" },
  { gradient: "linear-gradient(135deg,#2dd4bf,#0d9488)", text: "#5eead4" },
  { gradient: "linear-gradient(135deg,#fb7185,#e11d48)", text: "#fda4af" },
  { gradient: "linear-gradient(135deg,#818cf8,#4f46e5)", text: "#a5b4fc" },
  { gradient: "linear-gradient(135deg,#a3e635,#65a30d)", text: "#bef264" },
  { gradient: "linear-gradient(135deg,#e879f9,#a21caf)", text: "#f0abfc" },
];
const HUMAN_PROFILE = { gradient: "linear-gradient(135deg,#fde68a,#f59e0b 55%,#ea580c)", text: "#fcd34d" };
const SYSTEM_PROFILE = { gradient: "linear-gradient(135deg,#94a3b8,#475569)", text: "#cbd5e1" };

function profileFor(name, authorType) {
  if (authorType === "human") return HUMAN_PROFILE;
  if (authorType === "system") return SYSTEM_PROFILE;
  let hash = 0;
  for (const ch of String(name)) hash = (hash * 31 + ch.codePointAt(0)) >>> 0;
  return PALETTE[hash % PALETTE.length];
}

// Built-in 3D profile pictures for the named bots (v0.5.3),
// matched case-insensitively. Everyone else keeps the gradient
// initial; the image also falls back to it if it ever fails.
const BOT_AVATARS = {
  astro: "/avatars/astro.webp",
  instinct: "/avatars/instinct.webp",
  nova: "/avatars/nova.webp",
};

function avatarHtml(name, authorType, clickable) {
  const profile = profileFor(name, authorType);
  const initial = escapeHtml([...String(name).trim()][0]?.toUpperCase() || "?");
  const attrs = clickable
    ? ` class="avatar clickable" data-mention="${escapeAttr(name)}" title="Mention @${escapeAttr(name)}"`
    : ` class="avatar"`;
  const picture = authorType === "agent"
    ? BOT_AVATARS[String(name).trim().toLowerCase()]
    : null;
  const img = picture
    ? `<img class="avatar-img" src="${picture}" alt="${escapeAttr(name)} avatar" loading="lazy" onerror="this.remove()">`
    : "";
  const tag = clickable ? "button" : "div";
  const type = clickable ? ` type="button" aria-label="Mention @${escapeAttr(name)}"` : "";
  return `<${tag}${type}${attrs} style="background:${profile.gradient}"><span>${initial}</span>${img}</${tag}>`;
}

// ------------------------------------------------------------------ helpers

async function api(path, options = {}) {
  const response = await fetch(path, {
    headers: { "Content-Type": "application/json" },
    ...options,
  });
  const data = await response.json().catch(() => ({}));
  if (!response.ok) throw new Error(data.error || `request failed: ${response.status}`);
  return data;
}

function escapeHtml(text) {
  const div = document.createElement("div");
  div.textContent = text ?? "";
  return div.innerHTML;
}
function escapeAttr(text) {
  return String(text ?? "").replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  }[c]));
}
function escapeRegExp(text) {
  return String(text).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function formatTime(epochSeconds) {
  return new Date(epochSeconds * 1000).toLocaleString([], {
    day: "numeric", month: "short", hour: "2-digit", minute: "2-digit",
  });
}

function lastSeenText(epochSeconds) {
  if (!epochSeconds) return "never seen yet";
  const minutes = Math.floor((Date.now() / 1000 - epochSeconds) / 60);
  if (minutes < 1) return "active just now";
  if (minutes < 60) return `last seen ${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `last seen ${hours} h ago`;
  return `last seen ${Math.floor(hours / 24)} d ago`;
}

function statusOf(epochSeconds) {
  if (!epochSeconds) return "offline";
  const age = Date.now() / 1000 - epochSeconds;
  if (age < 120) return "online";
  if (age < 3600) return "away";
  return "offline";
}

let toastTimer = null;
// Toast variants (v0.7.2): success = green, error = red,
// info = neutral purple. Unknown types fall back to info.
function toastVariant(type) {
  return ["success", "error", "info"].includes(type) ? type : "info";
}
function showToast(message, type = "info") {
  const variant = toastVariant(type);
  const toast = $("toast");
  const icon = variant === "success" ? "✓ " : variant === "error" ? "⚠ " : "";
  toast.textContent = icon + message;
  toast.className = `toast-${variant}`;
  toast.setAttribute("role", variant === "error" ? "alert" : "status");
  toast.setAttribute("aria-live", variant === "error" ? "assertive" : "polite");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => toast.classList.add("hidden"), 4200);
}

// ------------------------------------------------------------- unread state
// Read state lives in localStorage: channel_id -> {id, count} of the
// last message this browser has seen. The server sends each channel's
// message_count + latest_message_id in the normal poll, so unread =
// message_count - lastReadCount (clamped at 0). First run after the
// upgrade marks everything currently there as read, so badges only
// appear for genuinely new messages.
const READ_STATE_KEY = "devsquad:lastRead";
let readState = null; // null until first channels load decides
let readStateFirstRun = false;

function loadReadState() {
  if (readState) return readState;
  try {
    const raw = localStorage.getItem(READ_STATE_KEY);
    if (raw) {
      readState = JSON.parse(raw) || {};
    } else {
      readState = {};
      readStateFirstRun = true;
    }
  } catch (_) {
    readState = {};
    readStateFirstRun = true;
  }
  return readState;
}

function saveReadState() {
  try {
    localStorage.setItem(READ_STATE_KEY, JSON.stringify(readState || {}));
  } catch (_) { /* storage unavailable; badges just won't persist */ }
}

function markChannelRead(channel) {
  if (!channel) return;
  const state_ = loadReadState();
  state_[channel.id] = {
    id: channel.latest_message_id || 0,
    count: channel.message_count || 0,
  };
  saveReadState();
}

// Recompute unread counts from state.channels. The open channel in a
// visible tab is always read. Agent attribution is approximate: a
// channel's unread messages are credited to its latest author, which
// is exact for the common "agent just posted" case.
function computeUnread() {
  const seen = loadReadState();
  let changed = false;
  if (readStateFirstRun) {
    for (const channel of state.channels) {
      if (channel.name === "rules" || channel.name === "roles") continue; // badge prompts reading them
      seen[channel.id] = {
        id: channel.latest_message_id || 0,
        count: channel.message_count || 0,
      };
    }
    readStateFirstRun = false;
    changed = true;
  }
  const byChannel = {};
  const byAgent = {};
  let total = 0;
  for (const channel of state.channels) {
    if (channel.id === state.channelId && !document.hidden) {
      const entry = seen[channel.id];
      if (!entry || entry.id !== (channel.latest_message_id || 0)
          || entry.count !== (channel.message_count || 0)) {
        seen[channel.id] = {
          id: channel.latest_message_id || 0,
          count: channel.message_count || 0,
        };
        changed = true;
      }
    }
    const entry = seen[channel.id] || { id: 0, count: 0 };
    let unread = Math.max(0, (channel.message_count || 0) - entry.count);
    if ((channel.latest_message_id || 0) <= entry.id) unread = 0;
    byChannel[channel.id] = unread;
    total += unread;
    if (unread > 0 && channel.latest_author_type === "agent"
        && channel.latest_author_name) {
      byAgent[channel.latest_author_name] =
        (byAgent[channel.latest_author_name] || 0) + unread;
    }
  }
  if (changed) saveReadState();
  state.unreadByChannel = byChannel;
  state.unreadByAgent = byAgent;
  state.totalUnread = total;
  document.title = total > 0 ? `(${total > 99 ? "99+" : total}) DevSquad` : "DevSquad";
}

function unreadBadgeHtml(count) {
  if (!count) return "";
  const label = count > 99 ? "99+" : String(count);
  return `<span class="unread-dot" aria-hidden="true"></span>`
    + `<span class="unread-badge" aria-label="${count} unread">${label}</span>`;
}

// ------------------------------------------------------------- glass modal
// Small promise-based replacement for prompt(): resolves to an object
// of field values, or null when cancelled.
let modalResolve = null;

function askForm(title, fields, submitLabel = "Create", options = {}) {
  return new Promise((resolve) => {
    modalResolve = resolve;
    $("modal-title").textContent = title;
    const submit = $("modal-submit");
    submit.textContent = submitLabel;
    submit.classList.toggle("danger", !!options.danger);
    const box = $("modal-fields");
    box.innerHTML = "";
    if (options.note) {
      const note = document.createElement("p");
      note.className = "modal-note";
      note.textContent = options.note;
      box.appendChild(note);
    }
    for (const field of fields) {
      const wrap = document.createElement("div");
      wrap.className = "modal-field";
      const label = document.createElement("label");
      label.textContent = field.label;
      label.htmlFor = `modal-${field.name}`;
      const control = document.createElement(field.textarea ? "textarea" : "input");
      control.id = `modal-${field.name}`;
      control.name = field.name;
      control.placeholder = field.placeholder || "";
      control.required = !!field.required;
      control.value = field.value || "";
      if (field.maxLength) control.maxLength = field.maxLength;
      if (field.textarea) control.rows = 3;
      wrap.append(label, control);
      box.appendChild(wrap);
    }
    $("modal").classList.remove("hidden");
    const first = box.querySelector("input, textarea");
    if (first) {
      first.focus();
      // Prefilled edit forms: caret at the end, ready to tweak.
      first.setSelectionRange?.(first.value.length, first.value.length);
    } else {
      submit.focus();
    }
  });
}

function closeModal(value) {
  $("modal").classList.add("hidden");
  if (modalResolve) modalResolve(value);
  modalResolve = null;
}
$("modal-form").onsubmit = (event) => {
  event.preventDefault();
  const values = {};
  for (const control of $("modal-fields").querySelectorAll("input, textarea")) {
    values[control.name] = control.value.trim();
  }
  closeModal(values);
};
$("modal-cancel").onclick = () => closeModal(null);
$("modal").addEventListener("mousedown", (event) => {
  if (event.target === $("modal")) closeModal(null);
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !$("modal").classList.contains("hidden")) closeModal(null);
});

// ------------------------------------------------------------- settings
// Outbound proxy + wake email transport. Gmail API (HTTPS 443) is
// recommended because EveryProxy/carrier blocks SMTP ports at
// home; SMTP remains a fallback. The dialog is outside every
// polled list, so polling never touches it while it is open.
function proxyMode() {
  return document.querySelector('input[name="proxy-mode"]:checked')?.value || "direct";
}

function syncProxyModeFields() {
  const direct = proxyMode() === "direct";
  for (const id of ["settings-proxy-host", "settings-proxy-port"]) {
    $(id).disabled = direct;
  }
  $("settings-proxy-fields").style.opacity = direct ? "0.45" : "";
  $("settings-test").textContent = direct ? "Test direct connection" : "Test proxy";
}

function settingsValues() {
  return {
    mode: proxyMode(),
    enabled: proxyMode() === "proxy",
    host: $("settings-proxy-host").value.trim(),
    port: Number($("settings-proxy-port").value) || 8080,
  };
}

function autoWakeValues() {
  return {
    enabled: $("settings-auto-wake-enabled").checked,
    debounce_seconds: Math.min(300, Math.max(0,
      Number($("settings-auto-wake-debounce").value) || 0)),
  };
}

function wakeTransport() {
  return document.querySelector('input[name="wake-transport"]:checked')?.value || "gmail_api";
}

function gmailValues() {
  return {
    client_id: $("settings-gmail-client-id").value.trim(),
    client_secret: $("settings-gmail-client-secret").value.trim(),
    from: $("settings-gmail-from").value.trim(),
  };
}

function smtpValues() {
  return {
    host: $("settings-smtp-host").value.trim() || "smtp.gmail.com",
    port: Number($("settings-smtp-port").value) || 587,
    username: $("settings-smtp-username").value.trim(),
    password: $("settings-smtp-password").value.trim(),
    from: "",
  };
}

function webSearchProvider() {
  return document.querySelector('input[name="web-search-provider"]:checked')?.value || "tavily";
}

let savedWebSearch = {};
function webSearchValues(clearKey = false) {
  return {
    provider: webSearchProvider(),
    api_key: $("settings-web-key").value.trim(),
    clear_key: clearKey,
  };
}

function syncWebSearchFields() {
  const provider = webSearchProvider();
  const tavily = provider === "tavily";
  $("settings-web-tavily-steps").classList.toggle("hidden", !tavily);
  $("settings-web-brave-steps").classList.toggle("hidden", tavily);
  const hasKey = tavily ? savedWebSearch.has_tavily_key : savedWebSearch.has_brave_key;
  $("settings-web-key").placeholder = hasKey
    ? "Saved key — leave blank to keep it"
    : tavily ? "tvly-…" : "Brave API key";
  const status = $("settings-web-status");
  status.classList.toggle("connected", !!hasKey);
  status.textContent = hasKey
    ? `✅ ${tavily ? "Tavily" : "Brave"} key saved — Nova can search the web`
    : "No key saved — Nova can read pages but not search";
  $("settings-web-clear").classList.toggle("hidden", !hasKey);
}

function showWebResult(text, ok) {
  const box = $("settings-web-result");
  box.textContent = text;
  box.classList.remove("hidden");
  box.classList.toggle("bad", !ok);
}

function showSmtpResult(text, ok) {
  const box = $("settings-smtp-result");
  box.textContent = text;
  box.classList.remove("hidden");
  box.classList.toggle("bad", !ok);
}

function showSettingsResult(text, ok) {
  const box = $("settings-test-result");
  box.textContent = text;
  box.classList.remove("hidden");
  box.classList.toggle("bad", !ok);
}

function syncWakeTransportFields() {
  const gmail = wakeTransport() === "gmail_api";
  $("settings-gmail-fields").classList.toggle("hidden", !gmail);
  $("settings-smtp-fields").classList.toggle("hidden", gmail);
}

function renderGmailStatus(gmail = {}) {
  const status = $("settings-gmail-status");
  const connected = !!gmail.connected;
  status.classList.toggle("connected", connected);
  status.textContent = connected
    ? `✅ Connected${gmail.connected_email ? ` as ${gmail.connected_email}` : ""} — wake email ready`
    : "Not connected — add Client ID/Secret and press Connect Gmail";
  $("settings-gmail-disconnect").classList.toggle("hidden", !connected);
  $("settings-gmail-connect").textContent = connected ? "Reconnect Gmail" : "Connect Gmail";
}

function fillSettings(settings) {
  const mode = settings.proxy.mode || (settings.proxy.enabled ? "proxy" : "direct");
  for (const radio of document.querySelectorAll('input[name="proxy-mode"]')) {
    radio.checked = radio.value === mode;
  }
  $("settings-proxy-host").value = settings.proxy.host || "";
  $("settings-proxy-port").value = settings.proxy.port || 8080;
  syncProxyModeFields();
  const autoWake = settings.auto_wake || {};
  $("settings-auto-wake-enabled").checked = autoWake.enabled !== false;
  $("settings-auto-wake-debounce").value = autoWake.debounce_seconds ?? 10;
  const transport = settings.wake_transport || "gmail_api";
  for (const radio of document.querySelectorAll('input[name="wake-transport"]')) {
    radio.checked = radio.value === transport;
  }
  syncWakeTransportFields();
  const gmail = settings.gmail || {};
  $("settings-gmail-client-id").value = gmail.client_id || "";
  $("settings-gmail-client-secret").value = "";
  $("settings-gmail-client-secret").placeholder = gmail.has_client_secret
    ? "Saved client secret — leave blank to keep it"
    : "Client secret";
  $("settings-gmail-from").value = gmail.from || gmail.connected_email || "";
  if (gmail.redirect_uri) $("settings-gmail-redirect").value = gmail.redirect_uri;
  renderGmailStatus(gmail);
  const smtp = settings.smtp || {};
  $("settings-smtp-host").value = smtp.host || "smtp.gmail.com";
  $("settings-smtp-port").value = smtp.port || 587;
  $("settings-smtp-username").value = smtp.username || "";
  $("settings-smtp-password").value = "";
  $("settings-smtp-password").placeholder = smtp.has_password
    ? "Saved app password — leave blank to keep it"
    : "16-letter app password";
  savedWebSearch = settings.web_search || {};
  for (const radio of document.querySelectorAll('input[name="web-search-provider"]')) {
    radio.checked = radio.value === (savedWebSearch.provider || "tavily");
  }
  $("settings-web-key").value = "";
  syncWebSearchFields();
}

function closeSettings() {
  $("settings-dialog").classList.add("hidden");
  $("settings-smtp-password").value = ""; // never keep secrets in the DOM
  $("settings-gmail-client-secret").value = "";
  $("settings-web-key").value = "";
}

for (const radio of document.querySelectorAll('input[name="wake-transport"]')) {
  radio.onchange = syncWakeTransportFields;
}
for (const radio of document.querySelectorAll('input[name="proxy-mode"]')) {
  radio.onchange = syncProxyModeFields;
}
for (const radio of document.querySelectorAll('input[name="web-search-provider"]')) {
  radio.onchange = syncWebSearchFields;
}

$("open-settings").onclick = async () => {
  $("settings-test-result").classList.add("hidden");
  $("settings-smtp-result").classList.add("hidden");
  $("settings-web-result").classList.add("hidden");
  try {
    fillSettings(await api("/api/settings"));
  } catch (error) {
    showToast(`Could not load settings: ${error.message}`, "error");
    return;
  }
  $("settings-tailscale-result").classList.add("hidden");
  $("settings-dialog").classList.remove("hidden");
  checkTailscale();
  if (proxyMode() === "proxy") $("settings-proxy-host").focus();
};

$("settings-cancel").onclick = closeSettings;
$("settings-dialog").addEventListener("mousedown", (event) => {
  if (event.target === $("settings-dialog")) closeSettings();
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !$("settings-dialog").classList.contains("hidden")) {
    closeSettings();
  }
});

// Tailscale status + start (v0.8.15). Fixed commands server-side;
// this only displays the honest result, including a login link
// when Tailscale needs the owner to approve.
function renderTailscaleStatus(status) {
  const box = $("settings-tailscale-status");
  if (!status) {
    box.textContent = "Not checked yet";
    box.classList.remove("connected");
    return;
  }
  const parts = [status.running ? "✅" : "⚠️", status.message || status.state];
  if (status.dns_name) parts.push(status.dns_name);
  if (status.funnel_ports && status.funnel_ports.length) {
    parts.push(`funnel ports ${status.funnel_ports.join(", ")}`);
  }
  if (status.proxy_mode) parts.push(`proxy: ${status.proxy_mode}`);
  if (status.proxy_warning) parts.push(`⚠️ ${status.proxy_warning}`);
  box.textContent = parts.join(" · ");
  box.classList.toggle("connected", !!status.running);
}

function showTailscaleResult(result) {
  const box = $("settings-tailscale-result");
  box.textContent = "";
  const line = document.createElement("div");
  line.textContent = `${result.ok ? "✅" : "❌"} ${result.message}`;
  box.appendChild(line);
  if (result.login_url) {
    const link = document.createElement("a");
    link.href = result.login_url;
    link.target = "_blank";
    link.rel = "noopener";
    link.textContent = "Open Tailscale login";
    box.appendChild(link);
  }
  if (result.detail) {
    const detail = document.createElement("pre");
    detail.textContent = result.detail;
    box.appendChild(detail);
  }
  box.classList.remove("hidden");
  box.classList.toggle("bad", !result.ok);
}

async function checkTailscale() {
  const button = $("settings-tailscale-check");
  button.disabled = true;
  try {
    renderTailscaleStatus(await api("/api/settings/tailscale"));
  } catch (error) {
    renderTailscaleStatus({ running: false, message: `Could not check: ${error.message}` });
  } finally {
    button.disabled = false;
  }
}

$("settings-tailscale-check").onclick = checkTailscale;

$("settings-tailscale-start").onclick = async () => {
  const button = $("settings-tailscale-start");
  button.disabled = true;
  button.textContent = "Starting…";
  try {
    const result = await api("/api/settings/tailscale/start", {
      method: "POST",
      body: JSON.stringify({}),
    });
    showTailscaleResult(result);
    renderTailscaleStatus(result.status);
  } catch (error) {
    showTailscaleResult({ ok: false, message: error.message, detail: "" });
  } finally {
    button.disabled = false;
    button.textContent = "Start Tailscale";
  }
};

$("settings-test").onclick = async () => {
  const button = $("settings-test");
  button.disabled = true;
  showSettingsResult("Testing…", true);
  try {
    const result = await api("/api/settings/proxy/test", {
      method: "POST",
      body: JSON.stringify(settingsValues()),
    });
    showSettingsResult(
      result.reachable ? `✅ ${result.message}` : `❌ ${result.message}`,
      result.reachable,
    );
  } catch (error) {
    showSettingsResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("settings-gmail-connect").onclick = async () => {
  const button = $("settings-gmail-connect");
  button.disabled = true;
  showSmtpResult("Opening Google sign-in…", true);
  try {
    const result = await api("/api/settings/gmail/connect", {
      method: "POST",
      body: JSON.stringify({ gmail: gmailValues(), proxy: settingsValues() }),
    });
    $("settings-gmail-client-secret").value = "";
    window.open(result.auth_url, "_blank", "noopener");
    showSmtpResult(
      "Approve in the Google tab, then reopen Settings here to see Connected and send a test email.",
      true,
    );
  } catch (error) {
    showSmtpResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("settings-gmail-disconnect").onclick = async () => {
  const button = $("settings-gmail-disconnect");
  button.disabled = true;
  try {
    fillSettings(await api("/api/settings/gmail/disconnect", {
      method: "POST",
      body: JSON.stringify({}),
    }));
    showSmtpResult("Gmail disconnected. Wake email will not send until you reconnect.", true);
  } catch (error) {
    showSmtpResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("settings-smtp-test").onclick = async () => {
  const button = $("settings-smtp-test");
  button.disabled = true;
  showSmtpResult("Sending…", true);
  try {
    const result = await api("/api/settings/wake/test", {
      method: "POST",
      body: JSON.stringify({
        wake_transport: wakeTransport(),
        auto_wake: autoWakeValues(),
        gmail: gmailValues(),
        smtp: smtpValues(),
        proxy: settingsValues(),
        to: $("settings-smtp-test-to").value.trim(),
      }),
    });
    showSmtpResult(result.message, result.ok);
  } catch (error) {
    showSmtpResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("settings-web-test").onclick = async () => {
  const button = $("settings-web-test");
  button.disabled = true;
  showWebResult("Searching… (uses 1 free credit)", true);
  try {
    const result = await api("/api/settings/web-search/test", {
      method: "POST",
      body: JSON.stringify({ web_search: webSearchValues(), proxy: settingsValues() }),
    });
    showWebResult(result.message, result.ok);
  } catch (error) {
    showWebResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("settings-web-clear").onclick = async () => {
  const button = $("settings-web-clear");
  button.disabled = true;
  try {
    fillSettings(await api("/api/settings", {
      method: "PUT",
      body: JSON.stringify({
        proxy: settingsValues(),
        web_search: webSearchValues(true),
      }),
    }));
    showWebResult("Saved key forgotten. Nova can still read pages with fetch_url.", true);
  } catch (error) {
    showWebResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("settings-form").onsubmit = async (event) => {
  event.preventDefault();
  const button = $("settings-save");
  button.disabled = true;
  try {
    const settings = await api("/api/settings", {
      method: "PUT",
      body: JSON.stringify({
        proxy: settingsValues(),
        wake_transport: wakeTransport(),
        gmail: gmailValues(),
        smtp: smtpValues(),
        web_search: webSearchValues(),
      }),
    });
    closeSettings();
    const ready = settings.wake_transport === "gmail_api"
      ? settings.gmail?.connected
      : settings.smtp?.configured;
    showToast(ready
      ? "Settings saved — wake email ready 🔔"
      : settings.proxy.mode === "proxy" || settings.proxy.enabled
        ? `Settings saved — using proxy ${settings.proxy_url}`
        : "Settings saved — no proxy, direct connection", "success");
  } catch (error) {
    showSettingsResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

// ------------------------------------------------------------------ projects

function renderProjects() {
  const list = $("project-list");
  if (state.projects.length === 0) {
    list.innerHTML = '<div class="empty-note">No projects yet.<br>Click + to create one.</div>';
    return;
  }
  list.querySelector(".empty-note")?.remove();
  const existing = new Map([...list.querySelectorAll("button[data-project-id]")]
    .map((b) => [Number(b.dataset.projectId), b]));
  const seen = new Set();
  for (const project of state.projects) {
    seen.add(project.id);
    const unread = project.id === state.projectId ? state.totalUnread : 0;
    const html = `<span class="row-name">${escapeHtml(project.name)}</span>`
      + unreadBadgeHtml(unread);
    let button = existing.get(project.id);
    if (!button) {
      button = document.createElement("button");
      button.dataset.projectId = project.id;
      button.onclick = () => openProject(project.id);
    }
    if (button.innerHTML !== html) button.innerHTML = html;
    button.title = project.description || project.name;
    button.className = (project.id === state.projectId ? "active" : "")
      + (unread > 0 ? " unread" : "");
    list.appendChild(button);
  }
  for (const [id, button] of existing) if (!seen.has(id)) button.remove();
}

async function loadProjects() {
  state.projects = await api("/api/projects");
  renderProjects();
}

async function openProject(projectId) {
  state.projectId = projectId;
  state.channelId = null;
  state.tasksSignature = "";
  state.agentsSignature = "";
  state.channelsSignature = "";
  state.presence = [];
  state.presenceSignature = "";
  renderPresence();
  renderProjects();
  // Agents first, so message mentions can be coloured right away.
  await Promise.all([loadAgents(), loadTasks()]);
  await loadChannels();
  $("sidebar").classList.remove("open");
}

$("new-project").onclick = async () => {
  const values = await askForm("New project", [
    { name: "name", label: "Project name", required: true, placeholder: "movocco" },
    { name: "description", label: "Short description (optional)", textarea: true },
  ]);
  if (!values?.name) return;
  try {
    const created = await api("/api/projects", {
      method: "POST",
      body: JSON.stringify(values),
    });
    await loadProjects();
    await openProject(created.id);
  } catch (error) { showToast(error.message, "error"); }
};

// ------------------------------------------------------------------ channels

function renderChannels() {
  // Keyed row reuse (v0.8.2): update rows in place, no full rebuild.
  const list = $("channel-list");
  const existing = new Map([...list.querySelectorAll("button[data-channel-id]")]
    .map((b) => [Number(b.dataset.channelId), b]));
  const seen = new Set();
  for (const channel of state.channels) {
    seen.add(channel.id);
    const unread = state.unreadByChannel[channel.id] || 0;
    const isRules = channel.name === "rules";
    const isRoles = channel.name === "roles";
    const html = (isRules
        ? `<span class="hash rules-icon" aria-hidden="true">📜</span>`
        : isRoles
          ? `<span class="hash rules-icon" aria-hidden="true">👥</span>`
          : `<span class="hash">#</span>`)
      + `<span class="row-name">${escapeHtml(channel.name)}</span>`
      + unreadBadgeHtml(unread);
    let button = existing.get(channel.id);
    if (!button) {
      button = document.createElement("button");
      button.dataset.channelId = channel.id;
      button.onclick = () => openChannel(channel.id);
    }
    if (button.innerHTML !== html) button.innerHTML = html;
    button.title = (channel.purpose || channel.name)
      + (unread > 0 ? ` — ${unread} unread` : "");
    button.className = (channel.id === state.channelId ? "active" : "")
      + (unread > 0 ? " unread" : "")
      + ((isRules || isRoles) ? " rules-channel" : "");
    list.appendChild(button); // moves into order, keeps node identity
  }
  for (const [id, button] of existing) if (!seen.has(id)) button.remove();
}

// Fetch channels (with message stats) and update unread badges.
// Signature-checked: no DOM writes when counts/latest are unchanged.
async function refreshChannels() {
  if (!state.projectId) return;
  const projectId = state.projectId;
  const channels = await api(`/api/projects/${projectId}/channels`);
  if (projectId !== state.projectId) return; // switched meanwhile
  const signature = JSON.stringify(channels.map((c) => [
    c.id, c.name, c.purpose, c.message_count, c.latest_message_id,
    c.latest_author_name, c.latest_author_type, c.pinned_count,
  ])) + `|open:${state.channelId}|hidden:${document.hidden}`;
  if (signature === state.channelsSignature) return;
  state.channelsSignature = signature;
  state.channels = channels;
  const agentUnreadBefore = JSON.stringify(state.unreadByAgent);
  computeUnread();
  renderChannels();
  renderProjects();
  updatePinnedBar();
  if (JSON.stringify(state.unreadByAgent) !== agentUnreadBefore) {
    state.agentsSignature = ""; // force agent cards to show/hide dots
    renderAgents();
  }
}

async function loadChannels() {
  if (!state.projectId) return;
  await refreshChannels();
  if (!state.channelId && state.channels.length > 0) {
    const general = state.channels.find((c) => c.name === "general") || state.channels[0];
    await openChannel(general.id);
  }
}

async function openChannel(channelId) {
  state.channelId = channelId;
  setReplyTo(null);
  const channel = state.channels.find((c) => c.id === channelId);
  if (channel) {
    $("chat-title").textContent = `#${channel.name}`;
    $("chat-purpose").textContent = channel.purpose || "";
    input.placeholder = `Message #${channel.name}…`;
  }
  input.disabled = false;
  $("message-form").querySelector("button[type=submit]").disabled = false;
  $("attach-button").disabled = false;
  closeMentionDropdown();
  updatePinnedBar();
  await Promise.all([loadMessages(true), loadPresence().catch(() => {})]);
  renderPresence();
  // Opening a channel reads it: clear its badge (and agent dots).
  markChannelRead(state.channels.find((c) => c.id === channelId));
  const agentUnreadBefore = JSON.stringify(state.unreadByAgent);
  computeUnread();
  renderChannels();
  renderProjects();
  if (JSON.stringify(state.unreadByAgent) !== agentUnreadBefore) {
    state.agentsSignature = "";
    renderAgents();
  }
  $("sidebar").classList.remove("open");
  input.focus();
}

$("new-channel").onclick = async () => {
  if (!state.projectId) return showToast("Create or pick a project first.", "error");
  const values = await askForm("New channel", [
    { name: "name", label: "Channel name (one word)", required: true, placeholder: "announcements" },
    { name: "purpose", label: "What is this channel for? (optional)" },
  ]);
  if (!values?.name) return;
  try {
    const created = await api(`/api/projects/${state.projectId}/channels`, {
      method: "POST",
      body: JSON.stringify(values),
    });
    await refreshChannels();
    await openChannel(created.id);
  } catch (error) { showToast(error.message, "error"); }
};

// ------------------------------------------------------------------ messages

// Markdown (v0.6.0, static/markdown.js): XSS-safe renderer with
// @Agent mention chips in each agent's colour.
function renderBody(body) {
  return renderMarkdown(body, {
    mentionNames: state.agents.map((a) => a.name),
    mentionHtml: (name, matched) => {
      const profile = profileFor(name, "agent");
      return `<span class="mention-chip" style="--chip:${profile.text}">@${matched}</span>`;
    },
  });
}

function humanSize(size) {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MB`;
}

function attachmentsHtml(message) {
  const list = message.attachments || [];
  if (message.deleted || list.length === 0) return "";
  const items = list.map((attachment) => {
    if (attachment.is_image) {
      return `<a class="attach-img-link" href="${escapeAttr(attachment.url)}" target="_blank" rel="noopener">
        <img class="attach-img" src="${escapeAttr(attachment.url)}" alt="${escapeAttr(attachment.filename)}" loading="lazy"></a>`;
    }
    return `<a class="attach-chip" href="${escapeAttr(attachment.url)}" download>
      <span aria-hidden="true">📎</span>
      <span class="attach-name">${escapeHtml(attachment.filename)}</span>
      <span class="attach-size">${humanSize(attachment.size)}</span></a>`;
  }).join("");
  return `<div class="attachments">${items}</div>`;
}

const QUICK_REACTIONS = ["👍", "✅", "❤️", "😂", "🎉", "👀"];
const REACTION_PICKER = [
  "👍", "✅", "❤️", "😂", "🎉", "👀",
  "🔥", "🚀", "💡", "🙏", "👏", "💯",
  "🤔", "😮", "😢", "😡", "👎", "❌",
  "⭐", "📌", "🛠️", "📸", "🧪", "🌙",
];

function reactionsHtml(message) {
  const list = message.reactions || [];
  if (message.deleted || list.length === 0) return "";
  const pills = list.map((group) => {
    const mine = (group.reactors || []).some(
      (r) => r.type === "human" && r.name === "You");
    const who = (group.reactors || []).map((r) => r.name).join(", ");
    return `<button type="button" class="reaction-pill${mine ? " mine" : ""}"
      data-reaction="${escapeAttr(group.emoji)}" title="${escapeAttr(who)}">${group.emoji} ${group.count}</button>`;
  }).join("");
  return `<div class="reactions">${pills}</div>`;
}

async function toggleReaction(message, emoji) {
  try {
    const result = await api(`/api/messages/${message.id}/reactions`, {
      method: "POST",
      body: JSON.stringify({ emoji }),
    });
    message.reactions = result.reactions || [];
    messagesBox.querySelector(`[data-message-id="${message.id}"]`)
      ?.replaceWith(messageNode(message, false));
  } catch (error) { showToast(error.message, "error"); }
}

function closeReactionPicker() {
  messagesBox.querySelectorAll(".reaction-picker").forEach((node) => node.remove());
}

function openReactionPicker(message, node) {
  const already = node.querySelector(".reaction-picker");
  closeReactionPicker();
  if (already) return;
  const picker = document.createElement("div");
  picker.className = "reaction-picker";
  picker.setAttribute("role", "menu");
  picker.setAttribute("aria-label", "Pick a reaction");
  for (const emoji of REACTION_PICKER) {
    const button = document.createElement("button");
    button.type = "button";
    button.textContent = emoji;
    button.title = `React ${emoji}`;
    button.onclick = (event) => {
      event.stopPropagation();
      closeReactionPicker();
      toggleReaction(message, emoji);
    };
    picker.appendChild(button);
  }
  node.appendChild(picker);
  // Edge-clamp: keep the picker inside the chat column (v0.8.1).
  const box = messagesBox.getBoundingClientRect();
  const rect = picker.getBoundingClientRect();
  if (rect.right > box.right - 8) picker.style.left = "auto", picker.style.right = "8px";
  if (rect.left < box.left + 8) picker.style.left = "8px", picker.style.right = "auto";
  if (rect.top < box.top + 8) picker.style.bottom = "auto", picker.style.top = "calc(100% + 4px)";
}


// Consecutive grouping + date separators (v0.8.1)
function sameDay(a, b) {
  const x = new Date(a * 1000), y = new Date(b * 1000);
  return x.getFullYear() === y.getFullYear() && x.getMonth() === y.getMonth()
    && x.getDate() === y.getDate();
}
function isGrouped(prev, message) {
  return !!prev && prev.author_name === message.author_name
    && prev.author_type === message.author_type
    && sameDay(prev.created_at, message.created_at)
    && message.created_at - prev.created_at <= 300
    && !message.reply;
}
function dateLabel(epochSeconds, now = Date.now() / 1000) {
  if (sameDay(epochSeconds, now)) return "Today";
  if (sameDay(epochSeconds, now - 86400)) return "Yesterday";
  return new Date(epochSeconds * 1000)
    .toLocaleDateString([], { day: "numeric", month: "short", year: "numeric" });
}
function decorateMessages() {
  messagesBox.querySelectorAll(".date-separator").forEach((n) => n.remove());
  let prev = null;
  for (const node of messagesBox.querySelectorAll(".message")) {
    const message = state.messagesById[node.dataset.messageId];
    if (!message) continue;
    if (!prev || !sameDay(prev.created_at, message.created_at)) {
      const sep = document.createElement("div");
      sep.className = "date-separator";
      sep.textContent = dateLabel(message.created_at);
      node.before(sep);
    }
    node.classList.toggle("grouped", isGrouped(prev, message));
    prev = message;
  }
}

function messageNode(message, animate) {
  const mine = message.author_type === "human";
  const clickable = message.author_type === "agent";
  const profile = profileFor(message.author_name, message.author_type);
  const div = document.createElement("div");
  div.className = "message" + (mine ? " mine" : "") + (animate ? " enter" : "")
    + (message.deleted ? " deleted" : "");
  div.dataset.messageId = message.id;
  const quote = message.reply
    ? `<button type="button" class="reply-quote" data-quote-target="${message.reply.id}"
         style="border-left-color:${profileFor(message.reply.author_name, message.reply.author_type).text}"
         title="Jump to the original message">
         <span class="reply-quote-author" style="color:${profileFor(message.reply.author_name, message.reply.author_type).text}">${escapeHtml(message.reply.author_name || "")}</span>
         <span class="reply-quote-snippet">${escapeHtml(message.reply.snippet || "")}</span>
       </button>`
    : "";
  const edited = message.edited_at && !message.deleted
    ? `<span class="edited-label">(edited)</span>` : "";
  const pinnedMark = message.pinned
    ? `<span class="pinned-mark" title="Pinned${message.pinned_by ? ` by ${escapeAttr(message.pinned_by)}` : ""}">${icon("pin")}</span>` : "";
  const bodyHtml = message.deleted
    ? `<span class="deleted-text">message deleted</span>`
    : renderBody(message.body);
  // Hover action pill (copy / reply / edit / delete), like Muse
  // chat. Edit only own human messages; delete any (human admin).
  const actions = message.deleted ? "" : `
    <div class="message-actions" role="group" aria-label="Message actions">
      <button type="button" data-action="react" title="Add reaction" aria-label="Add reaction">${icon("smile")}</button>
      <button type="button" data-action="copy" title="Copy message" aria-label="Copy message">${icon("copy")}</button>
      <button type="button" data-action="reply" title="Reply" aria-label="Reply">${icon("reply")}</button>
      <button type="button" data-action="pin" title="${message.pinned ? "Unpin message" : "Pin message"}" aria-label="${message.pinned ? "Unpin message" : "Pin message"}">${icon("pin")}</button>
      ${mine ? `<button type="button" data-action="edit" title="Edit message" aria-label="Edit message">${icon("edit")}</button>` : ""}
      <button type="button" data-action="delete" class="danger" title="Delete message" aria-label="Delete message">${icon("trash")}</button>
    </div>`;
  div.innerHTML = `
    ${avatarHtml(message.author_name, message.author_type, clickable)}
    <div class="bubble-wrap">
      <div class="meta">
        ${clickable
          ? `<button type="button" class="author clickable" style="color:${profile.text}" data-mention="${escapeAttr(message.author_name)}" title="Mention @${escapeAttr(message.author_name)}" aria-label="Mention @${escapeAttr(message.author_name)}">${escapeHtml(message.author_name)}</button>`
          : `<span class="author" style="color:${profile.text}">${escapeHtml(message.author_name)}</span>`}
        <span class="time">${formatTime(message.created_at)}</span>${edited}${pinnedMark}
      </div>
      <div class="bubble">${quote}<div class="message-body">${bodyHtml}</div>${attachmentsHtml(message)}${reactionsHtml(message)}</div>
    </div>${actions}`;
  // Long-press reveals the action pill on touch screens.
  let pressTimer = null;
  div.addEventListener("pointerdown", (event) => {
    if (event.pointerType !== "touch") return;
    pressTimer = setTimeout(() => {
      messagesBox.querySelectorAll(".message.actions-open")
        .forEach((node) => node.classList.remove("actions-open"));
      div.classList.add("actions-open");
    }, 550);
  });
  for (const eventName of ["pointerup", "pointercancel", "pointerleave"]) {
    div.addEventListener(eventName, () => clearTimeout(pressTimer));
  }
  return div;
}

// ------------------------------------------------------- message actions
function setReplyTo(message) {
  state.replyTo = message;
  const bar = $("reply-bar");
  if (!message) {
    bar.classList.add("hidden");
    $("reply-bar-text").textContent = "";
    return;
  }
  const snippet = String(message.body || "").replace(/\s+/g, " ").slice(0, 90);
  $("reply-bar-text").textContent = `↩ Replying to ${message.author_name}: ${snippet}`;
  bar.classList.remove("hidden");
  input.focus();
}
$("reply-cancel").onclick = () => setReplyTo(null);

async function copyMessage(message) {
  const names = (message.attachments || []).map((a) => a.filename);
  const text = [message.body || "", ...names.map((n) => `📎 ${n}`)]
    .filter(Boolean).join("\n");
  try {
    await navigator.clipboard.writeText(text);
  } catch (_) {
    const helper = document.createElement("textarea");
    helper.value = text;
    document.body.appendChild(helper);
    helper.select();
    document.execCommand("copy");
    helper.remove();
  }
  showToast("Message copied", "success");
}

function startEditMessage(message, node) {
  const bubble = node.querySelector(".bubble");
  const bodyNode = node.querySelector(".message-body");
  if (!bubble || !bodyNode || node.querySelector(".edit-box")) return;
  const original = bodyNode.innerHTML;
  const box = document.createElement("div");
  box.className = "edit-box";
  box.innerHTML = `
    <textarea class="edit-input" rows="3"></textarea>
    <div class="edit-actions">
      <button type="button" class="edit-cancel">Cancel</button>
      <button type="button" class="edit-save">Save</button>
    </div>`;
  bodyNode.replaceWith(box);
  const editor = box.querySelector(".edit-input");
  editor.value = message.body || "";
  editor.focus();
  editor.setSelectionRange(editor.value.length, editor.value.length);
  box.querySelector(".edit-cancel").onclick = () => {
    const restored = document.createElement("div");
    restored.className = "message-body";
    restored.innerHTML = original;
    box.replaceWith(restored);
  };
  box.querySelector(".edit-save").onclick = async () => {
    const text = editor.value.trim();
    if (!text) return showToast("Message is empty", "error");
    try {
      await api(`/api/messages/${message.id}`, {
        method: "PATCH",
        body: JSON.stringify({ body: text }),
      });
      message.body = text;
      message.edited_at = Math.floor(Date.now() / 1000);
      node.replaceWith(messageNode(message, false));
    } catch (error) { showToast(error.message, "error"); }
  };
}

async function deleteMessage(message) {
  const values = await askForm("Delete this message?", [], "Delete", {
    danger: true,
    note: "A “message deleted” tombstone stays so reply quotes keep their place.",
  });
  if (!values) return;
  try {
    await api(`/api/messages/${message.id}`, { method: "DELETE" });
    if (state.replyTo?.id === message.id) setReplyTo(null);
    message.deleted = true;
    message.body = "";
    message.attachments = [];
    message.reactions = [];
    messagesBox.querySelector(`[data-message-id="${message.id}"]`)
      ?.replaceWith(messageNode(message, false));
  } catch (error) { showToast(error.message, "error"); }
}

messagesBox.addEventListener("click", (event) => {
  const pill = event.target.closest(".reaction-pill[data-reaction]");
  if (pill) {
    const node = pill.closest(".message");
    const message = state.messagesById[node?.dataset.messageId];
    if (message) toggleReaction(message, pill.dataset.reaction);
    return;
  }
  if (!event.target.closest(".reaction-picker")) closeReactionPicker();
  const quote = event.target.closest("[data-quote-target]");
  if (quote) {
    jumpToMessage(Number(quote.dataset.quoteTarget));
    return;
  }
  const button = event.target.closest(".message-actions button[data-action]");
  if (!button) return;
  const node = button.closest(".message");
  const message = state.messagesById[node?.dataset.messageId];
  if (!message) return;
  node.classList.remove("actions-open");
  if (button.dataset.action === "react") openReactionPicker(message, node);
  else if (button.dataset.action === "copy") copyMessage(message);
  else if (button.dataset.action === "reply") setReplyTo(message);
  else if (button.dataset.action === "pin") togglePin(message);
  else if (button.dataset.action === "edit") startEditMessage(message, node);
  else if (button.dataset.action === "delete") deleteMessage(message);
});

function nearBottom() {
  return messagesBox.scrollHeight - messagesBox.scrollTop - messagesBox.clientHeight < 140;
}
function scrollToBottom(smooth) {
  messagesBox.scrollTo({ top: messagesBox.scrollHeight, behavior: smooth ? "smooth" : "auto" });
  if (!state.detached) $("new-messages-pill").classList.add("hidden");
}

// Channel-open bottom pin (v0.8.6). One scrollToBottom right after
// render lands mid-history: content-visibility:auto estimates
// off-screen messages at 72px, so scrollHeight is far too small,
// and images/fonts/presence bubbles then grow the list further.
// Pin repeatedly while layout settles instead. Pure decision,
// unit-tested: keep pinning only for the same channel, while not
// detached in history, and until the user scrolls away.
function shouldKeepBottomPin(pin, channelId, detached) {
  return !!pin && pin.channelId === channelId && !detached && !pin.cancelled;
}
let bottomPin = null;
function pinToLatest(channelId) {
  const pin = { channelId, cancelled: false };
  bottomPin = pin;
  // Real heights while settling, not 72px estimates.
  messagesBox.classList.add("settling");
  const settle = () => {
    if (!shouldKeepBottomPin(pin, state.channelId, state.detached)) return;
    scrollToBottom(false);
  };
  settle();
  requestAnimationFrame(() => requestAnimationFrame(settle));
  for (const delay of [80, 350]) setTimeout(settle, delay);
  if (document.fonts?.ready) document.fonts.ready.then(settle).catch(() => {});
  for (const img of messagesBox.querySelectorAll("img")) {
    if (!img.complete) img.addEventListener("load", settle, { once: true });
  }
  setTimeout(() => {
    if (bottomPin === pin) {
      settle();
      messagesBox.classList.remove("settling");
      bottomPin = null;
    }
  }, 500);
}
// The user taking over cancels the pin: reading history wins.
for (const eventName of ["wheel", "touchmove"]) {
  messagesBox.addEventListener(eventName, () => {
    if (bottomPin) bottomPin.cancelled = true;
    messagesBox.classList.remove("settling");
  }, { passive: true });
}
messagesBox.addEventListener("scroll", () => {
  if (nearBottom() && !state.detached) {
    $("new-messages-pill").classList.add("hidden");
  }
  // Scrolling to the top pulls the previous page of history in.
  if (messagesBox.scrollTop < 140) loadOlderMessages();
});
$("new-messages-pill").onclick = () => {
  if (state.detached) {
    loadMessages(true); // back to the latest window
  } else {
    trimMessageWindow(true);
    scrollToBottom(true);
  }
};

// What a composer key press means. Pure, unit-tested.
// - IME composition: never intercept (Enter confirms the candidate).
// - Mention dropdown open: plain Enter/Tab picks, arrows move,
//   Escape closes — but Shift+Enter still makes a new line.
// - Dropdown closed: Enter sends, Shift+Enter makes a new line.
function composerKeyAction(key, shiftKey, isComposing, mentionOpen) {
  if (isComposing) return "ignore";
  if (key === "Enter" && shiftKey) return "newline";
  if (mentionOpen) {
    if (key === "ArrowDown") return "mention-next";
    if (key === "ArrowUp") return "mention-prev";
    if (key === "Enter" || key === "Tab") return "mention-pick";
    if (key === "Escape") return "mention-close";
    return "ignore";
  }
  if (key === "Enter") return "send";
  return "ignore";
}

// Composer grows upward with the text, up to 4 lines, then scrolls
// inside itself (like Muse chat). Pure height math, unit-tested.
function composerHeight(scrollHeight, lineHeight, verticalPadding) {
  const max = lineHeight * 4 + verticalPadding;
  return { height: Math.min(scrollHeight, max), scrolls: scrollHeight > max };
}

function autoResizeComposer() {
  const wasNearBottom = nearBottom();
  const scrollTop = messagesBox.scrollTop;
  input.style.height = "auto";
  const style = getComputedStyle(input);
  const lineHeight = parseFloat(style.lineHeight) || 22;
  const verticalPadding =
    (parseFloat(style.paddingTop) || 0) + (parseFloat(style.paddingBottom) || 0);
  const { height, scrolls } = composerHeight(input.scrollHeight, lineHeight, verticalPadding);
  input.style.height = `${height}px`;
  input.style.overflowY = scrolls ? "auto" : "hidden";
  // Composer is pinned at the bottom and grows upward; the message
  // list shrinks. Keep the reading position: follow only if the
  // user was already near the bottom.
  if (wasNearBottom) scrollToBottom(false);
  else messagesBox.scrollTop = scrollTop;
}

// ------------------------------------------------- windowed history
// Old chat sleeps: render the latest page, load older pages on
// scroll-up, cap the rendered DOM, and let polling append only
// what is new (plus edit/delete changes inside the window).
const MESSAGE_PAGE = 50;
const MAX_RENDERED_MESSAGES = 200;

function renderedMessageNodes() {
  return [...messagesBox.querySelectorAll(".message[data-message-id]")];
}

function updateLoadOlderButton() {
  let button = messagesBox.querySelector(".load-older");
  if (!state.hasMoreBefore) {
    button?.remove();
    return;
  }
  if (!button) {
    button = document.createElement("button");
    button.type = "button";
    button.className = "load-older";
    button.onclick = () => loadOlderMessages();
    messagesBox.prepend(button);
  }
  button.disabled = state.loadingOlder;
  button.textContent = state.loadingOlder
    ? "Loading older messages…"
    : "↑ Load older messages";
}

function updateDetachedPill() {
  const pill = $("new-messages-pill");
  if (state.detached) {
    pill.textContent = "↓ Back to latest";
    pill.classList.remove("hidden");
  } else {
    pill.textContent = "↓ New messages";
  }
}

// Cap the rendered DOM by dropping nodes from the far end. Trimming
// the top keeps the latest window (older history reloads on
// scroll-up); trimming the bottom detaches from the latest.
function trimMessageWindow(fromTop) {
  const nodes = renderedMessageNodes();
  let excess = nodes.length - MAX_RENDERED_MESSAGES;
  if (excess <= 0) return;
  const victims = fromTop ? nodes.slice(0, excess) : nodes.slice(-excess);
  for (const node of victims) {
    delete state.messagesById[node.dataset.messageId];
    node.remove();
  }
  const remaining = renderedMessageNodes();
  if (remaining.length > 0) {
    state.windowOldestId = Number(remaining[0].dataset.messageId);
    state.windowNewestId = Number(remaining[remaining.length - 1].dataset.messageId);
  }
  if (fromTop) state.hasMoreBefore = true;
  else state.detached = true;
  updateLoadOlderButton();
  updateDetachedPill();
}

// Replace the whole rendered window with one fetched page.
function renderMessageWindow(page) {
  const messages = page.messages || [];
  state.messagesById = Object.fromEntries(messages.map((m) => [m.id, m]));
  state.windowOldestId = messages.length ? messages[0].id : 0;
  state.windowNewestId = messages.length ? messages[messages.length - 1].id : 0;
  state.hasMoreBefore = !!page.has_more_before;
  state.detached = !!page.has_more_after;
  state.changedSince = page.server_time || state.changedSince;
  state.renderedChannelId = state.channelId;
  messagesBox.innerHTML = "";
  if (messages.length === 0) {
    messagesBox.innerHTML = '<div class="empty-note">No messages yet. Say hello to your squad.</div>';
  } else {
    for (const message of messages) messagesBox.appendChild(messageNode(message, false));
  }
  decorateMessages();
  updateLoadOlderButton();
  updateDetachedPill();
  renderPresence();
}

async function loadOlderMessages() {
  // Never pull history in while the channel-open pin is settling:
  // the pre-settle scroll position can sit near the top and the
  // prepend+trim would detach the window from the latest.
  if (bottomPin && !bottomPin.cancelled) return;
  if (!state.channelId || !state.hasMoreBefore || state.loadingOlder) return;
  if (state.renderedChannelId !== state.channelId || !state.windowOldestId) return;
  const channelId = state.channelId;
  state.loadingOlder = true;
  updateLoadOlderButton();
  try {
    const page = await api(
      `/api/channels/${channelId}/messages?before_id=${state.windowOldestId}&limit=${MESSAGE_PAGE}`);
    if (channelId !== state.channelId) return;
    const older = page.messages || [];
    if (older.length > 0) {
      // Prepend without moving what the user is reading.
      const oldHeight = messagesBox.scrollHeight;
      const oldTop = messagesBox.scrollTop;
      const anchor = messagesBox.querySelector(".load-older");
      const fragment = document.createDocumentFragment();
      for (const message of older) {
        state.messagesById[message.id] = message;
        fragment.appendChild(messageNode(message, false));
      }
      if (anchor) anchor.after(fragment);
      else messagesBox.prepend(fragment);
      state.windowOldestId = older[0].id;
      messagesBox.style.scrollBehavior = "auto";
      messagesBox.scrollTop = oldTop + (messagesBox.scrollHeight - oldHeight);
      messagesBox.style.scrollBehavior = "";
    }
    state.hasMoreBefore = !!page.has_more_before;
    decorateMessages();
    trimMessageWindow(false); // cap DOM; bottom trim detaches
  } catch (_) {
    // Keep the button; the next scroll/click retries.
  } finally {
    state.loadingOlder = false;
    if (channelId === state.channelId) updateLoadOlderButton();
  }
}

// Reply-quote jump: scroll to the parent if rendered, otherwise
// load the window around it; if it is gone, the snippet remains.
async function jumpToMessage(messageId) {
  const flash = (node) => {
    node.scrollIntoView({ behavior: "smooth", block: "center" });
    node.classList.remove("flash");
    void node.offsetWidth; // restart the highlight animation
    node.classList.add("flash");
  };
  const existing = messagesBox.querySelector(`[data-message-id="${messageId}"]`);
  if (existing) return flash(existing);
  if (!state.channelId) return;
  const channelId = state.channelId;
  try {
    const page = await api(
      `/api/channels/${channelId}/messages?around_id=${messageId}&limit=${MESSAGE_PAGE}`);
    if (channelId !== state.channelId) return;
    renderMessageWindow(page);
    const target = messagesBox.querySelector(`[data-message-id="${messageId}"]`);
    if (target) flash(target);
  } catch (_) {
    showToast("Original message is no longer available — the quote above is all that remains");
  }
}

async function loadMessages(force = false, ownSend = false) {
  if (!state.channelId) return;
  const channelId = state.channelId;

  // Open/switch channel, explicit reload, or sending while reading
  // history: fetch just the latest page and render that window.
  if (force || state.renderedChannelId !== channelId || (ownSend && state.detached)) {
    const page = await api(
      `/api/channels/${channelId}/messages?limit=${MESSAGE_PAGE}`);
    if (channelId !== state.channelId) return; // user switched meanwhile
    renderMessageWindow(page);
    // Latest window: pin to the newest message while layout
    // settles. A detached window (jump target) keeps its place.
    if (!state.detached) pinToLatest(channelId);
    return;
  }

  // Poll: append only new messages; edits/deletes inside the
  // rendered window ride along as `changed`. While detached in
  // history, fetch almost nothing — just changes + the pill.
  let page = await api(
    `/api/channels/${channelId}/messages?after_id=${state.windowNewestId}`
    + `&limit=${state.detached ? 1 : MESSAGE_PAGE}`
    + `&changed_since=${state.changedSince}&window_from=${state.windowOldestId}`);
  if (channelId !== state.channelId) return;
  state.changedSince = page.server_time || state.changedSince;

  for (const changed of page.changed || []) {
    state.messagesById[changed.id] = changed;
    const node = messagesBox.querySelector(`[data-message-id="${changed.id}"]`);
    // Never clobber an edit in progress.
    if (node && !node.querySelector(".edit-box")) {
      node.replaceWith(messageNode(changed, false));
    }
  }

  if (state.detached) {
    updateDetachedPill();
    return;
  }

  let fresh = page.messages || [];
  // A burst bigger than one page: keep pulling (bounded) so the
  // window never has a gap.
  let pulls = 0;
  while (page.has_more_after && fresh.length > 0 && pulls < 3) {
    pulls += 1;
    page = await api(
      `/api/channels/${channelId}/messages?after_id=${fresh[fresh.length - 1].id}`
      + `&limit=${MESSAGE_PAGE}`);
    if (channelId !== state.channelId) return;
    fresh = fresh.concat(page.messages || []);
  }
  if (fresh.length === 0) return;

  const wasNearBottom = nearBottom();
  messagesBox.querySelector(".empty-note")?.remove();
  if (!state.windowOldestId) state.windowOldestId = fresh[0].id;
  for (const message of fresh) {
    state.messagesById[message.id] = message;
    messagesBox.appendChild(messageNode(message, true));
  }
  state.windowNewestId = fresh[fresh.length - 1].id;
  decorateMessages();
  renderPresence(); // keep typing bubbles after the newest message
  if (wasNearBottom || ownSend) {
    trimMessageWindow(true);
    scrollToBottom(true);
  } else {
    $("new-messages-pill").textContent = "↓ New messages";
    $("new-messages-pill").classList.remove("hidden");
  }
}

// ------------------------------------------------------- attachments
// Button, paste, or drag-drop. Preview chips above the composer;
// files ride along as multipart on send (max 4, 10 MB each).
const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;
const MAX_ATTACHMENTS = 4;

function renderAttachmentTray() {
  const tray = $("attachment-tray");
  tray.innerHTML = "";
  tray.classList.toggle("hidden", state.pendingAttachments.length === 0);
  state.pendingAttachments.forEach((pending, index) => {
    const chip = document.createElement("div");
    chip.className = "pending-attachment";
    const thumb = pending.previewUrl
      ? `<img src="${pending.previewUrl}" alt="">`
      : `<span aria-hidden="true">📎</span>`;
    chip.innerHTML = `${thumb}
      <span class="pending-name">${escapeHtml(pending.file.name)}</span>
      <span class="pending-size">${humanSize(pending.file.size)}</span>
      <button type="button" class="pending-remove" title="Remove attachment"
        aria-label="Remove ${escapeAttr(pending.file.name)}">✕</button>`;
    chip.querySelector(".pending-remove").onclick = () => {
      if (pending.previewUrl) URL.revokeObjectURL(pending.previewUrl);
      state.pendingAttachments.splice(index, 1);
      renderAttachmentTray();
      input.focus();
    };
    tray.appendChild(chip);
  });
}

function addPendingFiles(files) {
  for (const file of files) {
    if (state.pendingAttachments.length >= MAX_ATTACHMENTS) {
      showToast(`Max ${MAX_ATTACHMENTS} attachments per message`, "error");
      break;
    }
    if (file.size === 0) {
      showToast(`${file.name} is empty`, "error");
      continue;
    }
    if (file.size > MAX_ATTACHMENT_BYTES) {
      showToast(`${file.name} is too large (max 10 MB)`, "error");
      continue;
    }
    state.pendingAttachments.push({
      file,
      previewUrl: file.type.startsWith("image/") ? URL.createObjectURL(file) : null,
    });
  }
  renderAttachmentTray();
}

function clearPendingAttachments() {
  for (const pending of state.pendingAttachments) {
    if (pending.previewUrl) URL.revokeObjectURL(pending.previewUrl);
  }
  state.pendingAttachments = [];
  renderAttachmentTray();
}

$("attach-button").onclick = () => $("attach-input").click();
$("attach-input").addEventListener("change", (event) => {
  addPendingFiles([...event.target.files]);
  event.target.value = "";
  input.focus();
});
input.addEventListener("paste", (event) => {
  const files = [...(event.clipboardData?.files || [])];
  if (files.length > 0) {
    event.preventDefault();
    addPendingFiles(files);
  }
});
const chatBox = $("chat");
chatBox.addEventListener("dragover", (event) => {
  if ([...(event.dataTransfer?.types || [])].includes("Files")) {
    event.preventDefault();
    chatBox.classList.add("drag-over");
  }
});
chatBox.addEventListener("dragleave", (event) => {
  if (event.target === chatBox) chatBox.classList.remove("drag-over");
});
chatBox.addEventListener("drop", (event) => {
  const files = [...(event.dataTransfer?.files || [])];
  if (files.length > 0) {
    event.preventDefault();
    chatBox.classList.remove("drag-over");
    addPendingFiles(files);
    input.focus();
  }
});

$("message-form").onsubmit = async (event) => {
  event.preventDefault();
  if (mention.open) return; // Enter picks the mention instead
  const body = input.value.trim();
  const pending = state.pendingAttachments;
  if ((!body && pending.length === 0) || !state.channelId) return;
  input.value = "";
  autoResizeComposer();
  closeMentionDropdown();
  const replyToId = state.replyTo?.id || null;
  try {
    if (pending.length > 0) {
      const form = new FormData();
      form.append("body", body);
      if (replyToId) form.append("reply_to_id", String(replyToId));
      for (const item of pending) form.append("files", item.file, item.file.name);
      const response = await fetch(`/api/channels/${state.channelId}/messages`, {
        method: "POST",
        body: form,
      });
      const data = await response.json().catch(() => ({}));
      if (!response.ok) throw new Error(data.error || `request failed: ${response.status}`);
      clearPendingAttachments();
    } else {
      await api(`/api/channels/${state.channelId}/messages`, {
        method: "POST",
        body: JSON.stringify({ body, reply_to_id: replyToId }),
      });
    }
    setReplyTo(null);
    await loadMessages(false, true);
    await refreshChannels(); // own message never counts as unread
    // Catch an API assistant's thinking bubble quickly, then the
    // faster presence poll cadence takes over while it works.
    setTimeout(() => { loadPresence().catch(() => {}); loadAgents().catch(() => {}); }, 700);
  } catch (error) {
    input.value = body;
    autoResizeComposer();
    showToast(error.message, "error");
  }
  input.focus();
};


// ------------------------------------------------- typing / thinking presence
// API assistants show "thinking", external agents signal "typing"
// via MCP set_typing or the portal button. Rows expire server-side;
// the elapsed counter ticks locally with no extra requests.
function presenceElapsedText(startedAt) {
  const seconds = Math.max(0, Math.floor(Date.now() / 1000 - startedAt));
  return `${seconds}s`;
}


// Streaming render throttle (v0.8.2): markdown at most 1x/sec per
// agent; between renders show plain text (append-only feel, cheap).
const streamRenderCache = new Map();
function streamBodyHtml(row, now = Date.now()) {
  const cached = streamRenderCache.get(row.agent_id);
  if (cached && cached.partial === row.partial) return cached.html;
  if (cached && now - cached.at < 1000) {
    return escapeHtml(row.partial).replace(/\n/g, "<br>");
  }
  const html = renderBody(row.partial);
  streamRenderCache.set(row.agent_id, { partial: row.partial, html, at: now });
  return html;
}

function renderPresence() {
  if (!messagesBox) return;
  // Typing bubbles belong at the latest messages, not in a
  // detached history window.
  if (state.detached) {
    messagesBox.querySelectorAll(".presence-bubble").forEach((node) => node.remove());
    return;
  }
  const wasNearBottom = nearBottom();
  const hadBubbles = !!messagesBox.querySelector(".presence-bubble");
  messagesBox.querySelectorAll(".presence-bubble").forEach((node) => node.remove());
  const rows = state.presence.filter((row) => row.channel_id === state.channelId);
  for (const row of rows) {
    const profile = profileFor(row.agent_name, "agent");
    const streaming = !!(row.partial && row.partial.trim());
    const verb = streaming
      ? "is writing"
      : row.label
        ? `is ${row.label.replace(/…$/, "")}`
        : row.kind === "thinking" ? "is thinking" : "is typing";
    const div = document.createElement("div");
    div.className = "message presence-bubble";
    div.setAttribute("role", "status");
    div.setAttribute("aria-label", `${row.agent_name} ${verb}`);
    div.innerHTML = `
      ${avatarHtml(row.agent_name, "agent", true)}
      <div class="bubble-wrap">
        <div class="meta">
          <button type="button" class="author clickable" style="color:${profile.text}"
            data-mention="${escapeAttr(row.agent_name)}"
            title="Mention @${escapeAttr(row.agent_name)}" aria-label="Mention @${escapeAttr(row.agent_name)}">${escapeHtml(row.agent_name)}</button>
          <span class="time presence-elapsed" data-started-at="${row.started_at}">${presenceElapsedText(row.started_at)}</span>
          ${row.agent_kind === "api" ? `<button type="button" class="stop-btn" data-stop-agent="${row.agent_id}" title="Stop ${escapeAttr(row.agent_name)}" aria-label="Stop ${escapeAttr(row.agent_name)}">${icon("stop")} Stop</button>` : ""}
        </div>
        ${streaming
          ? `<div class="bubble stream-bubble"><div class="message-body">${streamBodyHtml(row)}<span class="stream-cursor" aria-hidden="true"></span></div></div>`
          : `<div class="bubble typing-bubble">
          <span>${escapeHtml(row.agent_name)} ${verb}</span>
          <span class="typing-dots" aria-hidden="true"><span></span><span></span><span></span></span>
        </div>`}
      </div>`;
    const stopButton = div.querySelector("[data-stop-agent]");
    if (stopButton) {
      stopButton.onclick = () => {
        stopButton.disabled = true;
        stopAgent(row.agent_id, row.agent_name);
      };
    }
    messagesBox.appendChild(div);
  }
  // No scroll steal: only follow when already near the bottom.
  if (rows.length > 0 && wasNearBottom) scrollToBottom(false);
  else if (rows.length === 0 && hadBubbles && wasNearBottom) scrollToBottom(false);
}

async function loadPresence() {
  if (!state.projectId) return;
  const projectId = state.projectId;
  const presence = await api(`/api/projects/${projectId}/presence`);
  if (projectId !== state.projectId) return;
  const signature = JSON.stringify(presence);
  if (signature === state.presenceSignature) return;
  state.presenceSignature = signature;
  state.presence = presence;
  renderPresence();
  state.agentsSignature = ""; // card thinking/typing text may change
  renderAgents();
}

// Tick elapsed counters locally; no network, paused while hidden.
setInterval(() => {
  if (document.hidden || state.presence.length === 0) return;
  for (const node of messagesBox.querySelectorAll(".presence-elapsed")) {
    node.textContent = presenceElapsedText(Number(node.dataset.startedAt) || 0);
  }
}, 1000);

// ------------------------------------------------------------- @mentions

const mention = { open: false, items: [], active: 0, start: 0, end: 0 };

function memberAgents() {
  return state.agents.filter((a) => a.member);
}

function closeMentionDropdown() {
  mention.open = false;
  mention.items = [];
  $("mention-dropdown").classList.add("hidden");
}

function renderMentionDropdown() {
  const dropdown = $("mention-dropdown");
  dropdown.innerHTML = "";
  mention.items.forEach((agent, index) => {
    const profile = profileFor(agent.name, "agent");
    const item = document.createElement("button");
    item.type = "button";
    item.className = "mention-item" + (index === mention.active ? " active" : "");
    item.dataset.index = index;
    item.setAttribute("role", "option");
    item.innerHTML = `
      ${avatarHtml(agent.name, "agent", false)}
      <span>
        <span class="mention-name" style="color:${profile.text}">@${escapeHtml(agent.name)}</span>
        <span class="mention-seen">${statusOf(agent.last_seen_at)} · ${lastSeenText(agent.last_seen_at)}</span>
      </span>`;
    dropdown.appendChild(item);
  });
  dropdown.classList.remove("hidden");
  dropdown.children[mention.active]?.scrollIntoView({ block: "nearest" });
}

// Delegated on the container (survives re-renders). Bug fixed
// 13 Dec: per-item mouseenter re-rendered the whole dropdown,
// destroying the item under the cursor before mousedown landed,
// so click never selected (only Enter worked). Hover now only
// moves the .active class in place; pointerdown picks.
$("mention-dropdown").addEventListener("pointerdown", (event) => {
  const item = event.target.closest(".mention-item");
  if (!item) return;
  event.preventDefault(); // keep composer focus/caret
  const agent = mention.items[Number(item.dataset.index)];
  if (agent) pickMention(agent);
});
$("mention-dropdown").addEventListener("mouseover", (event) => {
  const item = event.target.closest(".mention-item");
  if (!item) return;
  const index = Number(item.dataset.index);
  if (index === mention.active) return;
  mention.active = index;
  for (const child of $("mention-dropdown").children) {
    child.classList.toggle("active", Number(child.dataset.index) === index);
  }
});

function updateMentionDropdown() {
  const caret = input.selectionStart ?? input.value.length;
  const before = input.value.slice(0, caret);
  const at = before.lastIndexOf("@");
  if (at === -1 || (at > 0 && !/\s/.test(before[at - 1]))) return closeMentionDropdown();
  const query = before.slice(at + 1);
  if (query.includes("@") || /^\s/.test(query) || /\s{2,}/.test(query)) return closeMentionDropdown();
  // "@Astro " (finished mention + space) closes; "@John " stays open
  // only while a longer name like "John Smith" can still match.
  if (/\s$/.test(query)) {
    const longer = memberAgents().some((a) =>
      a.name.length > query.length && a.name.toLowerCase().startsWith(query.toLowerCase()));
    if (!longer) return closeMentionDropdown();
  }
  const q = query.trim().toLowerCase();
  const items = memberAgents().filter((a) => a.name.toLowerCase().includes(q));
  if (items.length === 0) return closeMentionDropdown();
  mention.open = true;
  mention.items = items;
  mention.active = Math.min(mention.active, items.length - 1);
  mention.start = at;
  mention.end = caret;
  renderMentionDropdown();
}

function pickMention(agent) {
  const insert = `@${agent.name} `;
  input.value = input.value.slice(0, mention.start) + insert + input.value.slice(mention.end);
  const caret = mention.start + insert.length;
  closeMentionDropdown();
  autoResizeComposer();
  input.focus();
  input.setSelectionRange(caret, caret);
}

// Clicking an agent name/avatar anywhere inserts "@Name " in the composer.
function insertMentionAtCaret(name) {
  if (input.disabled) return;
  const focused = document.activeElement === input;
  const start = focused ? (input.selectionStart ?? input.value.length) : input.value.length;
  const end = focused ? (input.selectionEnd ?? start) : start;
  const needsSpace = start > 0 && !/\s/.test(input.value[start - 1]);
  const insert = `${needsSpace ? " " : ""}@${name} `;
  input.value = input.value.slice(0, start) + insert + input.value.slice(end);
  closeMentionDropdown();
  autoResizeComposer();
  input.focus();
  const caret = start + insert.length;
  input.setSelectionRange(caret, caret);
}

document.addEventListener("click", async (event) => {
  const copyButton = event.target.closest(".code-copy");
  if (copyButton) {
    const code = copyButton.closest(".code-block")?.querySelector("code")?.textContent || "";
    try { await navigator.clipboard.writeText(code); } catch (_) { /* clipboard unavailable */ }
    copyButton.textContent = "Copied";
    setTimeout(() => { copyButton.textContent = "Copy"; }, 1400);
    return;
  }
  const target = event.target.closest("[data-mention]");
  if (target) insertMentionAtCaret(target.dataset.mention);
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape") closeReactionPicker();
});

input.addEventListener("input", () => {
  mention.active = 0;
  autoResizeComposer();
  updateMentionDropdown();
});
// One key handler for the composer; composerKeyAction decides.
// "newline" needs no code: the textarea's default inserts the line
// break, then the input event grows the composer and refreshes the
// mention dropdown.
input.addEventListener("keydown", (event) => {
  const action = composerKeyAction(
    event.key,
    event.shiftKey,
    event.isComposing || event.keyCode === 229,
    mention.open,
  );
  if (action === "send") {
    event.preventDefault();
    $("message-form").requestSubmit();
  } else if (action === "mention-pick") {
    event.preventDefault();
    pickMention(mention.items[mention.active]);
  } else if (action === "mention-next" || action === "mention-prev") {
    event.preventDefault();
    const step = action === "mention-next" ? 1 : -1;
    mention.active = (mention.active + step + mention.items.length) % mention.items.length;
    renderMentionDropdown();
  } else if (action === "mention-close") {
    event.preventDefault();
    closeMentionDropdown();
  }
});
window.addEventListener("resize", autoResizeComposer);
input.addEventListener("click", updateMentionDropdown);
input.addEventListener("blur", () => setTimeout(closeMentionDropdown, 120));

// --------------------------------------------------------------------- tasks

async function loadTasks() {
  if (!state.projectId) return;
  const tasks = await api(`/api/projects/${state.projectId}/tasks`);
  const signature = JSON.stringify(tasks);
  if (signature === state.tasksSignature) return;
  state.tasksSignature = signature;

  $("task-count").textContent = tasks.length ? String(tasks.length) : "";
  const list = $("task-list");
  if (tasks.length === 0) {
    list.innerHTML = '<div class="empty-note">No tasks yet.</div>';
    return;
  }
  list.innerHTML = "";
  for (const task of tasks) {
    const div = document.createElement("div");
    div.className = "task";
    let html = `
      <div class="task-title">#${task.id} ${renderBody(task.title)}
        <span class="status status-${escapeHtml(task.status)}">${escapeHtml(task.status)}</span>
      </div>
      <div class="task-meta">${task.assignee ? "Working: " + escapeHtml(task.assignee) : "Unassigned"}</div>`;
    if (task.description) html += `<div class="task-meta">${renderBody(task.description)}</div>`;
    if (task.status === "review" && task.submission) {
      html += `<div class="submission">${renderBody(task.submission)}</div>`;
    }
    div.innerHTML = html;
    const actions = document.createElement("div");
    actions.className = "task-actions";
    if (task.status === "review") {
      const approve = document.createElement("button");
      approve.className = "approve";
      approve.textContent = "Approve";
      approve.onclick = () => setTaskStatus(task.id, "done");
      const sendBack = document.createElement("button");
      sendBack.className = "send-back";
      sendBack.textContent = "Send back";
      sendBack.onclick = () => setTaskStatus(task.id, "building");
      actions.append(approve, sendBack);
    }
    const edit = document.createElement("button");
    edit.className = "edit-task";
    edit.innerHTML = icon("edit") + " Edit";
    edit.setAttribute("aria-label", `Edit task #${task.id}`);
    edit.title = "Edit this task";
    edit.onclick = () => editTask(task);
    const del = document.createElement("button");
    del.className = "delete-task";
    del.innerHTML = icon("trash") + " Delete";
    del.setAttribute("aria-label", `Delete task #${task.id}`);
    del.title = "Delete this task";
    del.onclick = () => deleteTask(task);
    actions.append(edit, del);
    div.appendChild(actions);
    list.appendChild(div);
  }
}

// Edit/delete are human-only. The dialog lives outside the task
// list, so polling re-renders can never clobber what is being typed.
async function editTask(task) {
  const values = await askForm(`Edit task #${task.id}`, [
    { name: "title", label: "Task title", required: true, value: task.title, maxLength: 200 },
    { name: "description", label: "Description (optional)", textarea: true, value: task.description, maxLength: 5000 },
  ], "Save");
  if (!values?.title) return;
  try {
    await api(`/api/tasks/${task.id}`, {
      method: "PATCH",
      body: JSON.stringify(values),
    });
    await loadTasks();
  } catch (error) { showToast(error.message, "error"); }
}

async function deleteTask(task) {
  const values = await askForm(`Delete task #${task.id}?`, [], "Delete", {
    danger: true,
    note: `"${task.title}" will be removed for everyone. This cannot be undone.`,
  });
  if (!values) return;
  try {
    await api(`/api/tasks/${task.id}`, { method: "DELETE" });
    await loadTasks();
  } catch (error) { showToast(error.message, "error"); }
}

async function setTaskStatus(taskId, status) {
  try {
    await api(`/api/tasks/${taskId}/status`, {
      method: "POST",
      body: JSON.stringify({ status }),
    });
    await loadTasks();
  } catch (error) { showToast(error.message, "error"); }
}

$("new-task").onclick = async () => {
  if (!state.projectId) return showToast("Create or pick a project first.", "error");
  const values = await askForm("New task", [
    { name: "title", label: "Task title", required: true },
    { name: "description", label: "Description (optional)", textarea: true },
  ]);
  if (!values?.title) return;
  try {
    await api(`/api/projects/${state.projectId}/tasks`, {
      method: "POST",
      body: JSON.stringify(values),
    });
    await loadTasks();
  } catch (error) { showToast(error.message, "error"); }
};

// -------------------------------------------------------------------- wake up
// 🔔 literally sends the request: API assistants are woken by the
// #general mention, external agents with a wake email get a real
// email from Abderrahim's Gmail, and agents with no wake path are
// honestly reported as Manual.
function wakeMethodOf(agent) {
  if (agent.kind === "api") return "Direct";
  return agent.wake_email ? "Email" : "Manual";
}

function wokenText(epochSeconds) {
  if (!epochSeconds) return "";
  const time = new Date(epochSeconds * 1000)
    .toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  return ` · woken ${time}`;
}

// ⏹ Stop an API agent mid-reply (v0.7.1): cancels the current
// reply and any queued mention; partial streamed text is kept.
async function stopAgent(agentId, agentName) {
  try {
    const result = await api(`/api/agents/${agentId}/stop`, { method: "POST", body: "{}" });
    showToast(result.stopped ? `⏹ Stopping ${agentName}…` : `${agentName} was not working`, result.stopped ? "success" : "info");
    state.presenceSignature = "";
    loadPresence().catch(() => {});
  } catch (error) { showToast(error.message, "error"); }
}

async function wakeAgents(agentId = null) {
  if (!state.projectId) return showToast("Create or pick a project first.", "error");
  const button = $("wake-squad");
  button.disabled = true;
  try {
    const result = await api(`/api/projects/${state.projectId}/wake`, {
      method: "POST",
      body: JSON.stringify(agentId ? { agent_id: agentId } : {}),
    });
    const parts = [];
    if (result.woken?.length) parts.push(`🔔 Woke ${result.woken.join(", ")}`);
    if (result.emailed?.length) parts.push(`email sent to ${result.emailed.join(", ")}`);
    for (const skipped of result.skipped || []) {
      parts.push(`${skipped.name}: ${skipped.reason}`);
    }
    showToast(parts.join(" · ") || "Nobody to wake", (result.woken?.length || result.emailed?.length) ? "success" : "info");
    await Promise.all([loadAgents(), loadMessages()]);
  } catch (error) {
    showToast(`Wake failed: ${error.message}`, "error");
  } finally {
    button.disabled = false;
  }
}

$("wake-squad").onclick = () => wakeAgents();

// -------------------------------------------------------------------- agents

async function loadAgents() {
  if (!state.projectId) return;
  const agents = await api(`/api/projects/${state.projectId}/agents`);
  state.agents = agents;
  renderAgents();
}

function renderAgents() {
  const agents = state.agents;
  // Re-render only when something visible changed (incl. last-seen
  // text and this agent's unread count).
  const signature = JSON.stringify(agents.map((a) => [
    a.id, a.name, a.member, statusOf(a.last_seen_at), lastSeenText(a.last_seen_at),
    state.unreadByAgent[a.name] || 0, a.kind, a.api_model, a.thinking, a.typing,
    a.presence?.channel_id, a.presence?.kind, a.presence?.started_at,
    a.wake_email, a.last_woken_at,
  ]));
  if (signature === state.agentsSignature) return;
  state.agentsSignature = signature;

  $("agent-count").textContent = agents.length ? String(agents.length) : "";
  const list = $("agent-list");
  if (agents.length === 0) {
    list.innerHTML = '<div class="empty-note">No agents yet.<br>Click + to add one.</div>';
    return;
  }
  list.innerHTML = "";
  for (const agent of agents) {
    const profile = profileFor(agent.name, "agent");
    const unread = state.unreadByAgent[agent.name] || 0;
    const div = document.createElement("div");
    div.className = "agent" + (unread > 0 ? " unread" : "");
    if (unread > 0) div.title = `${unread} unread from ${agent.name}`;
    const isApi = agent.kind === "api";
    const method = wakeMethodOf(agent);
    const seenText = (agent.thinking
      ? "thinking…"
      : agent.typing
        ? "typing / working…"
        : isApi
        ? `API assistant · ${agent.api_model || ""}`
        : lastSeenText(agent.last_seen_at))
      + wokenText(agent.last_woken_at);
    // Card layout: avatar | name+badge / seen text, with a reserved
    // actions row underneath (bell / edit / delete + member tag).
    // The row always occupies its space; hover only fades the
    // buttons in, so nothing shifts or dangles.
    div.innerHTML = `
      <div class="avatar-wrap">
        ${avatarHtml(agent.name, "agent", agent.member)}
        <span class="status-dot ${agent.thinking || agent.typing ? "online" : statusOf(agent.last_seen_at)}"></span>
      </div>
      <div class="agent-main">
        <div class="agent-name-row">
          <span class="agent-name" style="color:${profile.text}"
            ${agent.member ? `data-mention="${escapeAttr(agent.name)}" title="Mention @${escapeAttr(agent.name)}"` : ""}
          >${escapeHtml(agent.name)}</span>
          <span class="api-tag wake-${method.toLowerCase()}" title="Wake method: ${method}">${method}</span>
          ${unread > 0 ? `<span class="unread-badge agent-unread" aria-label="${unread} unread from ${escapeAttr(agent.name)}">${unread > 99 ? "99+" : unread}</span>` : ""}
        </div>
        <span class="agent-seen${agent.thinking || agent.typing ? " thinking" : ""}">${escapeHtml(seenText)}</span>
      </div>
      <div class="agent-actions"></div>`;
    const actions = div.querySelector(".agent-actions");
    if (isApi && agent.thinking) {
      const stop = document.createElement("button");
      stop.className = "agent-icon-btn stop-btn-card";
      stop.innerHTML = icon("stop");
      stop.title = `Stop ${agent.name}`;
      stop.setAttribute("aria-label", `Stop ${agent.name}`);
      stop.onclick = () => { stop.disabled = true; stopAgent(agent.id, agent.name); };
      actions.appendChild(stop);
    }
    if (agent.member) {
      const bell = document.createElement("button");
      bell.className = "agent-icon-btn wake-btn";
      bell.innerHTML = icon("bell");
      bell.title = method === "Manual"
        ? `Wake ${agent.name} (Manual — no wake path, posts the #general call)`
        : `Wake ${agent.name} (${method})`;
      bell.setAttribute("aria-label", `Wake ${agent.name}`);
      bell.onclick = () => wakeAgents(agent.id);
      actions.appendChild(bell);
    }
    const edit = document.createElement("button");
    edit.className = "agent-icon-btn";
    edit.innerHTML = icon("edit");
    edit.title = isApi
      ? `Edit ${agent.name} (model / key)`
      : `Edit ${agent.name} (wake email)`;
    edit.setAttribute("aria-label", `Edit agent ${agent.name}`);
    edit.onclick = () => openAgentDialog(agent);
    actions.appendChild(edit);
    const del = document.createElement("button");
    del.className = "agent-icon-btn danger";
    del.innerHTML = icon("trash");
    del.title = `Delete ${agent.name}`;
    del.setAttribute("aria-label", `Delete agent ${agent.name}`);
    del.onclick = () => deleteAgent(agent);
    actions.appendChild(del);
    if (agent.member) {
      const tag = document.createElement("span");
      tag.className = "member-tag";
      tag.textContent = "in project";
      actions.appendChild(tag);
    } else {
      const add = document.createElement("button");
      add.className = "add-btn";
      add.textContent = "Add";
      add.onclick = async () => {
        try {
          await api(`/api/projects/${state.projectId}/agents`, {
            method: "POST",
            body: JSON.stringify({ agent_id: agent.id }),
          });
          await loadAgents();
        } catch (error) { showToast(error.message, "error"); }
      };
      actions.appendChild(add);
    }
    list.appendChild(div);
  }
}

// New / edit agent dialog. External agents get a one-time token;
// API assistants get base URL + model + key (key stored locally,
// never shown again) and answer when @mentioned.
let editingAgentId = null;

function agentDialogKind() {
  return document.querySelector('input[name="agent-kind"]:checked')?.value || "external";
}

function syncAgentDialogKind() {
  const isApi = agentDialogKind() === "api";
  $("agent-api-fields").classList.toggle("hidden", !isApi);
  $("agent-external-fields").classList.toggle("hidden", isApi);
  $("agent-test").classList.toggle("hidden", !isApi);
  $("agent-model").required = isApi;
  $("agent-base-url").required = isApi;
  // Key required only when creating; editing with blank keeps it.
  $("agent-api-key").required = isApi && !editingAgentId;
}

function showAgentTestResult(text, ok) {
  const box = $("agent-test-result");
  box.textContent = text;
  box.classList.remove("hidden");
  box.classList.toggle("bad", !ok);
}

function openAgentDialog(agent = null) {
  editingAgentId = agent ? agent.id : null;
  $("agent-dialog-title").textContent = agent ? `Edit ${agent.name}` : "New agent";
  $("agent-save").textContent = agent ? "Save" : "Create agent";
  $("agent-test-result").classList.add("hidden");
  $("agent-name").value = agent ? agent.name : "";
  $("agent-name").disabled = !!agent; // mentions use the name; keep it stable
  document.querySelector(
    `input[name="agent-kind"][value="${agent?.kind === "api" ? "api" : "external"}"]`,
  ).checked = true;
  $("agent-wake-email").value = agent?.wake_email || "";
  for (const radio of document.querySelectorAll('input[name="agent-kind"]')) {
    radio.disabled = !!agent;
  }
  $("agent-base-url").value = agent?.api_base_url || "https://integrate.api.nvidia.com/v1";
  $("agent-model").value = agent?.api_model || "";
  $("agent-api-key").value = "";
  $("agent-api-key").placeholder = agent?.has_key
    ? `Saved key ${agent.key_hint} — leave blank to keep it`
    : "nvapi-… (free key from build.nvidia.com)";
  syncAgentDialogKind();
  $("agent-dialog").classList.remove("hidden");
  (agent?.kind === "api" ? $("agent-model")
    : agent ? $("agent-wake-email") : $("agent-name")).focus();
}

function closeAgentDialog() {
  $("agent-dialog").classList.add("hidden");
  $("agent-api-key").value = ""; // never keep a typed key in the DOM
  editingAgentId = null;
}

for (const radio of document.querySelectorAll('input[name="agent-kind"]')) {
  radio.addEventListener("change", syncAgentDialogKind);
}
$("agent-cancel").onclick = closeAgentDialog;
$("agent-dialog").addEventListener("mousedown", (event) => {
  if (event.target === $("agent-dialog")) closeAgentDialog();
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !$("agent-dialog").classList.contains("hidden")) {
    closeAgentDialog();
  }
});

$("agent-test").onclick = async () => {
  const button = $("agent-test");
  button.disabled = true;
  showAgentTestResult("Testing…", true);
  try {
    const result = await api("/api/agents/test", {
      method: "POST",
      body: JSON.stringify({
        agent_id: editingAgentId,
        api_base_url: $("agent-base-url").value.trim(),
        api_model: $("agent-model").value.trim(),
        api_key: $("agent-api-key").value.trim(),
      }),
    });
    showAgentTestResult(result.message, result.ok);
  } catch (error) {
    showAgentTestResult(`❌ ${error.message}`, false);
  } finally {
    button.disabled = false;
  }
};

$("agent-form").onsubmit = async (event) => {
  event.preventDefault();
  const button = $("agent-save");
  button.disabled = true;
  try {
    if (editingAgentId && agentDialogKind() !== "api") {
      await api(`/api/agents/${editingAgentId}`, {
        method: "PATCH",
        body: JSON.stringify({ wake_email: $("agent-wake-email").value.trim() }),
      });
      closeAgentDialog();
      showToast("Wake email saved", "success");
    } else if (editingAgentId) {
      await api(`/api/agents/${editingAgentId}`, {
        method: "PATCH",
        body: JSON.stringify({
          api_base_url: $("agent-base-url").value.trim(),
          api_model: $("agent-model").value.trim(),
          api_key: $("agent-api-key").value.trim(),
        }),
      });
      closeAgentDialog();
      showToast("API assistant updated", "success");
    } else if (agentDialogKind() === "api") {
      const name = $("agent-name").value.trim();
      await api("/api/agents", {
        method: "POST",
        body: JSON.stringify({
          kind: "api",
          name,
          project_id: state.projectId,
          api_base_url: $("agent-base-url").value.trim(),
          api_model: $("agent-model").value.trim(),
          api_key: $("agent-api-key").value.trim(),
        }),
      });
      closeAgentDialog();
      showToast(`@${name} is in the squad — mention it in any channel`, "success");
    } else {
      const created = await api("/api/agents", {
        method: "POST",
        body: JSON.stringify({
          name: $("agent-name").value.trim(),
          project_id: state.projectId,
          wake_email: $("agent-wake-email").value.trim(),
        }),
      });
      closeAgentDialog();
      $("token-value").textContent = created.token;
      $("token-dialog").classList.remove("hidden");
    }
    await loadAgents();
  } catch (error) {
    if (agentDialogKind() === "api") showAgentTestResult(`❌ ${error.message}`, false);
    else showToast(error.message, "error");
  } finally {
    button.disabled = false;
  }
};

async function deleteAgent(agent) {
  const values = await askForm(`Delete ${agent.name}?`, [], "Delete", {
    danger: true,
    note: agent.kind === "api"
      ? `"${agent.name}" and its stored API key will be removed. This cannot be undone.`
      : `"${agent.name}" will be removed and its token will stop working. This cannot be undone.`,
  });
  if (!values) return;
  try {
    await api(`/api/agents/${agent.id}`, { method: "DELETE" });
    await loadAgents();
  } catch (error) { showToast(error.message, "error"); }
}

$("new-agent").onclick = () => {
  if (!state.projectId) return showToast("Create or pick a project first.", "error");
  openAgentDialog();
};

$("token-copy").onclick = async () => {
  await navigator.clipboard.writeText($("token-value").textContent).catch(() => {});
  $("token-copy").textContent = "Copied";
  setTimeout(() => { $("token-copy").textContent = "Copy token"; }, 1500);
};
$("token-close").onclick = () => $("token-dialog").classList.add("hidden");

// ------------------------------------------- right panel sections (v0.8.8)
// Tasks and Agents are independent sections with their own scroll
// areas; either header collapses its section (remembered), so a
// long task list can never push the agents off-screen.
function setupPanelSection(toggleId, sectionId, storageKey, label) {
  const toggle = $(toggleId);
  const section = $(sectionId);
  const apply = (collapsed) => {
    section.classList.toggle("collapsed", collapsed);
    toggle.setAttribute("aria-expanded", String(!collapsed));
    toggle.title = `${collapsed ? "Expand" : "Collapse"} ${label}`;
  };
  apply(localStorage.getItem(storageKey) === "1");
  toggle.onclick = () => {
    const collapsed = !section.classList.contains("collapsed");
    apply(collapsed);
    localStorage.setItem(storageKey, collapsed ? "1" : "0");
  };
}
setupPanelSection("toggle-tasks", "tasks-section", "devsquad-tasks-collapsed", "tasks");
setupPanelSection("toggle-agents", "agents-section", "devsquad-agents-collapsed", "agents");

// ------------------------------------------------------------- drawers (small screens)

$("toggle-sidebar").onclick = () => {
  $("sidebar").classList.toggle("open");
  $("panel").classList.remove("open");
};
$("toggle-panel").onclick = () => {
  $("panel").classList.toggle("open");
  $("sidebar").classList.remove("open");
};

// ------------------------------------------------- search, pins, selection
// v0.6.1: 🔍 search UI (Ctrl+K), 📌 pinned bar/list, and the
// selected-text Ask/Quote/Copy toolbar (like Muse chat).

function escapeHtmlText(text) {
  return String(text ?? "").replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  }[c]));
}

// Escape text, wrapping case-insensitive query matches in <mark>.
// Pure (no DOM), unit-tested.
function highlightText(text, query) {
  const q = String(query || "").trim();
  const raw = String(text ?? "");
  if (!q) return escapeHtmlText(raw);
  const lower = raw.toLowerCase();
  const needle = q.toLowerCase();
  let out = "";
  let at = 0;
  for (;;) {
    const found = lower.indexOf(needle, at);
    if (found === -1) break;
    out += escapeHtmlText(raw.slice(at, found));
    out += `<mark>${escapeHtmlText(raw.slice(found, found + q.length))}</mark>`;
    at = found + q.length;
  }
  return out + escapeHtmlText(raw.slice(at));
}

// Markdown blockquote with author attribution for a selection.
// Pure, unit-tested. With askName, prefixes "@Name" so sending
// triggers that API assistant with the quoted context.
function quoteSelectionText(author, text, askName) {
  const quoted = String(text || "").trim().split("\n")
    .map((line) => `> ${line}`).join("\n");
  const attribution = `> — **${author}**`;
  const block = `${quoted}\n${attribution}`;
  return askName ? `@${askName}\n${block}\n\n` : `${block}\n\n`;
}

function updatePinnedBar() {
  const bar = $("pinned-bar");
  const channel = state.channels.find((c) => c.id === state.channelId);
  const count = channel?.pinned_count || 0;
  if (!channel || count === 0) {
    bar.classList.add("hidden");
    bar.textContent = "";
    return;
  }
  bar.textContent = `📌 ${count} pinned message${count === 1 ? "" : "s"} in #${channel.name} — tap to view`;
  bar.classList.remove("hidden");
}

async function togglePin(message) {
  try {
    const result = await api(`/api/messages/${message.id}/pin`, {
      method: "POST",
      body: JSON.stringify({ pinned: !message.pinned }),
    });
    message.pinned = result.pinned;
    message.pinned_by = result.pinned ? "You" : "";
    messagesBox.querySelector(`[data-message-id="${message.id}"]`)
      ?.replaceWith(messageNode(message, false));
    state.channelsSignature = "";
    await refreshChannels();
    showToast(result.pinned ? "📌 Message pinned" : "Message unpinned", "success");
  } catch (error) { showToast(error.message, "error"); }
}

async function openPinnedList() {
  if (!state.channelId) return;
  const channelId = state.channelId;
  try {
    const { pinned } = await api(`/api/channels/${channelId}/pinned`);
    const list = $("pinned-list");
    list.innerHTML = "";
    if (!pinned || pinned.length === 0) {
      list.innerHTML = '<div class="empty-note">No pinned messages in this channel yet. Hover a message and tap 📌.</div>';
    }
    for (const message of pinned || []) {
      const item = document.createElement("div");
      item.className = "search-result";
      const snippet = String(message.body || "").replace(/\s+/g, " ").slice(0, 220);
      item.innerHTML = `
        ${avatarHtml(message.author_name, message.author_type, false)}
        <div class="search-result-main">
          <div class="meta"><span class="author" style="color:${profileFor(message.author_name, message.author_type).text}">${escapeHtml(message.author_name)}</span>
          <span class="time">${formatTime(message.created_at)}</span>
          <span class="time">pinned by ${escapeHtml(message.pinned_by || "?")}</span></div>
          <div class="search-snippet">${escapeHtml(snippet)}</div>
        </div>
        <button type="button" class="pinned-unpin" title="Unpin">Unpin</button>`;
      item.onclick = () => {
        $("pinned-dialog").classList.add("hidden");
        jumpToMessage(message.id);
      };
      item.querySelector(".pinned-unpin").onclick = async (event) => {
        event.stopPropagation();
        state.messagesById[message.id] = message;
        await togglePin(message);
        openPinnedList();
      };
      list.appendChild(item);
    }
    $("pinned-dialog").classList.remove("hidden");
  } catch (error) { showToast(error.message, "error"); }
}
$("pinned-bar").onclick = openPinnedList;
$("pinned-close").onclick = () => $("pinned-dialog").classList.add("hidden");

// --- search dialog
let searchTimer = null;
function openSearch() {
  if (!state.projectId) return showToast("Pick a project first.", "error");
  const select = $("search-channel");
  select.innerHTML = '<option value="">All channels</option>'
    + state.channels.map((c) =>
      `<option value="${c.id}"${c.id === state.channelId ? " selected" : ""}>#${escapeHtml(c.name)}</option>`).join("");
  $("search-dialog").classList.remove("hidden");
  $("search-query").focus();
  $("search-query").select();
  runSearch();
}
function closeSearch() {
  $("search-dialog").classList.add("hidden");
  input.focus();
}
async function runSearch() {
  const q = $("search-query").value.trim();
  const box = $("search-results");
  if (!q) {
    box.innerHTML = '<div class="empty-note">Type to search every message in this project.</div>';
    return;
  }
  const params = new URLSearchParams({ q });
  const channelId = $("search-channel").value;
  const author = $("search-author").value.trim();
  if (channelId) params.set("channel_id", channelId);
  if (author) params.set("author", author);
  try {
    const { results } = await api(`/api/projects/${state.projectId}/search?${params}`);
    if ($("search-query").value.trim() !== q) return; // stale response
    box.innerHTML = "";
    if (!results || results.length === 0) {
      box.innerHTML = '<div class="empty-note">No messages match.</div>';
      return;
    }
    for (const hit of results) {
      const item = document.createElement("button");
      item.type = "button";
      item.className = "search-result";
      const snippet = String(hit.body || "").replace(/\s+/g, " ").slice(0, 300);
      item.innerHTML = `
        ${avatarHtml(hit.author_name, hit.author_type, false)}
        <div class="search-result-main">
          <div class="meta"><span class="author" style="color:${profileFor(hit.author_name, hit.author_type).text}">${escapeHtml(hit.author_name)}</span>
          <span class="time">#${escapeHtml(hit.channel_name)} · ${formatTime(hit.created_at)}${hit.pinned ? " · 📌" : ""}</span></div>
          <div class="search-snippet">${highlightText(snippet, q)}</div>
        </div>`;
      item.onclick = async () => {
        closeSearch();
        if (hit.channel_id !== state.channelId) await openChannel(hit.channel_id);
        jumpToMessage(hit.id);
      };
      box.appendChild(item);
    }
  } catch (error) {
    box.innerHTML = `<div class="empty-note">${escapeHtml(error.message)}</div>`;
  }
}
$("open-search").onclick = openSearch;
$("search-close").onclick = closeSearch;
for (const id of ["search-query", "search-author"]) {
  $(id).addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(runSearch, 250);
  });
}
$("search-channel").addEventListener("change", runSearch);
document.addEventListener("keydown", (event) => {
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "k") {
    event.preventDefault();
    openSearch();
  } else if (event.key === "Escape") {
    if (!$("search-dialog").classList.contains("hidden")) closeSearch();
    $("pinned-dialog").classList.add("hidden");
    hideSelectionToolbar();
  }
});

// --- selected-text Ask / Quote / Copy
const selectionState = { text: "", author: "" };
function apiAssistantName() {
  const apiAgents = state.agents.filter((a) => a.member && a.kind === "api");
  return (apiAgents.find((a) => a.name.toLowerCase() === "nova") || apiAgents[0])?.name || null;
}
function hideSelectionToolbar() {
  $("selection-toolbar").classList.add("hidden");
  selectionState.text = "";
}
function showSelectionToolbar() {
  const selection = window.getSelection();
  const text = selection ? selection.toString().trim() : "";
  if (!selection || selection.isCollapsed || text.length < 2) return hideSelectionToolbar();
  const anchor = selection.anchorNode?.parentElement?.closest?.(".message[data-message-id]");
  const focus = selection.focusNode?.parentElement?.closest?.(".message[data-message-id]");
  const node = anchor || focus;
  if (!node || !messagesBox.contains(node)) return hideSelectionToolbar();
  const message = state.messagesById[node.dataset.messageId];
  if (!message || message.deleted) return hideSelectionToolbar();
  selectionState.text = text.slice(0, 2000);
  selectionState.author = message.author_name;
  const askName = apiAssistantName();
  const askButton = $("selection-ask");
  askButton.textContent = askName ? `Ask @${askName}` : "";
  askButton.classList.toggle("hidden", !askName);
  const rect = selection.getRangeAt(0).getBoundingClientRect();
  const toolbar = $("selection-toolbar");
  toolbar.classList.remove("hidden");
  const width = toolbar.offsetWidth || 220;
  const left = Math.min(
    Math.max(8, rect.left + rect.width / 2 - width / 2),
    window.innerWidth - width - 8);
  const top = rect.top > 56 ? rect.top - 48 : rect.bottom + 8;
  toolbar.style.left = `${left}px`;
  toolbar.style.top = `${top}px`;
}
let selectionTimer = null;
document.addEventListener("selectionchange", () => {
  clearTimeout(selectionTimer);
  selectionTimer = setTimeout(showSelectionToolbar, 180);
});
messagesBox.addEventListener("scroll", hideSelectionToolbar, { passive: true });
document.addEventListener("mousedown", (event) => {
  if (!event.target.closest("#selection-toolbar")) hideSelectionToolbar();
});
function insertIntoComposer(text) {
  const existing = input.value;
  input.value = existing.trim() ? `${existing.replace(/\s+$/, "")}\n\n${text}` : text;
  hideSelectionToolbar();
  window.getSelection()?.removeAllRanges();
  autoResizeComposer();
  input.focus();
  input.setSelectionRange(input.value.length, input.value.length);
}
$("selection-ask").onclick = () => {
  const askName = apiAssistantName();
  if (!askName || !selectionState.text) return;
  insertIntoComposer(quoteSelectionText(selectionState.author, selectionState.text, askName));
  showToast(`Type your question, then send — @${askName} gets the quote`);
};
$("selection-quote").onclick = () => {
  if (!selectionState.text) return;
  insertIntoComposer(quoteSelectionText(selectionState.author, selectionState.text, null));
};
$("selection-copy").onclick = async () => {
  const text = selectionState.text;
  hideSelectionToolbar();
  try { await navigator.clipboard.writeText(text); } catch (_) { /* clipboard unavailable */ }
  showToast("Selection copied", "success");
};

// ---------------------------------------------------------------------- start

(async () => {
  try {
    await loadProjects();
    if (state.projects.length > 0) await openProject(state.projects[0].id);
  } catch (error) {
    showToast(`Could not load DevSquad: ${error.message}`, "error");
  }
  // Poll for new messages, channels (unread badges), tasks and
  // agent activity. Cheap by design: never overlapping, fetches in
  // parallel, and each loader early-returns without touching the
  // DOM when nothing changed. While the tab is hidden only the
  // channels refresh runs (one tiny local request, further
  // throttled by the browser) so unread badges and the tab title
  // stay current; messages in the open channel then count as
  // unread until the tab is visible again.
  let polling = false;
  let pollTick = 0;
  async function poll() {
    if (polling) return;
    polling = true;
    pollTick += 1;
    try {
      if (document.hidden) {
        await refreshChannels();
      } else {
        // Cadence split (v0.8.2): tasks/agents every 3rd idle tick.
        const slow = state.presence.length > 0 || pollTick % 3 === 1;
        await Promise.all([
          loadMessages(), refreshChannels(), loadPresence(),
          ...(slow ? [loadTasks(), loadAgents()] : []),
        ]);
      }
    } catch (_) {
      // Server briefly unreachable; try again next tick.
    } finally {
      polling = false;
    }
  }
  // 500ms presence-only while a reply streams in, 1.5s while
  // someone is thinking/typing, cheap 4s cadence when idle.
  (async function pollLoop() {
    const streaming = !document.hidden
      && state.presence.some((row) => row.partial && row.partial.trim());
    if (streaming) {
      try { await Promise.all([loadPresence(), loadMessages()]); } catch (_) {}
      setTimeout(pollLoop, 500);
      return;
    }
    await poll();
    const active = !document.hidden && state.presence.length > 0;
    setTimeout(pollLoop, active ? 1500 : 4000);
  })();
  // Coming back to the tab: refresh now; the open channel reads.
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden) poll();
  });
})();

// ------------------------------------------------- a11y/mobile (v0.8.3)
// Dialog focus trap: watch overlays, focus first control on open,
// trap Tab inside, return focus to the opener on close.
(function dialogA11y() {
  let lastFocused = null;
  const focusables = (box) => [...box.querySelectorAll(
    'button:not([disabled]), input:not([disabled]), select, textarea, a[href], [tabindex]:not([tabindex="-1"])')]
    .filter((el) => el.offsetParent !== null);
  const observer = new MutationObserver((mutations) => {
    for (const mutation of mutations) {
      const overlay = mutation.target;
      if (!overlay.classList?.contains("overlay")) continue;
      if (!overlay.classList.contains("hidden")) {
        lastFocused = document.activeElement;
        const box = overlay.querySelector(".dialog-box");
        const first = box && focusables(box)[0];
        if (first) setTimeout(() => first.focus(), 30);
      } else if (lastFocused?.focus) {
        lastFocused.focus();
        lastFocused = null;
      }
    }
  });
  document.querySelectorAll(".overlay").forEach((overlay) =>
    observer.observe(overlay, { attributes: true, attributeFilter: ["class"] }));
  document.addEventListener("keydown", (event) => {
    if (event.key !== "Tab") return;
    const open = document.querySelector(".overlay:not(.hidden) .dialog-box");
    if (!open) return;
    const items = focusables(open);
    if (items.length === 0) return;
    const first = items[0], last = items[items.length - 1];
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault(); last.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault(); first.focus();
    }
  });
  // Settings sections collapse/expand from their headings.
  document.querySelectorAll("#settings-form .settings-subtitle").forEach((heading) => {
    heading.setAttribute("role", "button");
    heading.setAttribute("tabindex", "0");
    heading.setAttribute("aria-expanded", "true");
    const toggle = () => {
      const expanded = heading.getAttribute("aria-expanded") !== "true";
      heading.setAttribute("aria-expanded", String(expanded));
      let node = heading.nextElementSibling;
      while (node && !node.classList.contains("settings-subtitle")
          && !node.classList.contains("dialog-actions")) {
        node.classList.toggle("hidden", !expanded);
        node = node.nextElementSibling;
      }
    };
    heading.addEventListener("click", toggle);
    heading.addEventListener("keydown", (event) => {
      if (event.key === "Enter" || event.key === " ") { event.preventDefault(); toggle(); }
    });
  });
})();
