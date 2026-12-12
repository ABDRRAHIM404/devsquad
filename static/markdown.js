// DevSquad markdown renderer (v0.6.0). XSS-safe by construction:
// every raw segment is HTML-escaped BEFORE any transform, code
// spans/blocks and links are lifted out as placeholders so their
// contents are never re-processed, and links only allow http/https.
// Pure function, unit-tested in node (tests/markdown.test.mjs).
//
// Supported: **bold**, *italic* / _italic_, ~~strike~~, `code`,
// ```code blocks``` (with copy button), # headings (small),
// - / * bullet lists, 1. numbered lists, > blockquote,
// [text](https://…) links, bare https:// autolinks, @Agent mention
// chips (via the caller's mention renderer).

(function (global) {
  "use strict";

  function escapeHtml(text) {
    return String(text ?? "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
    }[c]));
  }

  function escapeRegExp(text) {
    return String(text).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  }

  // Inline formatting on one already-plain text run. `ctx` carries
  // placeholders + mention config through recursion (link text).
  function renderInline(text, ctx) {
    let html = escapeHtml(text);

    // Inline code first: contents stay literal.
    html = html.replace(/`([^`\n]+)`/g, (_, code) => ctx.hold(`<code>${code}</code>`));

    // Links [text](url): http/https only, anything else stays text.
    html = html.replace(/\[([^\]\n]+)\]\(([^)\s]+)\)/g, (match, label, url) => {
      const href = url.replace(/&amp;/g, "&");
      if (!/^https?:\/\//i.test(href)) return match;
      const inner = renderInline(label.replace(/&lt;/g, "<").replace(/&gt;/g, ">")
        .replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&amp;/g, "&"), ctx);
      return ctx.hold(
        `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer">${inner}</a>`);
    });

    // Bare autolinks (not inside placeholders, they are tokens now).
    html = html.replace(/(^|[\s(])(https?:\/\/[^\s<]+)/g, (match, before, url) => {
      const trimmed = url.replace(/[.,!?;:)\]]+$/, "");
      const tail = url.slice(trimmed.length);
      const href = trimmed.replace(/&amp;/g, "&");
      return before + ctx.hold(
        `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer">${escapeHtml(href)}</a>`) + tail;
    });

    // Mentions: @Agent chips, longest name first.
    if (ctx.mentionNames.length > 0) {
      const names = [...ctx.mentionNames].sort((a, b) => b.length - a.length);
      for (const name of names) {
        const pattern = new RegExp(
          `(^|[\\s(])@(${escapeRegExp(escapeHtml(name))})(?=$|[\\s.,!?;:)\\]])`, "g");
        html = html.replace(pattern, (match, before, matched) =>
          before + ctx.hold(ctx.mentionHtml(name, matched)));
      }
    }

    html = html
      .replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>")
      .replace(/~~([^~\n]+)~~/g, "<del>$1</del>")
      .replace(/(^|[^*\w])\*([^\s*][^*\n]*[^\s*]|[^\s*])\*/g, "$1<em>$2</em>")
      .replace(/(^|[^\w])_([^\s_][^_\n]*[^\s_]|[^\s_])_/g, "$1<em>$2</em>");
    return html;
  }

  function renderMarkdown(text, options = {}) {
    const placeholders = [];
    const ctx = {
      mentionNames: options.mentionNames || [],
      mentionHtml: options.mentionHtml
        || ((name, matched) => `<span class="mention-chip">@${matched}</span>`),
      hold(html) {
        placeholders.push(html);
        return `\u0000${placeholders.length - 1}\u0000`;
      },
    };

    const source = String(text ?? "").replace(/\r\n?/g, "\n");

    // Fenced code blocks out first (block-level placeholders).
    const blocks = [];
    let rest = source.replace(/```([^\n`]*)\n([\s\S]*?)(?:```|$)/g, (_, lang, code) => {
      const label = escapeHtml(String(lang).trim().slice(0, 24));
      blocks.push(
        `<div class="code-block">${label ? `<span class="code-lang">${label}</span>` : ""}` +
        `<button type="button" class="code-copy" title="Copy code">Copy</button>` +
        `<pre><code>${escapeHtml(code.replace(/\n$/, ""))}</code></pre></div>`);
      return `\n\u0001${blocks.length - 1}\u0001\n`;
    });

    const out = [];
    const lines = rest.split("\n");
    let i = 0;
    const isBlank = (line) => line.trim() === "";
    while (i < lines.length) {
      const line = lines[i];
      if (isBlank(line)) { i += 1; continue; }

      const blockRef = line.trim().match(/^\u0001(\d+)\u0001$/);
      if (blockRef) { out.push(blocks[Number(blockRef[1])]); i += 1; continue; }

      const heading = line.match(/^(#{1,3})\s+(.*)$/);
      if (heading) {
        const level = heading[1].length + 3; // h4-h6: small in chat
        out.push(`<h${level} class="md-heading">${renderInline(heading[2], ctx)}</h${level}>`);
        i += 1;
        continue;
      }

      if (/^>\s?/.test(line)) {
        const quoted = [];
        while (i < lines.length && /^>\s?/.test(lines[i])) {
          quoted.push(lines[i].replace(/^>\s?/, ""));
          i += 1;
        }
        out.push(`<blockquote class="md-quote">${renderInline(quoted.join("\n"), ctx).replace(/\n/g, "<br>")}</blockquote>`);
        continue;
      }

      if (/^\s*[-*]\s+/.test(line)) {
        const items = [];
        while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
          items.push(`<li>${renderInline(lines[i].replace(/^\s*[-*]\s+/, ""), ctx)}</li>`);
          i += 1;
        }
        out.push(`<ul class="md-list">${items.join("")}</ul>`);
        continue;
      }

      if (/^\s*\d+[.)]\s+/.test(line)) {
        const items = [];
        while (i < lines.length && /^\s*\d+[.)]\s+/.test(lines[i])) {
          items.push(`<li>${renderInline(lines[i].replace(/^\s*\d+[.)]\s+/, ""), ctx)}</li>`);
          i += 1;
        }
        out.push(`<ol class="md-list">${items.join("")}</ol>`);
        continue;
      }

      // Paragraph: consecutive plain lines, <br> between them.
      const para = [];
      while (i < lines.length && !isBlank(lines[i])
        && !/^\u0001\d+\u0001$/.test(lines[i].trim())
        && !/^(#{1,3})\s+/.test(lines[i])
        && !/^>\s?/.test(lines[i])
        && !/^\s*[-*]\s+/.test(lines[i])
        && !/^\s*\d+[.)]\s+/.test(lines[i])) {
        para.push(renderInline(lines[i], ctx));
        i += 1;
      }
      if (para.length > 0) out.push(`<p class="md-p">${para.join("<br>")}</p>`);
    }

    let html = out.join("");
    html = html.replace(/\u0000(\d+)\u0000/g, (_, index) => placeholders[Number(index)] ?? "");
    return html;
  }

  global.renderMarkdown = renderMarkdown;
  global.escapeHtmlMarkdown = escapeHtml;
  if (typeof module !== "undefined" && module.exports) {
    module.exports = { renderMarkdown, escapeHtml };
  }
})(typeof window !== "undefined" ? window : globalThis);
