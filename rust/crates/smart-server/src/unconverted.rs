//! Port of the helpers used by widget.controller from apps/api/src/lib/unconverted-analytics.ts.

use crate::marketing_defaults::DEFAULT_HIGH_INTENT_KEYWORDS;
use crate::util::js_slice;
use fancy_regex::Regex;
use std::sync::OnceLock;

const EXTRA_HIGH_INTENT_WORDS: &[&str] = &["怎么买", "试用", "部署", "企业版"];

pub fn detect_lead_objection_in_text(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(?:不想留|不留电话|不留手机|不方便接|不方便留|别打电话|不要打电话|先发文字|先在线|怕骚扰|先看看|暂不留)")
            .expect("regex")
    });
    re.is_match(text).unwrap_or(false)
}

pub fn detect_high_intent_in_text(text: &str, custom_keywords: Option<&[String]>) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    let mut pool: Vec<String> = Vec::new();
    match custom_keywords {
        Some(kws) if !kws.is_empty() => {
            for k in kws {
                pool.push(k.clone());
            }
        }
        _ => {
            for k in DEFAULT_HIGH_INTENT_KEYWORDS {
                pool.push(k.to_string());
            }
        }
    }
    for w in EXTRA_HIGH_INTENT_WORDS {
        pool.push(w.to_string());
    }
    pool.iter().any(|kw| {
        let clean = kw.trim().to_lowercase();
        !clean.is_empty() && lower.contains(&clean)
    })
}

/// Strict "this conversation itself converted" predicate (ported from
/// `buildDirectConvConvertedSql` in origin/main's unconverted-analytics.ts).
///
/// A conversation counts as directly converted when a valid lead either points at
/// the conversation itself or belongs to the same visitor/site within ±2h and has
/// no explicit conversation, or when the conversation was marked lead_captured
/// without any lead row pointing back at it.
pub fn build_direct_conv_converted_sql(c: &str) -> String {
    format!(
        r#"((
    EXISTS (
      SELECT 1 FROM leads l_dir
      WHERE l_dir.tenant_id = {c}.tenant_id
        AND l_dir.status != 'invalid'
        AND (
          l_dir.conversation_id = {c}.id
          OR (
            l_dir.conversation_id IS NULL
            AND l_dir.visitor_id IS NOT NULL
            AND l_dir.visitor_id = {c}.visitor_id
            AND l_dir.site_id = {c}.site_id
            AND l_dir.created_at >= {c}.created_at - INTERVAL '2 hours'
            AND l_dir.created_at <= {c}.updated_at + INTERVAL '2 hours'
          )
        )
    )
    OR (
      {c}.lead_captured = TRUE
      AND NOT EXISTS (
        SELECT 1 FROM leads l_any
        WHERE l_any.tenant_id = {c}.tenant_id
          AND l_any.conversation_id = {c}.id
      )
    )
  ))"#
    )
}

pub fn sanitize_last_visitor_preview(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(1[3-9]\d)[\s\-.]?(\d{4})[\s\-.]?(\d{4})(?!\d)").expect("regex")
    });
    let mut replaced = String::new();
    let mut last = 0usize;
    for cap in re.captures_iter(text).flatten() {
        let Some(m) = cap.get(0) else { continue };
        replaced.push_str(&text[last..m.start()]);
        replaced.push_str(cap.get(1).map(|x| x.as_str()).unwrap_or(""));
        replaced.push_str("****");
        replaced.push_str(cap.get(3).map(|x| x.as_str()).unwrap_or(""));
        last = m.end();
    }
    replaced.push_str(&text[last..]);

    // .replace(/\s+/g, ' ')
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_ws = false;
    for ch in replaced.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                collapsed.push(' ');
            }
            prev_ws = true;
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    js_slice(collapsed.trim(), 240)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_phone_in_preview() {
        assert_eq!(
            sanitize_last_visitor_preview("我手机 138-0013-8820 请联系"),
            "我手机 138****8820 请联系"
        );
        assert_eq!(sanitize_last_visitor_preview("a\n\n b"), "a b");
    }

    #[test]
    fn keywords_and_objection() {
        assert!(detect_lead_objection_in_text("不想留电话"));
        assert!(!detect_lead_objection_in_text("价格多少"));
        assert!(detect_high_intent_in_text("请问报价如何", None));
        assert!(detect_high_intent_in_text("我要试用", Some(&["不存在".to_string()])));
        assert!(!detect_high_intent_in_text("你好", Some(&[])));
    }
}
