//! Conversation evolution analysis kernel (port of apps/ai-engine/app/evolution_coach.py
//! and the pure helpers of apps/api/src/modules/evolution.service.ts).
//!
//! Pure deterministic baselines + guardrails + sanitizers + optional LLM refinement
//! through `ProviderGateway` (scenes `auto_analysis` -> `chat_reply`).

use crate::ai_chat::scrub_pii;
use crate::ai_gateway::ProviderGateway;
use crate::util::js_slice;
use fancy_regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

pub const ATTR_HUMAN_CLOSER: &str = "human_closer_win";
pub const ATTR_AGENT_PERSUADED: &str = "agent_persuaded";
pub const ATTR_SPONTANEOUS: &str = "spontaneous_high_intent";

pub const TARGET_FIELDS_AGENT_PROMPT: &[&str] = &[
    "leadGuidePrompt",
    "objectionHandling",
    "knowledgePrompt",
    "outputStylePrompt",
    "rolePrompt",
    "leadTriggerTiming",
];
pub const TARGET_FIELDS_SITE_MARKETING: &[&str] =
    &["valueHook", "highIntentKeywords", "leadTriggerTiming"];

pub const FIELD_MAX_LENGTHS: &[(&str, &str, usize)] = &[
    ("agent_prompt", "objectionHandling", 1500),
    ("agent_prompt", "outputStylePrompt", 4000),
    ("agent_prompt", "rolePrompt", 6000),
    ("agent_prompt", "knowledgePrompt", 6000),
    ("agent_prompt", "leadGuidePrompt", 6000),
    ("agent_prompt", "leadTriggerTiming", 32),
    ("site_marketing", "valueHook", 200),
    ("site_marketing", "highIntentKeywords", 1600),
    ("site_marketing", "leadTriggerTiming", 32),
];

fn re_cell<F: FnOnce() -> Regex>(cell: &'static OnceLock<Regex>, build: F) -> &'static Regex {
    cell.get_or_init(build)
}

fn guardrail_forbidden_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(
            r"(?i)(?:100%\s*(?:胜诉|包过|成功|退款|有效)|包赢|包过承诺|保过|绝对没有风险|全网最低价)",
        )
        .expect("regex")
    })
}

fn raw_phone_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"(?<!\d)(?:\+?86[\s\-.]?)?1[3-9]\d[\s\-.]?\d{4}[\s\-.]?\d{4}(?!\d)")
            .expect("regex")
    })
}

fn cn_phone_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"一[三四五六七八九][零〇一二两三四五六七八九]{9}").expect("regex")
    })
}

fn external_url_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r#"(?i)https?://[^\s"'<>）)]+"#).expect("regex")
    })
}

fn wx_raw_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"(?i)((?:微信|微信号|加微|v信|wechat|vx|wx)\s*(?:号)?\s*[:：是为]?\s*)[a-zA-Z0-9_\-]{5,32}")
            .expect("regex")
    })
}

fn name_intro_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"(?:我姓|我叫|我是)[\u{4e00}-\u{9fff}]{1,3}").expect("regex")
    })
}

fn salutation_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"[\u{4e00}-\u{9fff}]{1,2}(?:总|先生|女士|老师|经理|律师)(?=您好|你好|，|,)")
            .expect("regex")
    })
}

fn lead_receipt_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || Regex::new(r"^已收到您的联系方式[（(]").expect("regex"))
}

fn objection_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"(?i)(?:不想留|不留电话|不留手机|不方便接|不方便留|别打电话|不要打电话|先发文字|先在线|怕骚扰|先看看|暂不留|太贵|预算有限|对比一下|再考虑)")
            .expect("regex")
    })
}

fn phone_or_wx_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    re_cell(&CELL, || {
        Regex::new(r"(?is)(?:(?<!\d)(?:\+?86[\s\-.]?)?1[3-9]\d[\s\-.]?\d{4}[\s\-.]?\d{4}(?!\d)|一[三四五六七八九][零〇一二两三四五六七八九]{9}|(?:微信|微信号|加微|v信|wechat|vx|wx)\s*(?:号)?\s*[:：是为\s]*[a-zA-Z0-9_\-]{5,32}|\[手机号\])")
            .expect("regex")
    })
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

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

pub fn target_field_label(field: &str) -> &'static str {
    match field {
        "leadGuidePrompt" => "留电引导策略指令",
        "objectionHandling" => "婉拒/顾虑降压安抚话术",
        "knowledgePrompt" => "知识引用与答疑表达指令",
        "outputStylePrompt" => "回复字数与互动风格",
        "rolePrompt" => "顾问人设与语气设定",
        "leadTriggerTiming" => "留电引导与弹卡触发时机",
        "valueHook" => "站点核心留电利益钩子",
        "highIntentKeywords" => "站点高意向触发词库",
        _ => "",
    }
}

pub fn attribution_label(attr: &str) -> &'static str {
    match attr {
        ATTR_HUMAN_CLOSER => "真人坐席接管成交",
        ATTR_AGENT_PERSUADED => "AI 话术促成转化",
        ATTR_SPONTANEOUS => "访客首轮自发直留",
        _ => "AI 话术促成转化",
    }
}

pub fn sanitize_preview_text(raw: &str) -> String {
    let mut s = raw.to_string();
    static SECRET_RE: OnceLock<Regex> = OnceLock::new();
    let secret = re_cell(&SECRET_RE, || {
        Regex::new(r"\b(?:sk|omd_dev|whsec|pk)_[A-Za-z0-9_\-]{6,}\b").expect("regex")
    });
    s = replace_all(&s, secret, |_| "[密钥已脱敏]".to_string());

    static CONTACT_RE: OnceLock<Regex> = OnceLock::new();
    let contact = re_cell(&CONTACT_RE, || {
        Regex::new(r"联系方式（[^）\n]{2,40}）").expect("regex")
    });
    s = replace_all(&s, contact, |_| "联系方式（[已脱敏]）".to_string());

    s = replace_all(&s, raw_phone_re(), |_| "[手机号]".to_string());
    s = replace_all(&s, cn_phone_re(), |_| "[手机号]".to_string());
    s = replace_all(&s, wx_raw_re(), |cap| {
        format!(
            "{}[微信号]",
            cap.get(1).map(|m| m.as_str()).unwrap_or("")
        )
    });

    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    let email = re_cell(&EMAIL_RE, || {
        Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").expect("regex")
    });
    s = replace_all(&s, email, |_| "[邮箱]".to_string());

    static ID_RE: OnceLock<Regex> = OnceLock::new();
    let id_re = re_cell(&ID_RE, || {
        Regex::new(r"(?<!\d)[1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[\dXx](?!\d)")
            .expect("regex")
    });
    s = replace_all(&s, id_re, |_| "[身份证号]".to_string());

    static ORDER_RE: OnceLock<Regex> = OnceLock::new();
    let order_re = re_cell(&ORDER_RE, || {
        Regex::new(r"(?i)\bORD-[A-Za-z0-9\-]{4,}\b").expect("regex")
    });
    s = replace_all(&s, order_re, |_| "[订单号]".to_string());

    static SF_RE: OnceLock<Regex> = OnceLock::new();
    let sf_re = re_cell(&SF_RE, || Regex::new(r"(?i)\bSF\d{8,}\b").expect("regex"));
    s = replace_all(&s, sf_re, |_| "[运单号]".to_string());

    static CARD_RE: OnceLock<Regex> = OnceLock::new();
    let card_re = re_cell(&CARD_RE, || Regex::new(r"(?<!\d)\d{16,19}(?!\d)").expect("regex"));
    s = replace_all(&s, card_re, |_| "[卡号]".to_string());

    collapse_ws(&s)
}

pub fn sanitize_evolution_text(text: Option<&str>) -> String {
    let Some(raw) = text else {
        return String::new();
    };
    if raw.is_empty() {
        return String::new();
    }
    let mut cleaned = scrub_pii(raw);
    cleaned = replace_all(&cleaned, wx_raw_re(), |cap| {
        format!(
            "{}[微信号]",
            cap.get(1).map(|m| m.as_str()).unwrap_or("")
        )
    });
    cleaned = replace_all(&cleaned, name_intro_re(), |_| "客户".to_string());
    cleaned = replace_all(&cleaned, salutation_re(), |_| "您".to_string());
    collapse_ws(&cleaned)
}

pub fn scrub_sample_dict(d: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in d {
        let nv = match v {
            Value::String(s) => Value::String(sanitize_evolution_text(Some(s))),
            Value::Array(arr) => Value::Array(
                arr.iter()
                    .map(|x| match x {
                        Value::String(s) => Value::String(sanitize_evolution_text(Some(s))),
                        other => other.clone(),
                    })
                    .collect(),
            ),
            other => other.clone(),
        };
        out.insert(k.clone(), nv);
    }
    Value::Object(out)
}

pub fn extract_json_obj(text: &str) -> Option<Map<String, Value>> {
    let mut cleaned = text.trim().to_string();
    static FENCE_RE: OnceLock<Regex> = OnceLock::new();
    let fence = re_cell(&FENCE_RE, || {
        Regex::new(r"```(?:json)?\s*([\s\S]*?)```").expect("regex")
    });
    if let Ok(Some(cap)) = fence.captures(&cleaned) {
        if let Some(m) = cap.get(1) {
            cleaned = m.as_str().trim().to_string();
        }
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&cleaned) {
        return Some(map);
    }
    if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
        if start < end {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&cleaned[start..=end]) {
                return Some(map);
            }
        }
    }
    None
}

pub fn max_len_for(scope: &str, field: &str) -> Option<usize> {
    FIELD_MAX_LENGTHS
        .iter()
        .find(|(s, f, _)| *s == scope && *f == field)
        .map(|(_, _, n)| *n)
}

pub fn allowed_field(scope: &str, field: &str) -> bool {
    match scope {
        "agent_prompt" => TARGET_FIELDS_AGENT_PROMPT.contains(&field),
        "site_marketing" => TARGET_FIELDS_SITE_MARKETING.contains(&field),
        _ => false,
    }
}

pub fn violates_guardrail_lock(text: &str, baseline: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if guardrail_forbidden_re().is_match(text).unwrap_or(false) {
        return true;
    }
    if raw_phone_re().is_match(text).unwrap_or(false) {
        return true;
    }
    if cn_phone_re().is_match(text).unwrap_or(false) {
        return true;
    }
    let mut baseline_urls: Vec<String> = Vec::new();
    for cap in external_url_re().captures_iter(baseline).flatten() {
        if let Some(m) = cap.get(0) {
            baseline_urls.push(m.as_str().to_string());
        }
    }
    for cap in external_url_re().captures_iter(text).flatten() {
        if let Some(m) = cap.get(0) {
            if !baseline_urls.iter().any(|u| u == m.as_str()) {
                return true;
            }
        }
    }
    false
}

pub fn exceeds_field_limit(scope: &str, field: &str, value: &str) -> bool {
    let max_len = max_len_for(scope, field).unwrap_or(4000);
    if value.chars().count() > max_len {
        return true;
    }
    if scope == "site_marketing" && field == "highIntentKeywords" {
        let kws = split_keywords(value);
        if kws.is_empty() || kws.len() > 40 || kws.iter().any(|k| k.chars().count() > 40) {
            return true;
        }
    }
    false
}

pub fn split_keywords(value: &str) -> Vec<String> {
    value
        .split(|c| matches!(c, '、' | ',' | '，' | '\n' | ';' | '；'))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Full proposal field validation used by apply / preview / coach output filtering.
pub fn validate_proposal_field_value(
    scope: &str,
    field: &str,
    value: &str,
    baseline: &str,
) -> Result<(), String> {
    if value.is_empty() {
        return Err("采纳内容不能为空".to_string());
    }
    let Some(max_len) = max_len_for(scope, field) else {
        return Err(format!("不支持的目标字段: {scope}.{field}"));
    };
    if value.chars().count() > max_len {
        let label = target_field_label(field);
        return Err(format!(
            "字段「{}」长度不能超过 {} 字符",
            if label.is_empty() { field } else { label },
            max_len
        ));
    }
    if guardrail_forbidden_re().is_match(value).unwrap_or(false) {
        return Err("话术内容触发合规护栏红线（包含绝对化违规承诺词），已阻止写入".to_string());
    }
    if raw_phone_re().is_match(value).unwrap_or(false)
        || cn_phone_re().is_match(value).unwrap_or(false)
    {
        return Err("话术配置中不允许写入真实个人手机号，请使用变量或脱敏占位".to_string());
    }
    let mut baseline_urls: Vec<String> = Vec::new();
    for cap in external_url_re().captures_iter(baseline).flatten() {
        if let Some(m) = cap.get(0) {
            baseline_urls.push(m.as_str().to_string());
        }
    }
    for cap in external_url_re().captures_iter(value).flatten() {
        if let Some(m) = cap.get(0) {
            if !baseline_urls.iter().any(|u| u == m.as_str()) {
                return Err(
                    "话术配置中不允许注入未授权外部链接，请将链接维护在知识库或站点设置中"
                        .to_string(),
                );
            }
        }
    }
    if scope == "agent_prompt" && field == "leadTriggerTiming" {
        if !["inherit", "first_turn", "after_answer", "intent_or_turn2"].contains(&value) {
            return Err("无效的提示词触发时机配置值".to_string());
        }
    } else if scope == "site_marketing" && field == "leadTriggerTiming" {
        if !["first_turn", "after_answer", "intent_or_turn2"].contains(&value) {
            return Err("无效的站点留电触发时机".to_string());
        }
    } else if scope == "site_marketing" && field == "highIntentKeywords" {
        let mut kws = split_keywords(value);
        kws.sort();
        kws.dedup();
        if kws.is_empty() || kws.len() > 40 {
            return Err("站点高意向触发词数量需在 1 ~ 40 个之间".to_string());
        }
        if kws.iter().any(|k| k.chars().count() > 40) {
            return Err("单个高意向触发词长度不能超过 40 字符".to_string());
        }
    }
    Ok(())
}

pub fn build_fingerprint(
    site_id: Option<&str>,
    target_scope: &str,
    target_field: &str,
    topic_key: &str,
) -> String {
    let mut norm = String::new();
    for ch in topic_key.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            norm.push(ch);
        }
    }
    let norm: String = norm.chars().take(28).collect();
    let norm = if norm.is_empty() {
        "general".to_string()
    } else {
        norm
    };
    let seed = format!(
        "{}:{}:{}:{}",
        site_id.unwrap_or("global"),
        target_scope,
        target_field,
        norm
    );
    let digest = crate::crypto::sha256_hex(seed.as_bytes());
    let short: String = digest.chars().take(12).collect();
    format!("{target_scope}:{target_field}:{short}")
}

pub fn read_prompt_field_value(prompt: &Value, field: &str) -> String {
    match field {
        "leadGuidePrompt" => prompt
            .get("leadGuidePrompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "knowledgePrompt" => prompt
            .get("knowledgePrompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "outputStylePrompt" => prompt
            .get("outputStylePrompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "rolePrompt" => prompt
            .get("rolePrompt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "objectionHandling" => prompt
            .get("variables")
            .and_then(|v| v.get("objectionHandling"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "leadTriggerTiming" => prompt
            .get("variables")
            .and_then(|v| v.get("leadTriggerTiming"))
            .and_then(|v| v.as_str())
            .unwrap_or("inherit")
            .to_string(),
        _ => String::new(),
    }
}

pub fn read_marketing_field_value(mkt: &Value, field: &str) -> String {
    match field {
        "valueHook" => mkt
            .get("valueHook")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "leadTriggerTiming" => mkt
            .get("leadTriggerTiming")
            .and_then(|v| v.as_str())
            .unwrap_or("intent_or_turn2")
            .to_string(),
        "highIntentKeywords" => {
            let kws: Vec<String> = mkt
                .get("highIntentKeywords")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            kws.join("、")
        }
        _ => String::new(),
    }
}

#[derive(Debug, Clone)]
pub struct InsightMessage {
    pub sender: String,
    pub content: String,
    pub lead_card_shown: bool,
    pub is_lead_receipt: bool,
}

impl InsightMessage {
    pub fn from_value(v: &Value) -> Option<Self> {
        let sender = v
            .get("sender")
            .or_else(|| v.get("senderType"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_lowercase();
        if !matches!(sender.as_str(), "visitor" | "ai" | "agent") {
            return None;
        }
        let content = v
            .get("content")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if content.is_empty() {
            return None;
        }
        let is_lead_receipt = lead_receipt_re().is_match(&content).unwrap_or(false)
            || v.get("isLeadReceipt")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
        Some(Self {
            sender,
            content,
            lead_card_shown: v
                .get("leadCardShown")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            is_lead_receipt,
        })
    }
}

#[derive(Debug, Clone)]
pub struct LeadMeta {
    pub capture_channel: String,
    pub intent_level: String,
    pub lead_score: i64,
    pub intent_summary: String,
    pub lead_objection_hit: bool,
    pub visitor_turn_count: i64,
    pub resolved_by: Option<String>,
}

impl Default for LeadMeta {
    fn default() -> Self {
        Self {
            capture_channel: "inline_card".to_string(),
            intent_level: "B".to_string(),
            lead_score: 70,
            intent_summary: String::new(),
            lead_objection_hit: false,
            visitor_turn_count: 1,
            resolved_by: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InsightAnalyzeInput {
    pub tenant_id: String,
    pub site_id: Option<String>,
    pub site_name: String,
    pub conversation_id: String,
    pub messages: Vec<InsightMessage>,
    pub lead_meta: LeadMeta,
    pub current_value_hook: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InsightResult {
    pub attribution_type: String,
    pub buyer_core_intent: String,
    pub converted_at_turn: i64,
    pub winning_utterance: String,
    pub visitor_trigger_quote: String,
    pub effective_hook: String,
    pub objection_resolved: String,
    pub tactic_tags: Vec<String>,
    pub coaching_takeaway: String,
    pub confidence: f64,
    pub engine_mode: String,
}

fn hook_patterns() -> Vec<&'static Regex> {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    let pats = PATS.get_or_init(|| {
        vec![
            Regex::new(r"免费[^，。！？\n]{2,18}(?:方案|诊断|评估|清单|报价|测算|试听|模板|资料|演示)")
                .expect("regex"),
            Regex::new(r"1\s*对\s*1[^，。！？\n]{2,16}(?:顾问|专家|律师|老师|诊断|评估|解答)")
                .expect("regex"),
            Regex::new(r"(?:发送|发您|整理)一份[^，。！？\n]{2,18}(?:报价|对比|方案|案例|清单|手册)")
                .expect("regex"),
        ]
    });
    pats.iter().collect()
}

pub fn deterministic_lead_insight(input: &InsightAnalyzeInput) -> InsightResult {
    struct NormMsg {
        sender: String,
        content: String,
        has_contact: bool,
        is_lead_receipt: bool,
        visitor_turn_no: i64,
        lead_card_shown: bool,
    }
    let mut norm_msgs: Vec<NormMsg> = Vec::new();
    let mut visitor_turns: i64 = 0;
    let mut conversion_msg_idx: i64 = -1;

    for m in &input.messages {
        let sender = m.sender.to_lowercase();
        if !matches!(sender.as_str(), "visitor" | "ai" | "agent") {
            continue;
        }
        let raw_content = m.content.trim();
        if raw_content.is_empty() {
            continue;
        }
        let has_contact = phone_or_wx_re().is_match(raw_content).unwrap_or(false);
        let clean_content = sanitize_evolution_text(Some(raw_content));
        let is_lead_receipt = m.is_lead_receipt;
        if sender == "visitor" {
            visitor_turns += 1;
            if has_contact && conversion_msg_idx < 0 {
                conversion_msg_idx = norm_msgs.len() as i64;
            }
        } else if is_lead_receipt && conversion_msg_idx < 0 {
            conversion_msg_idx = norm_msgs.len() as i64;
        }
        norm_msgs.push(NormMsg {
            sender,
            content: clean_content,
            has_contact,
            is_lead_receipt,
            visitor_turn_no: if visitor_turns == 0 { 1 } else { visitor_turns },
            lead_card_shown: m.lead_card_shown,
        });
    }

    let effective_turns = visitor_turns.max(input.lead_meta.visitor_turn_count).max(1);
    let first_visitor = norm_msgs.iter().find(|m| m.sender == "visitor");
    let first_visitor_has_contact = first_visitor.map(|m| m.has_contact).unwrap_or(false);

    let mut prior_replies: Vec<&NormMsg> = norm_msgs
        .iter()
        .enumerate()
        .filter(|(i, m)| {
            (m.sender == "agent" || m.sender == "ai")
                && !m.is_lead_receipt
                && (conversion_msg_idx < 0 || (*i as i64) < conversion_msg_idx)
        })
        .map(|(_, m)| m)
        .collect();
    if prior_replies.is_empty() {
        prior_replies = norm_msgs
            .iter()
            .filter(|m| (m.sender == "agent" || m.sender == "ai") && !m.is_lead_receipt)
            .collect();
    }
    let has_human_agent = prior_replies.iter().any(|m| m.sender == "agent")
        || (conversion_msg_idx < 0 && norm_msgs.iter().any(|m| m.sender == "agent"));

    let attribution_type = if has_human_agent {
        ATTR_HUMAN_CLOSER
    } else if effective_turns <= 1
        && (first_visitor_has_contact
            || prior_replies.is_empty()
            || matches!(
                input.lead_meta.capture_channel.as_str(),
                "standalone_bar" | "quick_button"
            ))
    {
        ATTR_SPONTANEOUS
    } else {
        ATTR_AGENT_PERSUADED
    };

    let pivot_idx = if conversion_msg_idx >= 0 {
        conversion_msg_idx as usize
    } else if !norm_msgs.is_empty() {
        norm_msgs.len() - 1
    } else {
        0
    };
    let converted_at_turn = norm_msgs
        .get(pivot_idx)
        .map(|m| m.visitor_turn_no)
        .unwrap_or(effective_turns);

    let chosen_reply: Option<&NormMsg> = prior_replies
        .iter()
        .rev()
        .find(|m| m.sender == "agent")
        .copied()
        .or_else(|| prior_replies.last().copied());
    let winning_utterance = chosen_reply
        .map(|m| js_slice(&m.content, 280))
        .unwrap_or_default();

    let visitor_candidates: Vec<&NormMsg> = norm_msgs
        .iter()
        .filter(|m| {
            m.sender == "visitor"
                && m.content.chars().count() >= 5
                && m.content != "[手机号]"
                && m.content != "手机号 [手机号]"
        })
        .collect();
    let objection_msgs: Vec<&NormMsg> = visitor_candidates
        .iter()
        .filter(|m| objection_re().is_match(&m.content).unwrap_or(false))
        .copied()
        .collect();
    let chosen_visitor = objection_msgs
        .last()
        .copied()
        .or_else(|| visitor_candidates.first().copied());
    let visitor_trigger_quote = chosen_visitor
        .map(|m| js_slice(&m.content, 220))
        .unwrap_or_default();

    let mut buyer_core_intent = js_slice(
        &sanitize_evolution_text(Some(&input.lead_meta.intent_summary)),
        160,
    );
    if buyer_core_intent.is_empty() {
        buyer_core_intent = if !visitor_trigger_quote.is_empty() {
            js_slice(&visitor_trigger_quote, 140)
        } else {
            format!("咨询「{}」业务方案与报价", input.site_name)
        };
    }

    let mut effective_hook = String::new();
    let all_reply_text = prior_replies
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    for pat in hook_patterns() {
        if let Ok(Some(found)) = pat.find(&all_reply_text) {
            effective_hook = found.as_str().trim().to_string();
            break;
        }
    }
    if effective_hook.is_empty() && attribution_type != ATTR_SPONTANEOUS {
        effective_hook = js_slice(
            &sanitize_evolution_text(Some(&input.current_value_hook)),
            80,
        );
    }

    let mut objection_resolved = String::new();
    if !objection_msgs.is_empty() || input.lead_meta.lead_objection_hit {
        let raw_obj = objection_msgs
            .last()
            .map(|m| js_slice(&m.content, 80))
            .unwrap_or_else(|| "访客初期对直接留电话存在顾虑".to_string());
        objection_resolved = format!("化解顾虑（{raw_obj}）后成功转化");
    }

    let mut tactic_tags: Vec<String> = Vec::new();
    if attribution_type == ATTR_HUMAN_CLOSER {
        tactic_tags.push("真人坐席接管促单".to_string());
    } else if attribution_type == ATTR_SPONTANEOUS {
        tactic_tags.push("首轮高意向直留".to_string());
    } else {
        tactic_tags.push("先答疑后顺势邀号".to_string());
    }
    if !objection_resolved.is_empty() {
        tactic_tags.push("异议降压反转".to_string());
    }
    if !effective_hook.is_empty() {
        tactic_tags.push("具体价值钩子".to_string());
    }
    if let Some(r) = chosen_reply {
        if r.content.chars().count() <= 180 {
            tactic_tags.push("短句精炼沟通".to_string());
        }
        if r.content.contains('？') || r.content.contains('?') {
            tactic_tags.push("轻量追问互动".to_string());
        }
    }
    tactic_tags.truncate(5);

    let takeaway = if attribution_type == ATTR_HUMAN_CLOSER {
        "人工坐席介入后通过针对性答疑与明确跟进承诺促成留资，建议将该坐席应答句式沉淀至 AI 引导话术。".to_string()
    } else if attribution_type == ATTR_SPONTANEOUS {
        "访客带明确采购意向首轮直留联系方式，建议将其核心问题沉淀至高优 FAQ，无需据此大幅改动引导话术。".to_string()
    } else if !objection_resolved.is_empty() {
        "访客初期存在顾虑，AI 通过不施压的专业解答建立信任后成功反转拿号，适合提炼至异议安抚模板。".to_string()
    } else {
        let hook = if effective_hook.is_empty() {
            "专属回访评估"
        } else {
            effective_hook.as_str()
        };
        format!("在第 {converted_at_turn} 轮结合专业解答与「{hook}」价值钩子自然促成留资。")
    };

    InsightResult {
        attribution_type: attribution_type.to_string(),
        buyer_core_intent,
        converted_at_turn: converted_at_turn.max(1),
        winning_utterance,
        visitor_trigger_quote,
        effective_hook,
        objection_resolved,
        tactic_tags,
        coaching_takeaway: takeaway,
        confidence: if attribution_type != ATTR_SPONTANEOUS {
            0.82
        } else {
            0.90
        },
        engine_mode: "hybrid-deterministic".to_string(),
    }
}

pub async fn analyze_lead_conversation_insight(
    input: &InsightAnalyzeInput,
    gateway: &ProviderGateway,
) -> InsightResult {
    let baseline = deterministic_lead_insight(input);
    if input.messages.is_empty() {
        return baseline;
    }

    let window = if input.messages.len() > 28 {
        &input.messages[input.messages.len() - 28..]
    } else {
        &input.messages[..]
    };
    let start_offset = input.messages.len() - window.len();
    let mut sanitized_lines: Vec<String> = Vec::new();
    for (idx, m) in window.iter().enumerate() {
        let sender = m.sender.to_lowercase();
        if !matches!(sender.as_str(), "visitor" | "ai" | "agent") {
            continue;
        }
        let role_label = if sender == "visitor" {
            "访客"
        } else if sender == "agent" {
            "人工坐席"
        } else {
            "AI顾问"
        };
        let card_tag = if m.lead_card_shown {
            " [已弹留资卡]"
        } else {
            ""
        };
        let receipt_tag = if m.is_lead_receipt {
            " [留资提交后系统回执-非促单话术]"
        } else {
            ""
        };
        sanitized_lines.push(format!(
            "#{} {}{}{}: {}",
            start_offset + idx + 1,
            role_label,
            card_tag,
            receipt_tag,
            sanitize_evolution_text(Some(&m.content))
        ));
    }
    if sanitized_lines.is_empty() {
        return baseline;
    }

    let system_prompt = "你是企业级获客对话智能分析师（借鉴 Cresta Winning Behaviors 与 Gong 成交归因方法论）。\n请分析这通【已成功留资】的客户对话记录，识别真正促成留资的制胜因素，并严格防范幸存者偏差。\n归因分类 attributionType 必须三选一：\n- 'human_closer_win'：对话中有【人工坐席】参与应答并促成客户留资（极高学习价值）；\n- 'agent_persuaded'：纯 AI 接待，经过有效答疑、抛出利益钩子或化解顾虑后促成留资；\n- 'spontaneous_high_intent'：访客首轮刚开口就直接主动留下手机号/微信号，并非被话术说服（防幸存者偏差）。\n严格要求：\n1. 输出的所有字段严禁出现任何真实手机号、微信号、人名、邮箱，必须保持脱敏。\n2. 仅输出合法 JSON 对象，字段如下：\n{\n  \"attributionType\": \"human_closer_win\" | \"agent_persuaded\" | \"spontaneous_high_intent\",\n  \"buyerCoreIntent\": \"客户真实核心业务诉求（40字内）\",\n  \"convertedAtTurn\": 整数(第几轮访客发言前后达成留资),\n  \"winningUtterance\": \"最关键的一句 AI 或人工坐席促单/破冰/安抚原话摘录（180字内，若首轮自发直留可填首轮确认语）\",\n  \"visitorTriggerQuote\": \"留资前访客最具代表性的业务提问或顾虑原话（120字内，供后续沙盒回测使用）\",\n  \"effectiveHook\": \"实际打动客户的利益钩子（如免费报价测算表/1对1律师评估，35字内，无则空串）\",\n  \"objectionResolved\": \"成功化解的客户顾虑（如怕电话骚扰/价格顾虑，60字内，无则空串）\",\n  \"tacticTags\": [\"2~4个简短制胜策略标签，每个8字内\"],\n  \"coachingTakeaway\": \"一句话总结本通对话可供 AI 提示词借鉴的实战经验（100字内）\",\n  \"confidence\": 0.65~0.98 浮点数\n}";
    let user_prompt = json!({
        "siteName": input.site_name,
        "captureChannel": input.lead_meta.capture_channel,
        "intentLevel": input.lead_meta.intent_level,
        "leadScore": input.lead_meta.lead_score,
        "leadObjectionHit": input.lead_meta.lead_objection_hit,
        "currentValueHook": sanitize_evolution_text(Some(&input.current_value_hook)),
        "baselineAttributionHint": baseline.attribution_type,
        "transcript": sanitized_lines,
    })
    .to_string();

    let messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_prompt}),
    ];
    let mut llm_model: Option<String> = None;
    let mut parsed: Option<Map<String, Value>> = None;
    for scene in ["auto_analysis", "chat_reply"] {
        let Some(res) = gateway
            .chat_completion(
                &input.tenant_id,
                scene,
                &messages,
                input.site_id.as_deref(),
                true,
                None,
                None,
            )
            .await
        else {
            continue;
        };
        let Some(text) = res.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(obj) = extract_json_obj(text) {
            llm_model = Some(
                res.get("model")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("llm")
                    .to_string(),
            );
            parsed = Some(obj);
            break;
        }
    }
    let Some(parsed) = parsed else {
        return baseline;
    };
    let model = llm_model.unwrap_or_else(|| "llm".to_string());

    let mut attr = parsed
        .get("attributionType")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !matches!(
        attr.as_str(),
        ATTR_HUMAN_CLOSER | ATTR_AGENT_PERSUADED | ATTR_SPONTANEOUS
    ) {
        attr = baseline.attribution_type.clone();
    }
    if baseline.attribution_type == ATTR_HUMAN_CLOSER {
        attr = ATTR_HUMAN_CLOSER.to_string();
    } else if attr == ATTR_HUMAN_CLOSER {
        attr = baseline.attribution_type.clone();
    }
    if baseline.attribution_type == ATTR_SPONTANEOUS {
        attr = ATTR_SPONTANEOUS.to_string();
    }

    let raw_win = js_slice(
        &sanitize_evolution_text(parsed.get("winningUtterance").and_then(|v| v.as_str())),
        280,
    );
    let winning_utterance = if raw_win.is_empty()
        || lead_receipt_re().is_match(&raw_win).unwrap_or(false)
    {
        baseline.winning_utterance.clone()
    } else {
        raw_win
    };

    let tags: Vec<String> = match parsed.get("tacticTags") {
        Some(Value::Array(arr)) => {
            let mut v: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str())
                .map(|s| js_slice(&sanitize_evolution_text(Some(s)), 16))
                .filter(|s| !s.is_empty())
                .collect();
            v.truncate(5);
            v
        }
        _ => Vec::new(),
    };
    let tactic_tags = if tags.is_empty() {
        baseline.tactic_tags.clone()
    } else {
        tags
    };

    let turn_no = parsed
        .get("convertedAtTurn")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .map(|n| n.clamp(1, 50))
        .unwrap_or(baseline.converted_at_turn);
    let conf = parsed
        .get("confidence")
        .and_then(|v| v.as_f64())
        .map(|f| (f.clamp(0.55, 0.99) * 1000.0).round() / 1000.0)
        .unwrap_or(0.88);

    let field_or = |key: &str, max: usize, fallback: &str| -> String {
        let v = js_slice(
            &sanitize_evolution_text(parsed.get(key).and_then(|x| x.as_str())),
            max,
        );
        if v.is_empty() {
            fallback.to_string()
        } else {
            v
        }
    };

    InsightResult {
        attribution_type: attr,
        buyer_core_intent: field_or("buyerCoreIntent", 160, &baseline.buyer_core_intent),
        converted_at_turn: turn_no.max(1),
        winning_utterance,
        visitor_trigger_quote: field_or(
            "visitorTriggerQuote",
            220,
            &baseline.visitor_trigger_quote,
        ),
        effective_hook: field_or("effectiveHook", 80, &baseline.effective_hook),
        objection_resolved: field_or("objectionResolved", 120, &baseline.objection_resolved),
        tactic_tags,
        coaching_takeaway: field_or("coachingTakeaway", 200, &baseline.coaching_takeaway),
        confidence: conf,
        engine_mode: format!("ai:{model}"),
    }
}

#[derive(Debug, Clone)]
pub struct ProposeProposalsInput {
    pub tenant_id: String,
    pub site_id: Option<String>,
    pub site_name: String,
    pub chat_mode: String,
    pub current_prompt: Value,
    pub current_marketing: Value,
    pub positive_insights: Vec<Value>,
    pub negative_samples: Vec<Value>,
    pub rejected_fingerprints: Vec<String>,
    pub max_proposals: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalPatch {
    pub target_scope: String,
    pub target_field: String,
    pub patch_mode: String,
    pub title: String,
    pub diagnosis_summary: String,
    pub expected_impact: String,
    pub before_value: String,
    pub suggested_value: String,
    pub snippet_only: String,
    pub replay_test_message: String,
    pub fingerprint: String,
    pub confidence: f64,
    pub engine_mode: String,
}

pub struct ProposeOutcome {
    pub engine_mode: String,
    pub items: Vec<ProposalPatch>,
    pub llm_failed: bool,
}

fn get_current_field_value(
    scope: &str,
    field: &str,
    current_prompt: &Value,
    current_marketing: &Value,
) -> String {
    if scope == "agent_prompt" {
        return read_prompt_field_value(current_prompt, field)
            .trim()
            .to_string();
    }
    read_marketing_field_value(current_marketing, field)
        .trim()
        .to_string()
}

pub fn deterministic_proposals(input: &ProposeProposalsInput) -> Vec<ProposalPatch> {
    let max_proposals = input.max_proposals.clamp(1, 3);
    let mut proposals: Vec<ProposalPatch> = Vec::new();
    let rejected: Vec<&str> = input.rejected_fingerprints.iter().map(|s| s.as_str()).collect();
    let positives: Vec<&Value> = input
        .positive_insights
        .iter()
        .filter(|p| {
            p.get("attributionType").and_then(|v| v.as_str()).unwrap_or("")
                != ATTR_SPONTANEOUS
                || input.positive_insights.len() == 1
        })
        .collect();
    let negatives = &input.negative_samples;

    let sample_quote = positives
        .iter()
        .find_map(|p| {
            let q = p
                .get("visitorTriggerQuote")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| p.get("buyerCoreIntent").and_then(|v| v.as_str()).filter(|s| !s.is_empty()));
            q.map(|s| sanitize_evolution_text(Some(s)))
        })
        .or_else(|| {
            negatives.iter().find_map(|n| {
                n.get("lastVisitorMessage")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| sanitize_evolution_text(Some(s)))
            })
        })
        .unwrap_or_else(|| "请问你们具体怎么收费？能先在线发个方案大概了解下吗？".to_string());

    let has_obj_signal = positives.iter().any(|p| {
        p.get("objectionResolved")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    }) || negatives
        .iter()
        .any(|n| n.get("unconvertedReason").and_then(|v| v.as_str()) == Some("objection"));

    if has_obj_signal {
        let before_obj = get_current_field_value(
            "agent_prompt",
            "objectionHandling",
            &input.current_prompt,
            &input.current_marketing,
        );
        let winning_rebuttal = positives
            .iter()
            .find_map(|p| {
                let has_obj = p
                    .get("objectionResolved")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if !has_obj {
                    return None;
                }
                p.get("winningUtterance")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| sanitize_evolution_text(Some(s)))
            })
            .unwrap_or_default();
        let mut snippet = "当客户顾虑留电话或表示“先在线了解”时，采用「共情降压 → 给微证据/区间测算 → 轻量可选承接」三步法：先明确承诺“完全理解，我们先在对话框里帮您把核心费用/方案梳理清楚，绝不强行打扰”；紧接着主动追问 1 个低门槛需求维度推进对话，仅在客户需要发送完整测算表或案例资料时提示留手机号或微信号均可。".to_string();
        if winning_rebuttal.chars().count() >= 16 {
            snippet.push_str(&format!(
                "\n实战验证高转化表达参考：「{}」",
                js_slice(&winning_rebuttal, 120)
            ));
        }
        let suggested_obj = if !before_obj.is_empty() && !before_obj.contains(&snippet) {
            format!("{before_obj}\n{snippet}")
        } else {
            snippet.clone()
        };
        let fp = build_fingerprint(
            input.site_id.as_deref(),
            "agent_prompt",
            "objectionHandling",
            "low_friction_rebuttal",
        );
        if !rejected.contains(&fp.as_str())
            && suggested_obj != before_obj
            && !violates_guardrail_lock(&suggested_obj, &before_obj)
            && !exceeds_field_limit("agent_prompt", "objectionHandling", &suggested_obj)
        {
            proposals.push(ProposalPatch {
                target_scope: "agent_prompt".into(),
                target_field: "objectionHandling".into(),
                patch_mode: if before_obj.is_empty() {
                    "replace_section".into()
                } else {
                    "append_snippet".into()
                },
                title: "强化访客婉拒留电时的「共情降压 + 微承诺」反转话术".into(),
                diagnosis_summary: format!(
                    "对比近期 {} 通留资对话与 {} 通未留资样本发现：访客表达“先看看/怕骚扰”后，直接停止引导或生硬重申留电均易流失；先给区间判断并用“线上先测算、需要完整资料再留微信或电话”承接的会话留资反转率显著更高。",
                    positives.len(),
                    negatives.len()
                ),
                expected_impact: "降低「婉拒留电」类会话跳出率，提升多轮信任反转留资".into(),
                before_value: before_obj,
                suggested_value: suggested_obj,
                snippet_only: snippet,
                replay_test_message: "我先在线了解一下大概报价就行，暂时不太方便留手机号。".into(),
                fingerprint: fp,
                confidence: 0.86,
                engine_mode: "hybrid-deterministic".into(),
            });
        }
    }

    let before_lead = get_current_field_value(
        "agent_prompt",
        "leadGuidePrompt",
        &input.current_prompt,
        &input.current_marketing,
    );
    let proven_hooks: Vec<String> = positives
        .iter()
        .filter_map(|p| {
            p.get("effectiveHook")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| sanitize_evolution_text(Some(s)))
        })
        .collect();
    let current_value_hook = input
        .current_marketing
        .get("valueHook")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let top_hook = proven_hooks
        .first()
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if current_value_hook.is_empty() {
                "专属方案测算清单".to_string()
            } else {
                current_value_hook.to_string()
            }
        });
    let human_win = positives.iter().find(|p| {
        p.get("attributionType").and_then(|v| v.as_str()) == Some(ATTR_HUMAN_CLOSER)
    });
    let mut lead_snippet = format!(
        "【实战验证促单准则】回答报价、部署或定制问题时，先给出 2 点具体专业结论建立信任，结尾采用「二选一轻追问 + 具体交付物钩子（如：{top_hook}）」自然过渡邀号，避免在未解决客户当前疑问前空泛索要联系方式。"
    );
    if let Some(hw) = human_win {
        if let Some(wu) = hw
            .get("winningUtterance")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            lead_snippet.push_str(&format!(
                "\n人工坐席成交示范参考：「{}」",
                js_slice(&sanitize_evolution_text(Some(wu)), 120)
            ));
        }
    }
    let suggested_lead = if !before_lead.is_empty() {
        format!("{before_lead}\n\n{lead_snippet}")
    } else {
        lead_snippet.clone()
    };
    let hook_key = format!("hook_{}", js_slice(&top_hook, 12));
    let fp_lead = build_fingerprint(
        input.site_id.as_deref(),
        "agent_prompt",
        "leadGuidePrompt",
        &hook_key,
    );
    if proposals.len() < max_proposals
        && !rejected.contains(&fp_lead.as_str())
        && !before_lead.contains(&lead_snippet)
        && !violates_guardrail_lock(&suggested_lead, &before_lead)
        && !exceeds_field_limit("agent_prompt", "leadGuidePrompt", &suggested_lead)
    {
        proposals.push(ProposalPatch {
            target_scope: "agent_prompt".into(),
            target_field: "leadGuidePrompt".into(),
            patch_mode: "append_snippet".into(),
            title: "在留电引导指令中注入实战验证的「结论先行 + 具体交付物钩子」范式".into(),
            diagnosis_summary: format!(
                "从站点「{}」成功留资会话中提炼发现，打动客户留号的关键触点集中在具体可感知的「{top_hook}」，而仅弹留资卡却缺乏具体权益铺垫的会话更容易出现「弹卡未填」。",
                input.site_name
            ),
            expected_impact: "提升留资卡提交转化率与第 2~3 轮自然留号率".into(),
            before_value: before_lead,
            suggested_value: suggested_lead,
            snippet_only: lead_snippet,
            replay_test_message: sample_quote.clone(),
            fingerprint: fp_lead,
            confidence: 0.85,
            engine_mode: "hybrid-deterministic".into(),
        });
    }

    let cur_site_hook = get_current_field_value(
        "site_marketing",
        "valueHook",
        &input.current_prompt,
        &input.current_marketing,
    );
    if proposals.len() < max_proposals {
        if let Some(first_hook) = proven_hooks.first() {
            if !first_hook.is_empty()
                && first_hook != &cur_site_hook
                && first_hook.chars().count() >= 6
            {
                let fp_hook = build_fingerprint(
                    input.site_id.as_deref(),
                    "site_marketing",
                    "valueHook",
                    first_hook,
                );
                if !rejected.contains(&fp_hook.as_str())
                    && !violates_guardrail_lock(first_hook, &cur_site_hook)
                    && !exceeds_field_limit("site_marketing", "valueHook", first_hook)
                {
                    proposals.push(ProposalPatch {
                        target_scope: "site_marketing".into(),
                        target_field: "valueHook".into(),
                        patch_mode: "update_value".into(),
                        title: format!("将站点留电核心利益钩子升级为实测高转化的「{first_hook}」"),
                        diagnosis_summary: format!(
                            "当前站点配置的通用钩子为「{}」，但真实留资对话中促成客户留号的利益点为「{first_hook}」。",
                            if cur_site_hook.is_empty() { "未设置" } else { &cur_site_hook }
                        ),
                        expected_impact: "直接强化站点留电卡片与 {{valueHook}} 变量吸引力".into(),
                        before_value: cur_site_hook,
                        suggested_value: first_hook.clone(),
                        snippet_only: first_hook.clone(),
                        replay_test_message: sample_quote,
                        fingerprint: fp_hook,
                        confidence: 0.84,
                        engine_mode: "hybrid-deterministic".into(),
                    });
                }
            }
        }
    }

    proposals.truncate(max_proposals);
    proposals
}

pub async fn propose_prompt_optimizations(
    input: &ProposeProposalsInput,
    gateway: &ProviderGateway,
) -> ProposeOutcome {
    let max_items = input.max_proposals.clamp(1, 3);
    let baseline_list = deterministic_proposals(input);
    let baseline_out = || ProposeOutcome {
        engine_mode: "hybrid-deterministic".to_string(),
        items: baseline_list.clone(),
        llm_failed: true,
    };

    if input.positive_insights.is_empty() && input.negative_samples.is_empty() {
        return ProposeOutcome {
            engine_mode: "hybrid-deterministic".to_string(),
            items: Vec::new(),
            llm_failed: false,
        };
    }
    let rejected: Vec<&str> = input.rejected_fingerprints.iter().map(|s| s.as_str()).collect();
    let variables = input
        .current_prompt
        .get("variables")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let system_prompt = format!(
        "你是世界级 AI 客服与获客增长提示词架构师（融合 Intercom Fin Guidance、Decagon Duet 局部补丁与 Cresta 销冠话术提炼方法论）。\n请对比该站点的【成功留资对话制胜洞察（正样本）】与【聊完未留资流失样本（负样本）】，结合【当前生效提示词与站点营销配置】，生成 1 到 {max_items} 条高价值、可由管理员一键审阅采纳的【字段级局部优化提案】。\n核心铁律：\n1. 事实归 FAQ，策略归话术！绝对不要把具体临时价格数字、客户隐私（手机号/微信/人名）写进提示词。\n2. 护栏红线锁定：严禁修改 guardrailPrompt，严禁生成任何“100%包过/胜诉/虚假折扣”或高压骚扰逼单话术，必须遵守当前 guardrailPrompt。\n3. 拒绝破坏性整篇重写：对提示词文本字段优先采用在原有规则基础上融合或追加精炼高转化示范（保留原有 {{{{siteName}}}} / {{{{valueHook}}}} / {{{{slaText}}}} / {{{{personaTitle}}}} 等模板变量！）。\n4. targetScope 与 targetField 只能从以下合法组合中选择：\n   - targetScope='agent_prompt' 时，targetField 只能是 'leadGuidePrompt' | 'objectionHandling' | 'knowledgePrompt' | 'outputStylePrompt' | 'rolePrompt' | 'leadTriggerTiming'\n     （当 targetField='leadTriggerTiming' 时，suggestedValue 只能是 'first_turn' | 'after_answer' | 'intent_or_turn2'）\n   - targetScope='site_marketing' 时，targetField 只能是 'valueHook' | 'highIntentKeywords' | 'leadTriggerTiming'\n     （当 targetField='highIntentKeywords' 时，suggestedValue 用顿号「、」分隔完整关键词列表）\n5. 仅输出合法 JSON 对象：\n{{\n  \"proposals\": [\n    {{\n      \"targetScope\": \"agent_prompt\" | \"site_marketing\",\n      \"targetField\": \"合法字段名\",\n      \"patchMode\": \"append_snippet\" | \"replace_section\" | \"update_value\",\n      \"topicKey\": \"简短英文或中文主题标识用于去重\",\n      \"title\": \"简明扼要的提案标题（32字内）\",\n      \"diagnosisSummary\": \"正反样本对比归因依据：从留资样本与未留资样本对比中发现了什么规律（160字内）\",\n      \"expectedImpact\": \"预期改善指标（45字内）\",\n      \"suggestedValue\": \"采纳后该字段可直接落库的完整新文本（保留原有核心约束与 {{{{变量}}}}）\",\n      \"snippetOnly\": \"本次核心新增或改动的那段精华话术摘要（160字内）\",\n      \"replayTestMessage\": \"用于沙盒 A/B 对比回测的 1 句真实代表性访客提问或顾虑（脱敏）\",\n      \"confidence\": 0.70~0.96 浮点数\n    }}\n  ]\n}}"
    );

    let scrubbed_positives: Vec<Value> = input
        .positive_insights
        .iter()
        .take(8)
        .map(|p| match p.as_object() {
            Some(m) => scrub_sample_dict(m),
            None => p.clone(),
        })
        .collect();
    let scrubbed_negatives: Vec<Value> = input
        .negative_samples
        .iter()
        .take(6)
        .map(|n| match n.as_object() {
            Some(m) => scrub_sample_dict(m),
            None => n.clone(),
        })
        .collect();

    let user_prompt = json!({
        "siteName": input.site_name,
        "chatMode": input.chat_mode,
        "currentPrompt": {
            "name": input.current_prompt.get("name"),
            "category": input.current_prompt.get("category"),
            "rolePrompt": input.current_prompt.get("rolePrompt"),
            "knowledgePrompt": input.current_prompt.get("knowledgePrompt"),
            "leadGuidePrompt": input.current_prompt.get("leadGuidePrompt"),
            "guardrailPrompt_READONLY_MUST_RESPECT": input.current_prompt.get("guardrailPrompt"),
            "outputStylePrompt": input.current_prompt.get("outputStylePrompt"),
            "objectionHandling": variables.get("objectionHandling"),
            "leadTriggerTiming": variables.get("leadTriggerTiming"),
        },
        "currentSiteMarketing": {
            "valueHook": input.current_marketing.get("valueHook"),
            "slaText": input.current_marketing.get("slaText"),
            "leadTriggerTiming": input.current_marketing.get("leadTriggerTiming"),
            "highIntentKeywords": input.current_marketing.get("highIntentKeywords"),
        },
        "convertedWinningInsights": scrubbed_positives,
        "unconvertedDropoffSamples": scrubbed_negatives,
    })
    .to_string();

    let messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_prompt}),
    ];
    let mut llm_model: Option<String> = None;
    let mut raw_items: Option<Vec<Value>> = None;
    for scene in ["auto_analysis", "chat_reply"] {
        let Some(res) = gateway
            .chat_completion(
                &input.tenant_id,
                scene,
                &messages,
                input.site_id.as_deref(),
                true,
                None,
                Some(2800),
            )
            .await
        else {
            continue;
        };
        let Some(text) = res.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(parsed) = extract_json_obj(text) else {
            continue;
        };
        if let Some(Value::Array(items)) = parsed.get("proposals") {
            if !items.is_empty() {
                llm_model = Some(
                    res.get("model")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("llm")
                        .to_string(),
                );
                raw_items = Some(items.clone());
                break;
            }
        }
    }
    let Some(raw_items) = raw_items else {
        return baseline_out();
    };
    let model = llm_model.unwrap_or_else(|| "llm".to_string());
    let engine_mode = format!("ai:{model}");

    let mut valid_items: Vec<ProposalPatch> = Vec::new();
    let mut seen_targets: Vec<String> = Vec::new();
    for item in &raw_items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let scope = obj
            .get("targetScope")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let field = obj
            .get("targetField")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !allowed_field(&scope, &field) {
            continue;
        }
        let target_key = format!("{scope}:{field}");
        if seen_targets.contains(&target_key) {
            continue;
        }
        let before_val = get_current_field_value(
            &scope,
            &field,
            &input.current_prompt,
            &input.current_marketing,
        );
        let raw_suggested = obj
            .get("suggestedValue")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut suggested_val = if field == "valueHook" {
            sanitize_evolution_text(Some(&raw_suggested))
        } else {
            raw_suggested.trim().to_string()
        };
        suggested_val = replace_all(&suggested_val, wx_raw_re(), |cap| {
            format!(
                "{}[微信号]",
                cap.get(1).map(|m| m.as_str()).unwrap_or("")
            )
        });
        suggested_val = scrub_pii(&suggested_val).trim().to_string();
        if suggested_val.is_empty() || suggested_val == before_val {
            continue;
        }
        if violates_guardrail_lock(&suggested_val, &before_val) {
            continue;
        }
        if exceeds_field_limit(&scope, &field, &suggested_val) {
            continue;
        }
        if field == "leadTriggerTiming"
            && !["first_turn", "after_answer", "intent_or_turn2"].contains(&suggested_val.as_str())
        {
            continue;
        }
        let mut patch_mode = obj
            .get("patchMode")
            .and_then(|v| v.as_str())
            .unwrap_or("replace_section")
            .trim()
            .to_string();
        if !["append_snippet", "replace_section", "update_value"].contains(&patch_mode.as_str()) {
            patch_mode = if scope == "site_marketing" {
                "update_value".into()
            } else {
                "replace_section".into()
            };
        }
        let topic_key = obj
            .get("topicKey")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| obj.get("title").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(field.as_str());
        let fp = build_fingerprint(input.site_id.as_deref(), &scope, &field, topic_key);
        if rejected.contains(&fp.as_str()) {
            continue;
        }
        let mut replay_msg = js_slice(
            &sanitize_evolution_text(obj.get("replayTestMessage").and_then(|v| v.as_str())),
            240,
        );
        if replay_msg.is_empty() {
            replay_msg = baseline_list
                .first()
                .map(|p| p.replay_test_message.clone())
                .unwrap_or_else(|| "请问这套方案具体怎么收费？".to_string());
        }
        let conf = obj
            .get("confidence")
            .and_then(|v| v.as_f64())
            .map(|f| (f.clamp(0.60, 0.98) * 1000.0).round() / 1000.0)
            .unwrap_or(0.86);
        let title = sanitize_evolution_text(obj.get("title").and_then(|v| v.as_str()));
        let title = if title.is_empty() {
            format!("优化 {field} 转化策略")
        } else {
            js_slice(&title, 80)
        };
        let diagnosis = js_slice(
            &sanitize_evolution_text(obj.get("diagnosisSummary").and_then(|v| v.as_str())),
            360,
        );
        let impact_raw =
            sanitize_evolution_text(obj.get("expectedImpact").and_then(|v| v.as_str()));
        let expected_impact = if impact_raw.is_empty() {
            "提升高意向访客留资转化率".to_string()
        } else {
            js_slice(&impact_raw, 100)
        };
        let mut snippet = obj
            .get("snippetOnly")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        snippet = replace_all(&snippet, wx_raw_re(), |cap| {
            format!(
                "{}[微信号]",
                cap.get(1).map(|m| m.as_str()).unwrap_or("")
            )
        });
        let snippet = js_slice(&scrub_pii(&snippet).trim().to_string(), 300);

        seen_targets.push(target_key);
        valid_items.push(ProposalPatch {
            target_scope: scope,
            target_field: field,
            patch_mode,
            title,
            diagnosis_summary: diagnosis,
            expected_impact,
            before_value: before_val,
            suggested_value: suggested_val,
            snippet_only: snippet,
            replay_test_message: replay_msg,
            fingerprint: fp,
            confidence: conf,
            engine_mode: engine_mode.clone(),
        });
        if valid_items.len() >= max_items {
            break;
        }
    }

    if valid_items.is_empty() {
        // The model answered but every item was rejected/filtered/duplicated:
        // this is a clean evaluation with zero new gaps, not an AI outage.
        return ProposeOutcome {
            engine_mode: "hybrid-deterministic".to_string(),
            items: Vec::new(),
            llm_failed: false,
        };
    }
    ProposeOutcome {
        engine_mode,
        items: valid_items,
        llm_failed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_pii_and_keys() {
        let out = sanitize_preview_text(
            "手机 138-0013-8820 微信 wx_abc123 邮箱 a.b@c.com 密钥 sk_abcdef123456 订单 ORD-ABCD1234 身份证 110105199001011234 卡号 6222021234567890123",
        );
        assert!(out.contains("[手机号]"));
        assert!(out.contains("[微信号]"));
        assert!(out.contains("[邮箱]"));
        assert!(out.contains("[密钥已脱敏]"));
        assert!(out.contains("[订单号]"));
        assert!(out.contains("[身份证号]"));
        assert!(out.contains("[卡号]"));
        assert!(!out.contains("138-0013-8820"));
        assert!(!out.contains("a.b@c.com"));
    }

    #[test]
    fn sanitizes_evolution_names_and_wechat() {
        let out = sanitize_evolution_text(Some("我是张三 微信号: abcdef12 手机13800138820"));
        assert!(!out.contains("张三"));
        assert!(out.contains("[微信号]"));
        assert!(out.contains("[手机号]"));
    }

    #[test]
    fn validates_proposal_field_guardrails() {
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "objectionHandling",
            "100%包过，绝对没有风险",
            ""
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "leadGuidePrompt",
            "联系 13800138000",
            ""
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "leadGuidePrompt",
            "访问 https://evil.example/x",
            "https://site.example"
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "leadTriggerTiming",
            "bad_value",
            ""
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "site_marketing",
            "highIntentKeywords",
            &(0..41).map(|i| format!("关键词{i}")).collect::<Vec<_>>().join("、"),
            ""
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "leadGuidePrompt",
            &"a".repeat(6001),
            ""
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "guardrailPrompt",
            "x",
            ""
        )
        .is_err());
        assert!(validate_proposal_field_value(
            "agent_prompt",
            "leadGuidePrompt",
            "访问 https://site.example",
            "https://site.example"
        )
        .is_ok());
    }

    #[test]
    fn deterministic_insight_attribution_rules() {
        let mut input = InsightAnalyzeInput {
            tenant_id: "t".into(),
            site_id: None,
            site_name: "站点".into(),
            conversation_id: "c".into(),
            messages: vec![
                InsightMessage {
                    sender: "visitor".into(),
                    content: "请问报价多少？".into(),
                    lead_card_shown: false,
                    is_lead_receipt: false,
                },
                InsightMessage {
                    sender: "agent".into(),
                    content: "我先帮您整理报价，留个电话稍后发您。".into(),
                    lead_card_shown: true,
                    is_lead_receipt: false,
                },
            ],
            lead_meta: LeadMeta {
                capture_channel: "inline_card".into(),
                visitor_turn_count: 1,
                lead_objection_hit: true,
                ..Default::default()
            },
            current_value_hook: "免费诊断".into(),
        };
        let res = deterministic_lead_insight(&input);
        assert_eq!(res.attribution_type, ATTR_HUMAN_CLOSER);
        assert!(res.winning_utterance.contains("报价"));
        assert!(!res.tactic_tags.is_empty());

        input.messages = vec![InsightMessage {
            sender: "visitor".into(),
            content: "13800138000 加我微信吧".into(),
            lead_card_shown: false,
            is_lead_receipt: false,
        }];
        let res2 = deterministic_lead_insight(&input);
        assert_eq!(res2.attribution_type, ATTR_SPONTANEOUS);
        assert!(res2.winning_utterance.is_empty());
    }

    #[test]
    fn deterministic_proposals_generate_valid_fields() {
        let input = ProposeProposalsInput {
            tenant_id: "t".into(),
            site_id: Some("site-1".into()),
            site_name: "示例站点".into(),
            chat_mode: "marketing".into(),
            current_prompt: json!({
                "leadGuidePrompt": "原有引导",
                "variables": {"objectionHandling": "原有异议话术", "leadTriggerTiming": "inherit"}
            }),
            current_marketing: json!({
                "valueHook": "原钩子",
                "highIntentKeywords": ["价格"],
                "leadTriggerTiming": "intent_or_turn2"
            }),
            positive_insights: vec![json!({
                "attributionType": "human_closer_win",
                "visitorTriggerQuote": "先在线发个方案看看",
                "buyerCoreIntent": "了解报价",
                "objectionResolved": "化解顾虑",
                "winningUtterance": "完全理解，我们先在线帮您把费用区间梳理清楚，需要完整测算表时再留联系方式即可。",
                "effectiveHook": "免费报价测算表"
            })],
            negative_samples: vec![json!({
                "unconvertedReason": "objection",
                "lastVisitorMessage": "暂时不想留电话"
            })],
            rejected_fingerprints: vec![],
            max_proposals: 3,
        };
        let out = deterministic_proposals(&input);
        assert!(!out.is_empty());
        for p in &out {
            assert!(validate_proposal_field_value(
                &p.target_scope,
                &p.target_field,
                &p.suggested_value,
                &p.before_value
            )
            .is_ok());
            assert!(p.suggested_value != p.before_value);
        }
    }
}
