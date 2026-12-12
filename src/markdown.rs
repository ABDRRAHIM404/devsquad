//! Server-side markdown for the no-JS portal (v0.6.0), mirroring
//! static/markdown.js: escape first, lift code/links out as
//! placeholders, http/https links only, no raw HTML ever.

use crate::portal::escape;

struct Ctx {
    placeholders: Vec<String>,
}

impl Ctx {
    fn hold(&mut self, html: String) -> String {
        self.placeholders.push(html);
        format!("\u{0}{}\u{0}", self.placeholders.len() - 1)
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace `**x**`-style pairs in escaped text. Content may not
/// contain the delimiter or a newline (chat markdown, not CommonMark).
fn paired(html: &str, delim: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find(delim) {
        let after = &rest[start + delim.len()..];
        match after.find(delim) {
            Some(end) if end > 0 && !after[..end].contains('\n') => {
                out.push_str(&rest[..start]);
                out.push_str(open);
                out.push_str(&after[..end]);
                out.push_str(close);
                rest = &after[end + delim.len()..];
            }
            _ => {
                out.push_str(&rest[..start + delim.len()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Single-char emphasis (*x* / _x_) with word-boundary guards so
/// snake_case and 2*3 stay literal.
fn emphasis(html: &str, delim: char) -> String {
    let chars: Vec<char> = html.chars().collect();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == delim
            && (i == 0 || (!is_word(chars[i - 1]) && chars[i - 1] != delim))
        {
            // Find a closing delimiter with non-empty, single-line content.
            let mut j = i + 1;
            let mut found = None;
            while j < chars.len() && chars[j] != '\n' {
                if chars[j] == delim && j > i + 1
                    && !chars[i + 1].is_whitespace()
                    && !chars[j - 1].is_whitespace()
                {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                out.push_str("<em>");
                out.extend(&chars[i + 1..end]);
                out.push_str("</em>");
                i = end + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn render_inline(text: &str, ctx: &mut Ctx) -> String {
    let mut html = escape(text);

    // Inline code: contents stay literal.
    loop {
        let Some(start) = html.find('`') else { break };
        let after = &html[start + 1..];
        let Some(end) = after.find('`') else { break };
        if end == 0 || after[..end].contains('\n') {
            break;
        }
        let code = after[..end].to_string();
        let token = ctx.hold(format!("<code>{code}</code>"));
        html = format!("{}{}{}", &html[..start], token, &after[end + 1..]);
    }

    // Links [text](url): http/https only.
    loop {
        let Some(open) = html.find('[') else { break };
        let Some(close_rel) = html[open..].find("](") else { break };
        let label_end = open + close_rel;
        let url_start = label_end + 2;
        let Some(url_end_rel) = html[url_start..].find(')') else { break };
        let url_end = url_start + url_end_rel;
        let label = html[open + 1..label_end].to_string();
        let url = html[url_start..url_end].replace("&amp;", "&");
        if label.contains('\n') || url.contains(char::is_whitespace)
            || !(url.to_ascii_lowercase().starts_with("http://")
                || url.to_ascii_lowercase().starts_with("https://"))
        {
            // Not a safe link: leave as text, move past the '['.
            let mut next = html[..open + 1].to_string();
            next.push_str(&html[open + 1..].replacen('[', "\u{2}", 1));
            // Simpler: break to avoid looping on the same bracket by
            // hiding it behind a placeholder of its escaped self.
            let token = ctx.hold("[".to_string());
            html = format!("{}{}{}", &html[..open], token, &html[open + 1..]);
            let _ = next;
            continue;
        }
        let inner = render_inline(&unescape(&label), ctx);
        let token = ctx.hold(format!(
            "<a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{inner}</a>",
            escape(&url)
        ));
        html = format!("{}{}{}", &html[..open], token, &html[url_end + 1..]);
    }

    // Bare autolinks.
    for scheme in ["https://", "http://"] {
        loop {
            let Some(start) = html.find(scheme) else { break };
            let before_ok = start == 0
                || matches!(html[..start].chars().last(), Some(c) if c.is_whitespace() || c == '(');
            if !before_ok {
                break;
            }
            let tail = &html[start..];
            let end = tail
                .find(|c: char| c.is_whitespace() || c == '<')
                .unwrap_or(tail.len());
            let raw = &tail[..end];
            let trimmed = raw.trim_end_matches(['.', ',', '!', '?', ';', ':', ')', ']']);
            let url = trimmed.replace("&amp;", "&");
            let token = ctx.hold(format!(
                "<a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{}</a>",
                escape(&url),
                escape(&url)
            ));
            html = format!(
                "{}{}{}{}",
                &html[..start],
                token,
                &raw[trimmed.len()..],
                &tail[end..]
            );
        }
    }

    html = paired(&html, "**", "<strong>", "</strong>");
    html = paired(&html, "~~", "<del>", "</del>");
    html = emphasis(&html, '*');
    html = emphasis(&html, '_');
    html
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn heading_level(line: &str) -> Option<(usize, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if (1..=3).contains(&hashes) && line[hashes..].starts_with(' ') {
        Some((hashes + 3, line[hashes + 1..].trim_start()))
    } else {
        None
    }
}

fn list_item<'a>(line: &'a str, ordered: bool) -> Option<&'a str> {
    let line = line.trim_start();
    if ordered {
        let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0
            && (line[digits..].starts_with(". ") || line[digits..].starts_with(") "))
        {
            return Some(&line[digits + 2..]);
        }
        None
    } else if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        Some(rest)
    } else {
        None
    }
}

/// Render chat markdown to safe HTML (portal messages, tasks, rules).
pub fn render(text: &str) -> String {
    let mut ctx = Ctx { placeholders: Vec::new() };
    let source = text.replace("\r\n", "\n").replace('\r', "\n");

    // Fenced code blocks first.
    let mut blocks: Vec<String> = Vec::new();
    let mut rest = String::new();
    let mut remaining = source.as_str();
    loop {
        let Some(start) = remaining.find("```") else {
            rest.push_str(remaining);
            break;
        };
        let after = &remaining[start + 3..];
        let Some(newline) = after.find('\n') else {
            rest.push_str(remaining);
            break;
        };
        let lang = after[..newline].trim();
        if lang.contains('`') {
            rest.push_str(&remaining[..start + 3]);
            remaining = after;
            continue;
        }
        let code_start = start + 3 + newline + 1;
        let code_and_tail = &remaining[code_start..];
        let (code, tail) = match code_and_tail.find("```") {
            Some(end) => (&code_and_tail[..end], &code_and_tail[end + 3..]),
            None => (code_and_tail, ""),
        };
        rest.push_str(&remaining[..start]);
        let label: String = lang.chars().take(24).collect();
        blocks.push(format!(
            "<div class=\"code-block\">{}<pre><code>{}</code></pre></div>",
            if label.is_empty() {
                String::new()
            } else {
                format!("<span class=\"code-lang\">{}</span>", escape(&label))
            },
            escape(code.strip_suffix('\n').unwrap_or(code))
        ));
        rest.push_str(&format!("\n\u{1}{}\u{1}\n", blocks.len() - 1));
        remaining = tail;
    }

    let lines: Vec<&str> = rest.split('\n').collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        if let Some(index) = line
            .trim()
            .strip_prefix('\u{1}')
            .and_then(|s| s.strip_suffix('\u{1}'))
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(block) = blocks.get(index) {
                out.push_str(block);
            }
            i += 1;
            continue;
        }
        if let Some((level, heading)) = heading_level(line) {
            out.push_str(&format!(
                "<h{level} class=\"md-heading\">{}</h{level}>",
                render_inline(heading, &mut ctx)
            ));
            i += 1;
            continue;
        }
        if line.starts_with('>') {
            let mut quoted = Vec::new();
            while i < lines.len() && lines[i].starts_with('>') {
                quoted.push(lines[i].trim_start_matches('>').trim_start());
                i += 1;
            }
            out.push_str(&format!(
                "<blockquote class=\"md-quote\">{}</blockquote>",
                render_inline(&quoted.join("\n"), &mut ctx).replace('\n', "<br>")
            ));
            continue;
        }
        if list_item(line, false).is_some() || list_item(line, true).is_some() {
            let ordered = list_item(line, true).is_some() && list_item(line, false).is_none();
            let tag = if ordered { "ol" } else { "ul" };
            out.push_str(&format!("<{tag} class=\"md-list\">"));
            while i < lines.len() {
                match list_item(lines[i], ordered) {
                    Some(item) => {
                        out.push_str(&format!(
                            "<li>{}</li>",
                            render_inline(item, &mut ctx)
                        ));
                        i += 1;
                    }
                    None => break,
                }
            }
            out.push_str(&format!("</{tag}>"));
            continue;
        }
        let mut para = Vec::new();
        while i < lines.len()
            && !lines[i].trim().is_empty()
            && heading_level(lines[i]).is_none()
            && !lines[i].starts_with('>')
            && list_item(lines[i], false).is_none()
            && list_item(lines[i], true).is_none()
            && !lines[i].trim().starts_with('\u{1}')
        {
            para.push(render_inline(lines[i], &mut ctx));
            i += 1;
        }
        if !para.is_empty() {
            out.push_str(&format!("<p class=\"md-p\">{}</p>", para.join("<br>")));
        }
    }

    // Restore placeholders (links/code lifted out of the transforms).
    let mut html = out;
    for (index, placeholder) in ctx.placeholders.iter().enumerate() {
        html = html.replace(&format!("\u{0}{index}\u{0}"), placeholder);
    }
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_escapes() {
        let html = render("**bold** *it* ~~gone~~ `code **x**`");
        assert!(html.contains("<strong>bold</strong>"), "{html}");
        assert!(html.contains("<em>it</em>"));
        assert!(html.contains("<del>gone</del>"));
        assert!(html.contains("<code>code **x**</code>"));

        let html = render("<script>alert(1)</script>");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("&lt;script&gt;"));

        let html = render("[x](javascript:alert(1)) [ok](https://example.com)");
        assert!(!html.contains("href=\"javascript:"), "{html}");
        assert!(html.contains("href=\"https://example.com\""));
        assert!(html.contains("rel=\"noopener noreferrer\""));

        let html = render("# Title\n- one\n- two\n> quoted\n```js\n<b>\n```");
        assert!(html.contains("<h4 class=\"md-heading\">Title</h4>"), "{html}");
        assert!(html.contains("<ul class=\"md-list\"><li>one</li><li>two</li></ul>"));
        assert!(html.contains("<blockquote class=\"md-quote\">quoted</blockquote>"));
        assert!(html.contains("&lt;b&gt;"));
        assert!(!html.contains("<b>"));

        // snake_case stays literal.
        assert!(render("snake_case_name").contains("snake_case_name"));
        assert!(!render("snake_case_name").contains("<em>"));
    }
}
