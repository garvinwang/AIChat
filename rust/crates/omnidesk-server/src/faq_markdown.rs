//! Port of apps/api/src/lib/faq-markdown.ts (renderSafeMarkdownWithToc).

use crate::util::js_slice;
use fancy_regex::{Captures, Regex};
use serde_json::{json, Value};
use std::sync::OnceLock;

pub fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn replace_all<F: Fn(&Captures) -> String>(input: &str, re: &Regex, f: F) -> String {
    let mut out = String::new();
    let mut last = 0usize;
    for cap in re.captures_iter(input).flatten() {
        let Some(m) = cap.get(0) else { continue };
        out.push_str(&input[last..m.start()]);
        out.push_str(&f(&cap));
        last = m.end();
    }
    out.push_str(&input[last..]);
    out
}

fn render_inline_markdown(escaped_line: &str) -> String {
    static CODE_RE: OnceLock<Regex> = OnceLock::new();
    static BOLD_RE: OnceLock<Regex> = OnceLock::new();
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    let code_re = CODE_RE.get_or_init(|| Regex::new(r"`([^`]+)`").expect("regex"));
    let bold_re = BOLD_RE.get_or_init(|| Regex::new(r"\*\*([^*]+)\*\*").expect("regex"));
    let link_re =
        LINK_RE.get_or_init(|| Regex::new(r"\[([^\]]+)\]\(((?:https?://|/)[^\s)]+)\)").expect("regex"));

    let out = replace_all(escaped_line, code_re, |cap| {
        format!("<code>{}</code>", cap.get(1).map(|m| m.as_str()).unwrap_or(""))
    });
    let out = replace_all(&out, bold_re, |cap| {
        format!("<strong>{}</strong>", cap.get(1).map(|m| m.as_str()).unwrap_or(""))
    });
    replace_all(&out, link_re, |cap| {
        let label = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let url = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let safe_url = url.replace('"', "&quot;");
        let external = safe_url.starts_with("http://") || safe_url.starts_with("https://");
        if external {
            format!("<a href=\"{safe_url}\" target=\"_blank\" rel=\"noopener noreferrer\">{label}</a>")
        } else {
            format!("<a href=\"{safe_url}\">{label}</a>")
        }
    })
}

/// Returns `(html, toc)` where toc items are `{id, level, text}`.
pub fn render_safe_markdown_with_toc(markdown: &str) -> (String, Vec<Value>) {
    static H_RE: OnceLock<Regex> = OnceLock::new();
    static UL_RE: OnceLock<Regex> = OnceLock::new();
    static OL_RE: OnceLock<Regex> = OnceLock::new();
    let h_re = H_RE.get_or_init(|| Regex::new(r"^(#{1,4})\s+(.+)$").expect("regex"));
    let ul_re = UL_RE.get_or_init(|| Regex::new(r"^(?:[-*•])\s+(.+)$").expect("regex"));
    let ol_re = OL_RE.get_or_init(|| Regex::new(r"^\d+\.\s+(.+)$").expect("regex"));
    static LANG_RE: OnceLock<Regex> = OnceLock::new();
    let lang_re = LANG_RE.get_or_init(|| Regex::new(r"[^a-zA-Z0-9_+-]").expect("regex"));

    let normalized = markdown.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut html: Vec<String> = Vec::new();
    let mut toc: Vec<Value> = Vec::new();
    let mut in_ul = false;
    let mut in_ol = false;
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_lines: Vec<String> = Vec::new();
    let mut heading_seq = 0i32;

    fn close_lists(html: &mut Vec<String>, in_ul: &mut bool, in_ol: &mut bool) {
        if *in_ul {
            html.push("</ul>".to_string());
            *in_ul = false;
        }
        if *in_ol {
            html.push("</ol>".to_string());
            *in_ol = false;
        }
    }

    fn flush_code(
        html: &mut Vec<String>,
        code_lang: &mut String,
        code_lines: &mut Vec<String>,
        in_code: &mut bool,
        lang_re: &Regex,
    ) {
        let safe_lang = js_slice(&lang_re.replace_all(code_lang, ""), 24);
        let lang_attr = if safe_lang.is_empty() {
            String::new()
        } else {
            format!(" data-lang=\"{}\"", escape_html(&safe_lang))
        };
        html.push(format!(
            "<pre{lang_attr}><code>{}</code></pre>",
            escape_html(&code_lines.join("\n"))
        ));
        *in_code = false;
        *code_lang = String::new();
        *code_lines = Vec::new();
    }

    for raw_line in lines {
        let trimmed = raw_line.trim();

        if trimmed.starts_with("```") {
            close_lists(&mut html, &mut in_ul, &mut in_ol);
            if !in_code {
                in_code = true;
                code_lang = trimmed[3..]
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
                code_lines = Vec::new();
            } else {
                flush_code(&mut html, &mut code_lang, &mut code_lines, &mut in_code, lang_re);
            }
            continue;
        }

        if in_code {
            code_lines.push(raw_line.to_string());
            continue;
        }

        if trimmed.is_empty() {
            close_lists(&mut html, &mut in_ul, &mut in_ol);
            continue;
        }

        if let Ok(Some(caps)) = h_re.captures(trimmed) {
            close_lists(&mut html, &mut in_ul, &mut in_ol);
            let hashes = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let level = hashes.len().clamp(2, 4);
            let raw_text = caps.get(2).map(|m| m.as_str()).unwrap_or("").trim();
            heading_seq += 1;
            let anchor_id = format!("sec-{heading_seq}");
            if level <= 3 {
                let text = raw_text.replace(['`', '*'], "").trim().to_string();
                toc.push(json!({"id": anchor_id, "level": level, "text": text}));
            }
            html.push(format!(
                "<h{level} id=\"{anchor_id}\">{}</h{level}>",
                render_inline_markdown(&escape_html(raw_text))
            ));
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("> ") {
            close_lists(&mut html, &mut in_ul, &mut in_ol);
            html.push(format!(
                "<blockquote>{}</blockquote>",
                render_inline_markdown(&escape_html(rest))
            ));
            continue;
        }

        if let Ok(Some(caps)) = ul_re.captures(trimmed) {
            if in_ol {
                html.push("</ol>".to_string());
                in_ol = false;
            }
            if !in_ul {
                html.push("<ul>".to_string());
                in_ul = true;
            }
            let text = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            html.push(format!(
                "<li>{}</li>",
                render_inline_markdown(&escape_html(text))
            ));
            continue;
        }

        if let Ok(Some(caps)) = ol_re.captures(trimmed) {
            if in_ul {
                html.push("</ul>".to_string());
                in_ul = false;
            }
            if !in_ol {
                html.push("<ol>".to_string());
                in_ol = true;
            }
            let text = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            html.push(format!(
                "<li>{}</li>",
                render_inline_markdown(&escape_html(text))
            ));
            continue;
        }

        close_lists(&mut html, &mut in_ul, &mut in_ol);
        html.push(format!(
            "<p>{}</p>",
            render_inline_markdown(&escape_html(trimmed))
        ));
    }

    if in_code {
        flush_code(&mut html, &mut code_lang, &mut code_lines, &mut in_code, lang_re);
    }
    close_lists(&mut html, &mut in_ul, &mut in_ol);
    (html.join("\n"), toc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_toc_code_and_lists() {
        let md = "## 核心结论\n\n支持自动更新。\n\n### 传递自定义业务上下文\n\n```javascript\nwindow.OmniDesk?.setContext({ pageType: 'project' });\n```\n\n- 项一\n- 项二\n\n1. 第一\n2. 第二\n\n> 引用";
        let (html, toc) = render_safe_markdown_with_toc(md);
        assert_eq!(toc.len(), 2);
        assert_eq!(toc[0]["id"], "sec-1");
        assert_eq!(toc[0]["text"], "核心结论");
        assert!(html.contains("<h2 id=\"sec-1\">核心结论</h2>"));
        assert!(html.contains("<pre data-lang=\"javascript\"><code>window.OmniDesk?.setContext({ pageType: &#39;project&#39; });</code></pre>"));
        assert!(html.contains("<ul>\n<li>项一</li>"));
        assert!(html.contains("<ol>\n<li>第一</li>"));
        assert!(html.contains("<blockquote>引用</blockquote>"));
    }

    #[test]
    fn inline_code_bold_and_links() {
        let (html, _) = render_safe_markdown_with_toc("用 `code` 和 **粗体** 以及 [文档](https://example.com/a)");
        assert!(html.contains("<code>code</code>"));
        assert!(html.contains("<strong>粗体</strong>"));
        assert!(html.contains("<a href=\"https://example.com/a\" target=\"_blank\" rel=\"noopener noreferrer\">文档</a>"));
    }
}
