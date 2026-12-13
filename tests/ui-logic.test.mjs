// Node tests for pure UI helpers in static/app.js (search highlight,
// selected-text quote). The functions are extracted from app.js so
// the shipped code itself is what gets tested.
// Run: node --test tests/ui-logic.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const source = readFileSync(new URL("../static/app.js", import.meta.url), "utf8");
function extract(name) {
  const start = source.indexOf(`function ${name}(`);
  assert.ok(start >= 0, `${name} exists in app.js`);
  let depth = 0;
  for (let i = source.indexOf("{", start); i < source.length; i++) {
    if (source[i] === "{") depth++;
    if (source[i] === "}" && --depth === 0) return source.slice(start, i + 1);
  }
  throw new Error(`unterminated ${name}`);
}
const factory = new Function(
  `${extract("escapeHtmlText")}\n${extract("highlightText")}\n${extract("quoteSelectionText")}\n${extract("toastVariant")}\n${extract("resolveTheme")}\n${extract("sameDay")}\n${extract("isGrouped")}\n${extract("dateLabel")}\n${extract("shouldKeepBottomPin")}\n` +
  "return { highlightText, quoteSelectionText, toastVariant, resolveTheme, isGrouped, dateLabel, shouldKeepBottomPin };");
const { highlightText, quoteSelectionText, toastVariant, resolveTheme, isGrouped, dateLabel, shouldKeepBottomPin } = factory();

test("highlight wraps matches and escapes HTML", () => {
  assert.equal(
    highlightText("Alsa <b>2017</b> stops, ALSA again", "alsa"),
    "<mark>Alsa</mark> &lt;b&gt;2017&lt;/b&gt; stops, <mark>ALSA</mark> again");
  assert.equal(highlightText("<script>x</script>", "script"),
    "&lt;<mark>script</mark>&gt;x&lt;/<mark>script</mark>&gt;");
  assert.equal(highlightText("plain", ""), "plain");
  assert.equal(highlightText("a+b aab", "a+b"), "<mark>a+b</mark> aab");
});

test("quote selection format with attribution and ask mention", () => {
  assert.equal(
    quoteSelectionText("Instinct", "41 lines confirmed\nL95 is 4 MAD", "Nova"),
    "@Nova\n> 41 lines confirmed\n> L95 is 4 MAD\n> — **Instinct**\n\n");
  assert.equal(
    quoteSelectionText("Astro", "  one line  ", null),
    "> one line\n> — **Astro**\n\n");
});

test("search/pins/selection/streaming assets are wired", () => {
  for (const needle of [
    "open-search", "search-dialog", "pinned-bar", "pinned-dialog",
    "selection-toolbar", "selection-ask", "stream-cursor",
    "highlightText", "quoteSelectionText", "togglePin",
    "row.partial", "ctrlKey",
  ]) {
    assert.ok(source.includes(needle) ||
      readFileSync(new URL("../static/index.html", import.meta.url), "utf8").includes(needle) ||
      readFileSync(new URL("../static/style.css", import.meta.url), "utf8").includes(needle),
      needle);
  }
});

test("toast variants: success/error/info, unknown falls back to info", () => {
  assert.equal(toastVariant("success"), "success");
  assert.equal(toastVariant("error"), "error");
  assert.equal(toastVariant("info"), "info");
  assert.equal(toastVariant(undefined), "info");
  assert.equal(toastVariant("banana"), "info");
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  for (const cls of ["#toast.toast-success", "#toast.toast-error", "#toast.toast-info"])
    assert.ok(css.includes(cls), cls);
  // Success call sites are green, failures red.
  assert.ok(source.includes('showToast("Message copied", "success")'));
  assert.ok(source.includes('showToast(error.message, "error")'));
});

test("theme resolve + tokens + svg icons + datalist (v0.8.0)", () => {
  assert.equal(resolveTheme("light", true), "light");
  assert.equal(resolveTheme("dark", false), "dark");
  assert.equal(resolveTheme("system", true), "dark");
  assert.equal(resolveTheme("system", false), "light");
  assert.equal(resolveTheme("banana", true), "dark");
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  const html = readFileSync(new URL("../static/index.html", import.meta.url), "utf8");
  for (const needle of ["--accent:#7C3AED", "--accent:#A78BFA", '[data-theme="dark"]', ":focus-visible"])
    assert.ok(css.includes(needle), needle);
  assert.ok(html.includes('id="settings-theme"'));
  assert.ok(html.includes("<svg"));
  assert.ok(!html.includes("gpt-oss-20b") && !html.includes("nemotron-3-super"));
  assert.ok(html.includes("nemotron-3.5-lightning-30b-a3b"));
  assert.ok(html.includes("minimaxai/minimax-m3.1-flash"));
});

test("grouping + date labels (v0.8.1)", () => {
  const base = { author_name: "Nova", author_type: "agent", created_at: 1797130000 };
  assert.equal(isGrouped(base, { ...base, created_at: base.created_at + 120 }), true);
  assert.equal(isGrouped(base, { ...base, created_at: base.created_at + 301 }), false);
  assert.equal(isGrouped(base, { ...base, author_name: "Astro", created_at: base.created_at + 60 }), false);
  assert.equal(isGrouped(base, { ...base, created_at: base.created_at + 60, reply: { id: 1 } }), false);
  assert.equal(isGrouped(null, base), false);
  assert.equal(dateLabel(1797130000, 1797130000), "Today");
  assert.equal(dateLabel(1797130000 - 86400, 1797130000), "Yesterday");
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  assert.ok(css.includes("max-width:760px") && css.includes(".date-separator"));
});

test("optimisation assets (v0.8.2)", () => {
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  assert.ok(css.includes("content-visibility:auto"));
  assert.ok(source.includes("streamBodyHtml"));
  assert.ok(source.includes("data-channel-id") || source.includes("dataset.channelId"));
  assert.ok(source.includes("pollTick % 3"));
});

test("a11y/mobile assets (v0.8.3)", () => {
  const html = readFileSync(new URL("../static/index.html", import.meta.url), "utf8");
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  assert.ok((html.match(/aria-modal="true"/g) || []).length >= 6);
  assert.ok(html.includes('aria-live="polite"'));
  assert.ok(source.includes("dialogA11y"));
  assert.ok(css.includes("env(safe-area-inset-bottom)"));
  assert.ok(css.includes("min-height:40px"));
});

test("mention dropdown click selects (delegated pointerdown, no hover re-render)", () => {
  // Regression 13 Dec: mouseenter re-rendered the dropdown and
  // destroyed the item under the cursor, so click never picked.
  assert.ok(source.includes('$("mention-dropdown").addEventListener("pointerdown"'));
  assert.ok(source.includes("event.preventDefault(); // keep composer focus/caret"));
  assert.ok(source.includes("item.dataset.index = index"));
  assert.ok(!source.includes('item.addEventListener("mouseenter"'));
  assert.ok(!source.includes('item.addEventListener("mousedown"'));
});

test("visual fixes v0.8.5: pill unclipped, send centered, chips readable", () => {
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  assert.ok(css.includes(".message-actions{top:-18px;right:12px;z-index:20}"));
  assert.ok(css.includes("content-visibility:visible;z-index:6"));
  assert.ok(css.includes("#send-button{display:flex;align-items:center;justify-content:center;"));
  assert.ok(css.includes("#send-button .icon{display:block"));
  assert.ok(css.includes(".mention-chip{background:var(--accent-soft);color:var(--accent);"));
  assert.ok(!source.includes('class="mention-chip" style="background:${profile.gradient}"'));
  assert.ok(source.includes('class="mention-chip" style="--chip:${profile.text}"'));
});

test("channel open pins to latest while layout settles (v0.8.6)", () => {
  const pin = { channelId: 1, cancelled: false };
  assert.equal(shouldKeepBottomPin(pin, 1, false), true);
  assert.equal(shouldKeepBottomPin(pin, 2, false), false); // switched channel
  assert.equal(shouldKeepBottomPin(pin, 1, true), false); // detached jump window
  assert.equal(shouldKeepBottomPin({ ...pin, cancelled: true }, 1, false), false); // user scrolled
  assert.equal(shouldKeepBottomPin(null, 1, false), false);
  // Force-load (open/switch/back-to-latest) pins; jump does not.
  assert.ok(source.includes("if (!state.detached) pinToLatest(channelId)"));
  assert.ok(source.includes("requestAnimationFrame(() => requestAnimationFrame(settle))"));
  assert.ok(source.includes('messagesBox.addEventListener(eventName'));
  assert.ok(source.includes("if (bottomPin && !bottomPin.cancelled) return;"));
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  assert.ok(css.includes("#messages.settling .message{content-visibility:visible}"));
});

test("right panel sections: agents never pushed off-screen (v0.8.8)", () => {
  const html = readFileSync(new URL("../static/index.html", import.meta.url), "utf8");
  const css = readFileSync(new URL("../static/style.css", import.meta.url), "utf8");
  // Two independent sections with collapsible headers + counts.
  for (const needle of ["tasks-section", "agents-section", "toggle-tasks",
    "toggle-agents", "task-count", "agent-count", 'aria-controls="agent-list"'])
    assert.ok(html.includes(needle), needle);
  // Grid row capped at viewport; each list scrolls on its own.
  assert.ok(css.includes("#app{grid-template-rows:minmax(0,1fr)}"));
  assert.ok(css.includes("#tasks-section{flex:1.25 1 0}"));
  assert.ok(css.includes("#agents-section{flex:1 1 0;"));
  assert.ok(css.includes(".panel-section.collapsed .scroll-area{display:none}"));
  assert.ok(css.includes("#task-list,#agent-list{flex:1 1 0;min-height:0;"));
  // Collapse wiring persists per section.
  assert.ok(source.includes("setupPanelSection"));
  assert.ok(source.includes("devsquad-agents-collapsed"));
  assert.ok(source.includes('$("agent-count").textContent'));
  assert.ok(source.includes('$("task-count").textContent'));
});
