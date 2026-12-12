// Node unit tests for the XSS-safe markdown renderer.
// Run: node --test tests/markdown.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { renderMarkdown } = require("../static/markdown.js");

test("inline formatting", () => {
  const html = renderMarkdown("**bold** *italic* _also_ ~~gone~~ `code **literal**`");
  assert.match(html, /<strong>bold<\/strong>/);
  assert.match(html, /<em>italic<\/em>/);
  assert.match(html, /<em>also<\/em>/);
  assert.match(html, /<del>gone<\/del>/);
  assert.match(html, /<code>code \*\*literal\*\*<\/code>/);
});

test("raw HTML is escaped, never rendered", () => {
  for (const payload of [
    "<script>alert(1)</script>",
    '<img src=x onerror="alert(1)">',
    "<b>not bold</b>",
    '"><svg onload=alert(1)>',
  ]) {
    const html = renderMarkdown(payload);
    assert.ok(!html.includes("<script>"), html);
    assert.ok(!html.includes("<img"), html);
    assert.ok(!html.includes("<svg"), html);
    assert.ok(!html.includes("<b>"), html);
  }
});

test("links http/https only, noopener", () => {
  const html = renderMarkdown(
    "[ok](https://example.com?a=1&b=2) [bad](javascript:alert(1)) [bad2](data:text/html;base64,x)");
  assert.match(html, /href="https:\/\/example\.com\?a=1&amp;b=2"/);
  assert.match(html, /rel="noopener noreferrer"/);
  assert.ok(!html.includes('href="javascript:'), html);
  assert.ok(!html.includes('href="data:'), html);
});

test("autolink trims trailing punctuation", () => {
  const html = renderMarkdown("see https://example.com/path.");
  assert.match(html, /href="https:\/\/example\.com\/path"/);
  assert.ok(html.endsWith(".</p>"), html);
});

test("code block with copy button, contents literal", () => {
  const html = renderMarkdown("```js\nconst x = \"<b>\"; // **not bold**\n```\nafter");
  assert.match(html, /class="code-block"/);
  assert.match(html, /class="code-copy"/);
  assert.match(html, /&lt;b&gt;/);
  assert.ok(!html.includes("<strong>not bold</strong>"), html);
  assert.match(html, /<p class="md-p">after<\/p>/);
});

test("headings, lists, blockquote", () => {
  const html = renderMarkdown("# Title\n- one\n- two **b**\n1. first\n2. second\n> quoted line");
  assert.match(html, /<h4 class="md-heading">Title<\/h4>/);
  assert.match(html, /<ul class="md-list"><li>one<\/li><li>two <strong>b<\/strong><\/li><\/ul>/);
  assert.match(html, /<ol class="md-list"><li>first<\/li><li>second<\/li><\/ol>/);
  assert.match(html, /<blockquote class="md-quote">quoted line<\/blockquote>/);
});

test("mention chips via caller renderer, not in code", () => {
  const html = renderMarkdown("@Nova hi, `@Nova` literal", {
    mentionNames: ["Nova"],
    mentionHtml: (name, matched) => `<span class="mention-chip">@${matched}</span>`,
  });
  assert.equal((html.match(/mention-chip/g) || []).length, 1, html);
  assert.match(html, /<code>@Nova<\/code>/);
});

test("snake_case and multiplication stay literal", () => {
  const html = renderMarkdown("snake_case_name and 2 * 3 * 4");
  assert.ok(!html.includes("<em>"), html);
});

test("paragraphs and line breaks", () => {
  const html = renderMarkdown("line one\nline two\n\nnew para");
  assert.match(html, /<p class="md-p">line one<br>line two<\/p><p class="md-p">new para<\/p>/);
});
