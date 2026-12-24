//! Port of the persona / conversation state machine in apps/ai-engine/app/main.py
//! (tasks 3.3): prompt profile + marketing config normalization, lead detection,
//! persona system prompt, deterministic replies, LLM message building and payload
//! finalization (`_finalize_chat_payload`), plus `/v1/chat/respond` & `/v1/chat/stream`.

use crate::ai_gateway::{ProviderGateway, StreamEvent};
use crate::ai_runtime::verify_internal_token;
use crate::ai_rag::hybrid_search_chunks;
use crate::state::AppState;
use crate::util::js_number_to_string;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use fancy_regex::{Captures, Regex};
use futures_util::stream;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::mpsc;

pub const DEFAULT_HIGH_INTENT_KEYWORDS: &[&str] = &[
    "价格",
    "报价",
    "费用",
    "怎么收费",
    "多少钱",
    "方案",
    "私有化",
    "定制",
    "演示",
    "合作",
    "咨询",
    "律师",
    "老师",
    "诊断",
    "预约",
    "评估",
    "电话",
    "联系",
    "怎么买",
    "试用",
];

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

pub fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n
            .as_f64()
            .map(js_number_to_string)
            .unwrap_or_else(|| n.to_string()),
        Value::String(s) => s.clone(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(_) => "{...}".to_string(),
    }
}

fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => format!("'{}'", s),
        other => py_str(other),
    }
}

fn or_str(v: Option<&Value>, fallback: &str) -> String {
    match v {
        Some(val) if py_truthy(Some(val)) => py_str(val),
        _ => fallback.to_string(),
    }
}

fn py_to_i64(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Some(Value::String(s)) => {
            let t = s.trim();
            if let Ok(i) = t.parse::<i64>() {
                Some(i)
            } else {
                t.parse::<f64>().ok().filter(|f| f.fract() == 0.0).map(|f| f as i64)
            }
        }
        _ => None,
    }
}

fn py_to_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn last_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_string()
    } else {
        chars[chars.len() - n..].iter().collect()
    }
}

// ---------------- Prompt profile / marketing config ----------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileVars {
    pub phone_guide_enabled: bool,
    pub phone_guide_level: String,
    pub lead_trigger_timing: String,
    pub max_reply_chars: i64,
    pub objection_handling: String,
    pub value_hook_override: String,
    pub sla_text_override: String,
    pub temperature: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptProfile {
    pub id: Option<String>,
    pub name: String,
    pub slug: String,
    pub category: String,
    pub version: i64,
    pub role_prompt: String,
    pub knowledge_prompt: String,
    pub lead_guide_prompt: String,
    pub guardrail_prompt: String,
    pub output_style_prompt: String,
    pub variables: ProfileVars,
}

fn valid_chat_mode(m: &str) -> bool {
    matches!(m, "hybrid" | "marketing" | "service")
}

pub fn normalize_prompt_profile(raw: Option<&Value>, chat_mode: &str) -> Option<PromptProfile> {
    let raw_obj = raw.and_then(|v| v.as_object())?;
    let vars_raw = raw_obj.get("variables").and_then(|v| v.as_object());
    let get_var = |k: &str| vars_raw.and_then(|m| m.get(k));

    let mut category = or_str(raw_obj.get("category"), chat_mode).trim().to_string();
    if !matches!(category.as_str(), "hybrid" | "marketing" | "service" | "custom") {
        category = chat_mode.to_string();
    }
    let phone_guide_enabled = match get_var("phoneGuideEnabled") {
        Some(Value::Bool(b)) => *b,
        _ => category != "service",
    };
    let default_level = if category == "marketing" {
        "proactive"
    } else {
        "balanced"
    };
    let mut level = or_str(get_var("phoneGuideLevel"), default_level).trim().to_string();
    if !matches!(level.as_str(), "gentle" | "balanced" | "proactive") {
        level = "balanced".to_string();
    }
    let mut timing = or_str(get_var("leadTriggerTiming"), "inherit").trim().to_string();
    if !matches!(
        timing.as_str(),
        "inherit" | "first_turn" | "after_answer" | "intent_or_turn2"
    ) {
        timing = "inherit".to_string();
    }
    let mut max_chars = match get_var("maxReplyChars") {
        Some(v) if py_truthy(Some(v)) => py_to_i64(Some(v)).unwrap_or(260),
        _ => 260,
    };
    max_chars = max_chars.clamp(80, 1500);
    let temp_val = get_var("temperature");
    let mut temp_override: Option<f64> = None;
    if let Some(tv) = temp_val {
        if !matches!(tv, Value::Null) && !matches!(tv, Value::String(s) if s.is_empty()) {
            temp_override = py_to_f64(Some(tv)).map(|x| x.clamp(0.0, 1.5));
        }
    }
    let id = raw_obj
        .get("id")
        .filter(|v| py_truthy(Some(v)))
        .map(py_str);
    let version = match raw_obj.get("version") {
        Some(v) if py_truthy(Some(v)) => py_to_i64(Some(v)).unwrap_or(1),
        _ => 1,
    };
    Some(PromptProfile {
        id,
        name: or_str(raw_obj.get("name"), "默认提示词").trim().to_string(),
        slug: or_str(raw_obj.get("slug"), "").trim().to_string(),
        category,
        version,
        role_prompt: or_str(raw_obj.get("rolePrompt"), "").trim().to_string(),
        knowledge_prompt: or_str(raw_obj.get("knowledgePrompt"), "").trim().to_string(),
        lead_guide_prompt: or_str(raw_obj.get("leadGuidePrompt"), "").trim().to_string(),
        guardrail_prompt: or_str(raw_obj.get("guardrailPrompt"), "").trim().to_string(),
        output_style_prompt: or_str(raw_obj.get("outputStylePrompt"), "").trim().to_string(),
        variables: ProfileVars {
            phone_guide_enabled,
            phone_guide_level: level,
            lead_trigger_timing: timing,
            max_reply_chars: max_chars,
            objection_handling: or_str(get_var("objectionHandling"), "").trim().to_string(),
            value_hook_override: or_str(get_var("valueHookOverride"), "").trim().to_string(),
            sla_text_override: or_str(get_var("slaTextOverride"), "").trim().to_string(),
            temperature: temp_override,
        },
    })
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketingCfg {
    pub persona_name: String,
    pub persona_title: String,
    pub persona_tone: String,
    pub value_hook: String,
    pub sla_text: String,
    pub hotline: String,
    pub lead_trigger_timing: String,
    pub high_intent_keywords: Vec<String>,
    pub custom_system_prompt: String,
    pub lead_form_enabled: bool,
    pub show_citations: bool,
    pub phone_guide_enabled: bool,
    pub phone_guide_level: String,
    pub max_reply_chars: i64,
    pub objection_handling: String,
    pub temperature_override: Option<f64>,
}

pub fn normalize_marketing_config(
    raw: Option<&Value>,
    site_name: &str,
    chat_mode: &str,
    prompt_profile: Option<&PromptProfile>,
) -> MarketingCfg {
    let empty = Map::new();
    let cfg = raw.and_then(|v| v.as_object()).unwrap_or(&empty);
    let pv = prompt_profile.map(|p| &p.variables);

    let persona_name = or_str(cfg.get("personaName"), &format!("{site_name}顾问"))
        .trim()
        .to_string();
    let persona_title = or_str(cfg.get("personaTitle"), "专属顾问")
        .trim()
        .to_string();
    let persona_tone = or_str(
        cfg.get("personaTone"),
        "专业亲切、简洁明了，像真人顾问一样自然沟通",
    )
    .trim()
    .to_string();

    let vh_ov = pv.map(|v| v.value_hook_override.as_str()).unwrap_or("");
    let value_hook = if !vh_ov.is_empty() {
        vh_ov.to_string()
    } else if py_truthy(cfg.get("valueHook")) {
        py_str(cfg.get("valueHook").unwrap())
    } else {
        "免费 1 对 1 专业诊断与定制方案".to_string()
    }
    .trim()
    .to_string();

    let sla_ov = pv.map(|v| v.sla_text_override.as_str()).unwrap_or("");
    let sla_text = if !sla_ov.is_empty() {
        sla_ov.to_string()
    } else if py_truthy(cfg.get("slaText")) {
        py_str(cfg.get("slaText").unwrap())
    } else {
        "10 分钟内专属专家回电".to_string()
    }
    .trim()
    .to_string();

    let prompt_timing = pv
        .map(|v| v.lead_trigger_timing.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("inherit")
        .trim()
        .to_string();
    let mut lead_trigger_timing = if matches!(
        prompt_timing.as_str(),
        "first_turn" | "after_answer" | "intent_or_turn2"
    ) {
        prompt_timing
    } else {
        or_str(cfg.get("leadTriggerTiming"), "intent_or_turn2")
            .trim()
            .to_string()
    };
    if !matches!(
        lead_trigger_timing.as_str(),
        "first_turn" | "after_answer" | "intent_or_turn2"
    ) {
        lead_trigger_timing = "intent_or_turn2".to_string();
    }

    let high_intent_keywords: Vec<String> = match cfg.get("highIntentKeywords") {
        Some(Value::Array(arr)) if !arr.is_empty() => arr
            .iter()
            .map(|k| py_str(k).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => DEFAULT_HIGH_INTENT_KEYWORDS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };

    let custom_system_prompt = or_str(cfg.get("customSystemPrompt"), "")
        .trim()
        .to_string();

    let lead_form_obj = cfg.get("leadFormConfig").and_then(|v| v.as_object());
    let mut lead_form_enabled = match lead_form_obj.and_then(|m| m.get("enabled")) {
        Some(v) => py_truthy(Some(v)),
        None => chat_mode != "service",
    };
    if let Some(pv) = pv {
        if pv.phone_guide_enabled == false {
            lead_form_enabled = false;
        }
    }

    let show_citations = match cfg.get("showCitations") {
        Some(Value::Bool(b)) => *b,
        _ => chat_mode != "marketing",
    };

    let mut hotline = String::new();
    if let Some(Value::Array(actions)) = cfg.get("quickActions") {
        for act in actions {
            let Some(ao) = act.as_object() else { continue };
            let enabled_is_not_false = !matches!(ao.get("enabled"), Some(Value::Bool(false)));
            if enabled_is_not_false && py_truthy(ao.get("phoneNumber")) {
                hotline = py_str(ao.get("phoneNumber").unwrap()).trim().to_string();
                break;
            }
        }
    }

    let phone_guide_enabled = pv
        .map(|v| v.phone_guide_enabled)
        .unwrap_or(chat_mode != "service");
    let default_level = if chat_mode == "marketing" {
        "proactive"
    } else {
        "balanced"
    };
    let phone_guide_level = match pv.map(|v| v.phone_guide_level.as_str()).filter(|s| !s.is_empty()) {
        Some(l) => l.to_string(),
        None => default_level.to_string(),
    };
    let max_reply_chars = pv.map(|v| v.max_reply_chars).filter(|v| *v != 0).unwrap_or(260);
    let objection_handling = pv
        .map(|v| v.objection_handling.clone())
        .unwrap_or_default()
        .trim()
        .to_string();
    let temperature_override = pv.and_then(|v| v.temperature);

    MarketingCfg {
        persona_name,
        persona_title,
        persona_tone,
        value_hook,
        sla_text,
        hotline: if hotline.is_empty() {
            "官方在线咨询".to_string()
        } else {
            hotline
        },
        lead_trigger_timing,
        high_intent_keywords,
        custom_system_prompt,
        lead_form_enabled,
        show_citations,
        phone_guide_enabled,
        phone_guide_level,
        max_reply_chars,
        objection_handling,
        temperature_override,
    }
}

// ---------------- Lead detection & PII scrubbing ----------------

const CN_DIGIT_MAP: &[(char, char)] = &[
    ('零', '0'),
    ('〇', '0'),
    ('一', '1'),
    ('幺', '1'),
    ('壹', '1'),
    ('二', '2'),
    ('两', '2'),
    ('贰', '2'),
    ('三', '3'),
    ('叁', '3'),
    ('四', '4'),
    ('肆', '4'),
    ('五', '5'),
    ('伍', '5'),
    ('六', '6'),
    ('陆', '6'),
    ('七', '7'),
    ('柒', '7'),
    ('八', '8'),
    ('捌', '8'),
    ('九', '9'),
    ('玖', '9'),
];

fn translate_cn_digits(text: &str) -> String {
    text.chars()
        .map(|ch| {
            CN_DIGIT_MAP
                .iter()
                .find(|(k, _)| *k == ch)
                .map(|(_, v)| *v)
                .unwrap_or(ch)
        })
        .collect()
}

pub fn detect_lead_contact(text: &str) -> Option<Value> {
    static PHONE_RE: OnceLock<Regex> = OnceLock::new();
    static CN_PHONE_RE: OnceLock<Regex> = OnceLock::new();
    static WX_HINT_RE: OnceLock<Regex> = OnceLock::new();
    static WX_RE: OnceLock<Regex> = OnceLock::new();
    static WX_PHONE_SAME_RE: OnceLock<Regex> = OnceLock::new();
    let phone_re = PHONE_RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(?:\+?86[\s\-]?)?(1[3-9]\d)[\s\-\.]?(\d{4})[\s\-\.]?(\d{4})(?!\d)")
            .expect("regex")
    });
    let cn_phone_re = CN_PHONE_RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(1[3-9]\d)[\s\-]?(\d{4})[\s\-]?(\d{4})(?!\d)").expect("regex")
    });
    let wx_hint_re =
        WX_HINT_RE.get_or_init(|| Regex::new(r"(?i)(?:微信|vx|wx|wechat|v信)").expect("regex"));
    let wx_re = WX_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:微信|微信号|vx|wx|wechat|v信)[\s:：号是]*(?P<wx>[a-zA-Z][a-zA-Z0-9_\-]{4,24}|1[3-9]\d{9})",
        )
        .expect("regex")
    });
    let wx_same_re = WX_PHONE_SAME_RE.get_or_init(|| {
        Regex::new(r"(?:微信同号|同微|同微信|手机同微|微信就是手机)").expect("regex")
    });

    let g = |cap: &Captures, i: usize| -> String {
        cap.get(i).map(|m| m.as_str().to_string()).unwrap_or_default()
    };
    let mut phone = String::new();
    if let Ok(Some(cap)) = phone_re.captures(text) {
        phone = format!("{}{}{}", g(&cap, 1), g(&cap, 2), g(&cap, 3));
    }
    if phone.is_empty() {
        let translated = translate_cn_digits(text);
        if let Ok(Some(cap)) = cn_phone_re.captures(&translated) {
            phone = format!("{}{}{}", g(&cap, 1), g(&cap, 2), g(&cap, 3));
        }
    }

    let mut wechat = String::new();
    if wx_hint_re.is_match(text).unwrap_or(false) {
        if let Ok(Some(cap)) = wx_re.captures(text) {
            wechat = g(&cap, 1).trim().to_string();
        }
    }
    if wechat.is_empty() && !phone.is_empty() && wx_same_re.is_match(text).unwrap_or(false) {
        wechat = phone.clone();
    }
    if !phone.is_empty() || !wechat.is_empty() {
        let mut obj = Map::new();
        if !phone.is_empty() {
            obj.insert("phone".into(), json!(phone));
        }
        if !wechat.is_empty() {
            obj.insert("wechat".into(), json!(wechat));
        }
        return Some(Value::Object(obj));
    }
    None
}

pub fn is_high_intent(text: &str, keywords: &[String]) -> bool {
    let lower = text.to_lowercase();
    keywords
        .iter()
        .any(|k| lower.contains(&k.to_lowercase()))
}

pub fn is_phone_objection(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?:不想留|不留电话|不留手机|不方便接|别打电话|不要打电话|先发文字|先在线|怕骚扰|先看看)",
        )
        .expect("regex")
    });
    re.is_match(text).unwrap_or(false)
}

pub fn scrub_pii(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        vec![
            (
                Regex::new(r"\b(?:sk|omd_dev|whsec|pk)_[A-Za-z0-9_\-]{6,}\b").expect("regex"),
                "[密钥已脱敏]",
            ),
            (
                Regex::new(r"(?<!\d)1[3-9]\d[\-\s]?\d{4}[\-\s]?\d{4}(?!\d)").expect("regex"),
                "[手机号]",
            ),
            (
                Regex::new(r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}\b")
                    .expect("regex"),
                "[邮箱]",
            ),
            (
                Regex::new(r"(?<!\d)[1-9]\d{5}(?:19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[\dXx](?!\d)")
                    .expect("regex"),
                "[身份证号]",
            ),
            (
                Regex::new(r"(?i)\bORD-[A-Za-z0-9\-]{4,}\b").expect("regex"),
                "[订单号]",
            ),
            (Regex::new(r"(?i)\bSF\d{8,}\b").expect("regex"), "[运单号]"),
            (
                Regex::new(r"(?<!\d)\d{16,19}(?!\d)").expect("regex"),
                "[卡号]",
            ),
        ]
    });
    let mut cleaned = text.to_string();
    for (re, repl) in res {
        cleaned = replace_all(&cleaned, re, |_| (*repl).to_string());
    }
    cleaned
}

pub fn strip_frontstage_jargon(text: &str) -> String {
    static CONF_RE: OnceLock<Regex> = OnceLock::new();
    static GUARD_RE: OnceLock<Regex> = OnceLock::new();
    static RAG_RE: OnceLock<Regex> = OnceLock::new();
    let conf_re = CONF_RE
        .get_or_init(|| Regex::new(r"（?(?:检索|知识库)?置信度[偏低不高：\s\d%]*）?").expect("regex"));
    let guard_re = GUARD_RE.get_or_init(|| Regex::new(r"防幻觉护栏").expect("regex"));
    let rag_re = RAG_RE.get_or_init(|| Regex::new(r"(?i)Hybrid\s*RAG").expect("regex"));
    let cleaned = text.trim();
    let cleaned = replace_all(cleaned, conf_re, |_| String::new());
    let cleaned = replace_all(&cleaned, guard_re, |_| "专属顾问核实机制".to_string());
    let cleaned = replace_all(&cleaned, rag_re, |_| "资料库".to_string());
    cleaned.trim().to_string()
}

fn render_template_vars(text: &str, vars: &HashMap<&str, String>) -> String {
    if text.is_empty() {
        return String::new();
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\{\{\s*([a-zA-Z0-9_]+)\s*\}\}").expect("regex"));
    replace_all(text, re, |cap| {
        let key = cap.get(1).map(|m| m.as_str().trim()).unwrap_or("");
        match vars.get(key) {
            Some(v) if !v.is_empty() => v.clone(),
            _ => cap.get(0).map(|m| m.as_str().to_string()).unwrap_or_default(),
        }
    })
}

// ---------------- Request model ----------------

#[derive(Clone, Debug)]
pub struct Policy {
    pub confidence_threshold: f64,
    pub refund_cap_cny: f64,
    pub supervisor_enabled: bool,
}

#[derive(Clone, Debug)]
pub struct ProcedureCtx {
    pub name: String,
    pub trigger_desc: String,
    pub steps_md: String,
    pub require_auth: bool,
}

#[derive(Clone, Debug)]
pub struct ChatRequest {
    pub tenant_id: String,
    pub site_id: String,
    pub site_name: String,
    pub conversation_id: String,
    pub message: String,
    pub hmac_verified: bool,
    pub current_url: Option<String>,
    pub history: Vec<Value>,
    pub procedures: Vec<ProcedureCtx>,
    pub policy: Policy,
    pub chat_mode: String,
    pub marketing_config: Value,
    pub prompt_profile: Option<Value>,
    pub lead_captured: bool,
    pub detected_lead_now: Option<Value>,
    pub turn_count: i64,
}

impl ChatRequest {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or_else(|| "Invalid request payload".to_string())?;
        let req_string = |k: &str| -> Result<String, String> {
            match obj.get(k) {
                Some(Value::String(s)) => Ok(s.clone()),
                _ => Err(format!("Field required: {k}")),
            }
        };
        let tenant_id = req_string("tenantId")?;
        let site_id = req_string("siteId")?;
        let site_name = req_string("siteName")?;
        let conversation_id = req_string("conversationId")?;
        let message = req_string("message")?;
        let hmac_verified = obj
            .get("hmacVerified")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let current_url = match obj.get("currentUrl") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        let history = match obj.get("history") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        let mut procedures = Vec::new();
        if let Some(Value::Array(arr)) = obj.get("procedures") {
            for p in arr {
                let Some(po) = p.as_object() else { continue };
                let s = |k: &str| -> String {
                    po.get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                procedures.push(ProcedureCtx {
                    name: s("name"),
                    trigger_desc: s("triggerDesc"),
                    steps_md: s("stepsMd"),
                    require_auth: po
                        .get("requireAuth")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                });
            }
        }
        let policy = match obj.get("policy").and_then(|v| v.as_object()) {
            Some(po) => Policy {
                confidence_threshold: py_to_f64(po.get("confidenceThreshold")).unwrap_or(72.0),
                refund_cap_cny: py_to_f64(po.get("refundCapCny")).unwrap_or(500.0),
                supervisor_enabled: po
                    .get("supervisorEnabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
            },
            None => Policy {
                confidence_threshold: 72.0,
                refund_cap_cny: 500.0,
                supervisor_enabled: true,
            },
        };
        let chat_mode = obj
            .get("chatMode")
            .and_then(|v| v.as_str())
            .unwrap_or("hybrid")
            .to_string();
        let marketing_config = match obj.get("marketingConfig") {
            Some(v) if v.is_object() => v.clone(),
            _ => json!({}),
        };
        let prompt_profile = match obj.get("promptProfile") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.clone()),
        };
        let lead_captured = obj
            .get("leadCaptured")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let detected_lead_now = match obj.get("detectedLeadNow") {
            None | Some(Value::Null) => None,
            Some(v) if v.is_object() => Some(v.clone()),
            _ => None,
        };
        let turn_count = match obj.get("turnCount") {
            None | Some(Value::Null) => 1,
            Some(v) => py_to_i64(Some(v)).unwrap_or(1),
        };
        Ok(ChatRequest {
            tenant_id,
            site_id,
            site_name,
            conversation_id,
            message,
            hmac_verified,
            current_url,
            history,
            procedures,
            policy,
            chat_mode,
            marketing_config,
            prompt_profile,
            lead_captured,
            detected_lead_now,
            turn_count,
        })
    }
}

// ---------------- Context / state machine ----------------

pub struct ChatCtx {
    pub text: String,
    pub chat_mode: String,
    pub prompt_profile: Option<PromptProfile>,
    pub cfg: MarketingCfg,
    pub chunks: Vec<Value>,
    pub rag_engine: String,
    pub top_score: f64,
    pub citations: Vec<Value>,
    pub detected_now: Option<Value>,
    pub already_captured: bool,
    pub explicit_handoff: bool,
    pub show_lead_card: bool,
    pub has_live_llm: bool,
    pub chat_runtime: Value,
}

fn chunk_score(c: &Value) -> f64 {
    c.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0)
}

fn chunk_str(c: &Value, key: &str) -> String {
    c.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn contact_label(detected: &Value) -> String {
    if let Some(phone) = detected.get("phone").filter(|v| py_truthy(Some(v))) {
        let p = py_str(phone);
        format!("手机号 {}****{}", first_chars(&p, 3), last_chars(&p, 4))
    } else {
        let wx = match detected.get("wechat") {
            Some(v) => py_str(v),
            None => "None".to_string(),
        };
        format!("微信号 {wx}")
    }
}

fn should_show_lead_card(
    chat_mode: &str,
    cfg: &MarketingCfg,
    text: &str,
    turn_count: i64,
    already_captured: bool,
    detected_now: Option<&Value>,
    handoff: bool,
) -> bool {
    if already_captured || detected_now.map(|v| py_truthy(Some(v))).unwrap_or(false) {
        return false;
    }
    if is_phone_objection(text) {
        return false;
    }
    let explicit_request = ["回电", "联系我", "留电话", "留手机", "给我打电话", "预约专家"]
        .iter()
        .any(|k| text.contains(k));
    if explicit_request {
        return true;
    }
    if !cfg.lead_form_enabled || !cfg.phone_guide_enabled {
        return false;
    }
    if chat_mode == "service" {
        return false;
    }
    if cfg.lead_trigger_timing == "first_turn" || cfg.lead_trigger_timing == "after_answer" {
        return true;
    }
    if cfg.phone_guide_level == "proactive" {
        return true;
    }
    is_high_intent(text, &cfg.high_intent_keywords) || turn_count >= 2 || handoff
}

fn build_followups(
    chat_mode: &str,
    cfg: &MarketingCfg,
    text: &str,
    chunks: &[Value],
    lead_done: bool,
    show_lead_card: bool,
) -> Vec<String> {
    let mut suggestions: Vec<String> = Vec::new();
    if lead_done {
        suggestions.push("多久能接到顾问回电？".to_string());
        suggestions.push("我可以提前准备哪些资料？".to_string());
    } else {
        if text.contains("价格") || text.contains("报价") || text.contains("收费") {
            suggestions.push("不同版本核心区别是什么？".to_string());
            suggestions.push("支持先免费试用或评估吗？".to_string());
        } else if text.contains("部署") || text.contains("接入") || text.contains("私有化") {
            suggestions.push("私有化部署需要什么服务器配置？".to_string());
            suggestions.push("最快多久可以上线使用？".to_string());
        } else if !chunks.is_empty() {
            let title = chunk_str(&chunks[0], "sourceTitle").trim().to_string();
            if !title.is_empty() && title.chars().count() <= 18 {
                suggestions.push(format!("展开讲讲「{title}」的细节"));
            }
            suggestions.push("适合我们目前的情况吗？".to_string());
        } else {
            suggestions.push("具体服务流程和周期是怎样的？".to_string());
            suggestions.push("费用大概在什么范围？".to_string());
        }
        if (chat_mode == "marketing" || chat_mode == "hybrid")
            && cfg.phone_guide_enabled
            && !show_lead_card
            && !is_phone_objection(text)
        {
            suggestions.push(format!("预约{}免费沟通", cfg.persona_title));
        }
    }
    let mut deduped: Vec<String> = Vec::new();
    for item in suggestions {
        if !item.is_empty() && !deduped.contains(&item) {
            deduped.push(item);
        }
    }
    deduped.truncate(3);
    deduped
}

#[allow(clippy::too_many_arguments)]
fn build_persona_system_prompt(
    req: &ChatRequest,
    cfg: &MarketingCfg,
    chunks: &[Value],
    already_captured: bool,
    detected_now: Option<&Value>,
    show_lead_card: bool,
    prompt_profile: Option<&PromptProfile>,
) -> String {
    let chat_mode = if valid_chat_mode(&req.chat_mode) {
        req.chat_mode.clone()
    } else {
        "hybrid".to_string()
    };
    let current_url = req
        .current_url
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("官网页面")
        .to_string();
    let mut template_vars: HashMap<&str, String> = HashMap::new();
    template_vars.insert("siteName", req.site_name.clone());
    template_vars.insert("personaName", cfg.persona_name.clone());
    template_vars.insert("personaTitle", cfg.persona_title.clone());
    template_vars.insert("personaTone", cfg.persona_tone.clone());
    template_vars.insert("valueHook", cfg.value_hook.clone());
    template_vars.insert("slaText", cfg.sla_text.clone());
    template_vars.insert(
        "hotline",
        if cfg.hotline.is_empty() {
            "官方在线咨询".to_string()
        } else {
            cfg.hotline.clone()
        },
    );
    template_vars.insert("currentUrl", current_url.clone());
    template_vars.insert("chatMode", chat_mode.clone());
    template_vars.insert("maxReplyChars", cfg.max_reply_chars.to_string());

    let mut relevant_chunks: Vec<&Value> = chunks
        .iter()
        .filter(|c| chunk_score(c) >= 0.36)
        .collect();
    if relevant_chunks.is_empty() && !chunks.is_empty() {
        relevant_chunks = chunks.iter().take(2).collect();
    }
    let context_lines: Vec<String> = relevant_chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let kind = if c.get("sourceType").and_then(|v| v.as_str()) == Some("faq") {
                "FAQ"
            } else {
                "知识库"
            };
            format!(
                "[{}] ({} · {}): {}",
                i + 1,
                kind,
                chunk_str(c, "sourceTitle"),
                chunk_str(c, "content")
            )
        })
        .collect();
    let context_block = if context_lines.is_empty() {
        "（暂无直接对应的知识片段，请结合你的专业顾问角色先给出建设性、温和且诚实的沟通回应）".to_string()
    } else {
        context_lines.join("\n")
    };

    let mut proc_block = String::new();
    if !req.procedures.is_empty() {
        let mut proc_lines = Vec::new();
        for p in req.procedures.iter().take(6) {
            let auth_tag = if p.require_auth { " [需身份认证]" } else { "" };
            proc_lines.push(format!(
                "- 流程《{}》{}｜触发：{}｜步骤：{}",
                p.name,
                auth_tag,
                p.trigger_desc,
                first_chars(&p.steps_md, 200)
            ));
        }
        proc_block = format!(
            "\n\n【可参考的业务办理流程】\n{}",
            proc_lines.join("\n")
        );
    }

    let lead_rule: String = if let Some(det) = detected_now.filter(|v| py_truthy(Some(v))) {
        let label = contact_label(det);
        format!(
            "【实时留电状态：客户刚刚留下了 {label}】\n1. 请热情、真诚地确认已经收到对方联系方式（{label}），告知将马上安排资深{}在「{}」联系并提供「{}」。\n2. 如果客户在同一条消息里还询问了业务问题，请一并结合参考资料认真解答，不要只发一句干巴巴的回执。\n3. 绝对不要再次索要手机号！",
            cfg.persona_title, cfg.sla_text, cfg.value_hook
        )
    } else if already_captured {
        "【实时留电状态：客户本会话已留电】\n客户此前已经提供过手机号。请继续专注、专业地解答问题，绝对不要再次索要或催促留电！".to_string()
    } else if is_phone_objection(&req.message) {
        let guide = if !cfg.objection_handling.is_empty() {
            &cfg.objection_handling
        } else {
            "请礼貌尊重客户意愿，明确表示“完全没关系，您先在线问我就好，不会打扰您”，然后继续耐心解答业务问题。"
        };
        let objection_guide = render_template_vars(guide, &template_vars);
        format!(
            "【实时留电状态：客户暂不方便留电】\n本轮禁止展示或索要手机号！请遵循异议处理规范：{objection_guide}"
        )
    } else if show_lead_card && cfg.phone_guide_enabled {
        let level = cfg.phone_guide_level.as_str();
        let level_hint = if level == "proactive" {
            "本轮留电引导强度为【积极】：先简明回应核心关切，再清晰说明免费诊断价值，主动邀请在下方留手机号。"
        } else if level == "gentle" {
            "本轮留电引导强度为【温和】：以完整专业解答为主，末尾轻轻提一句如需 1 对 1 评估可在下方留号，保持低压力。"
        } else {
            "本轮留电引导强度为【标准平衡】：先给有价值的专业解答，再自然顺势引导在下方留手机号享受免费诊断。"
        };
        format!(
            "【实时留电状态：本轮适合自然引导留电】\n系统将在你的回复下方弹出快捷留电卡片。{level_hint}\n利益钩子：「{}」；回电承诺：「{}」。",
            cfg.value_hook, cfg.sla_text
        )
    } else {
        "【实时留电状态：建立信任与答疑期】本轮以专业、真诚地基于知识库解答客户问题为主，自然推进对话。".to_string()
    };

    let citation_rule = if cfg.show_citations {
        "如直接参考了上方资料，可自然融入口语化表达，必要时可在句末附 [1] 标注；"
    } else {
        "请把参考资料自然消化后用真人顾问口吻回复，不要输出 [1] [2] 这类生硬编号；"
    };

    let mut sections: Vec<String> = Vec::new();
    if let Some(pp) = prompt_profile {
        let role_txt = render_template_vars(&pp.role_prompt, &template_vars);
        let kb_txt = render_template_vars(&pp.knowledge_prompt, &template_vars);
        let lead_txt = render_template_vars(&pp.lead_guide_prompt, &template_vars);
        let guard_txt = render_template_vars(&pp.guardrail_prompt, &template_vars);
        let style_txt = render_template_vars(&pp.output_style_prompt, &template_vars);

        sections.push(if !role_txt.is_empty() {
            role_txt
        } else {
            format!(
                "你是「{}」的{}（对外身份：{}），说话风格：{}。",
                req.site_name, cfg.persona_name, cfg.persona_title, cfg.persona_tone
            )
        });
        if !kb_txt.is_empty() {
            sections.push(format!("【知识库问答规范】\n{kb_txt}"));
        }
        if chat_mode == "service" || !cfg.phone_guide_enabled {
            sections.push(
                "【当前站点服务策略】\n当前处于纯净客服解答状态，请专注基于参考业务资料准确解决客户问题，不要主动推销或索要手机号；仅当客户主动要求人工回电时礼貌记录联系方式。".to_string(),
            );
        } else {
            if !lead_txt.is_empty() {
                sections.push(format!("【手机号引导与转化策略】\n{lead_txt}"));
            }
            if !cfg.objection_handling.is_empty() {
                sections.push(format!(
                    "【客户婉拒留电异议处理】\n{}",
                    render_template_vars(&cfg.objection_handling, &template_vars)
                ));
            }
        }
        if !guard_txt.is_empty() {
            sections.push(format!("【合规与安全红线】\n{guard_txt}"));
        }
        if !style_txt.is_empty() {
            sections.push(format!("【回复风格与节奏】\n{style_txt}"));
        }
    } else {
        let mode_rule = if chat_mode == "marketing" {
            format!(
                "当前对话策略为【营销获客留电模式】：\n- 你的核心目标是在先简洁回应客户关切的同时，自然邀请客户留下手机号，以便安排{}在「{}」提供「{}」。\n- 语气像真人金牌顾问聊天，简短有力（一般 2~4 句话），避免长篇大论说教。",
                cfg.persona_title, cfg.sla_text, cfg.value_hook
            )
        } else if chat_mode == "service" {
            "当前对话策略为【专业客服解答模式】：\n- 优先基于参考资料准确、清晰、有条理地解决客户问题，无需主动索要客户手机号。\n- 如果遇到参考资料未涵盖的具体个案，请自然温和地表示将为其进一步核实或转接专属顾问，绝不说生硬的机器套话。".to_string()
        } else {
            format!(
                "当前对话策略为【先答疑再留电（双效混合模式）】：\n- 首先认真、直接、有价值地回答客户的问题；\n- 当客户表现出价格、方案、定制、个案咨询等意向或对话进入深入阶段时，顺势引导客户留下手机号，享受「{}」（{}）。",
                cfg.value_hook, cfg.sla_text
            )
        };
        sections.push(format!(
            "你是「{}」的{}（对外身份：{}）。\n说话风格：{}。\n\n{}",
            req.site_name, cfg.persona_name, cfg.persona_title, cfg.persona_tone, mode_rule
        ));
    }

    sections.push(lead_rule);
    sections.push(format!(
        "【平台全局不可违背红线】\n1. 始终以真实人类顾问口吻沟通，禁止向客户提及任何内部系统术语（置信度、知识库未命中、RAG、Hybrid RAG、切片、防幻觉护栏、Prompt、AI 引擎、工具调用、siteKey、API）。\n2. 禁止编造参考资料中未提及的精确价格承诺、虚假折扣或内部密钥；不确定具体个案时，自然说明需要结合实际情况评估并建议由专家进一步沟通。\n3. {citation_rule}\n4. 涉及退款/减免金额超过 {} 元时，温和告知需要由专属人工顾问为您提交审核处理。\n5. 当前客户浏览页面：{current_url}。",
        req.policy.refund_cap_cny as i64
    ));
    if !cfg.custom_system_prompt.is_empty() {
        let rendered_custom = render_template_vars(&cfg.custom_system_prompt, &template_vars);
        sections.push(format!("【当前站点补充提示词与专属话术】\n{rendered_custom}"));
    }
    let final_prompt = sections
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    format!(
        "{final_prompt}{proc_block}\n\n【参考业务资料（知识库与 FAQ）】\n{context_block}"
    )
}

pub async fn prepare_chat_context(
    gateway: &ProviderGateway,
    pool: &PgPool,
    req: &ChatRequest,
) -> ChatCtx {
    let text = req.message.trim().to_string();
    let chat_mode = if valid_chat_mode(&req.chat_mode) {
        req.chat_mode.clone()
    } else {
        "hybrid".to_string()
    };
    let prompt_profile = normalize_prompt_profile(req.prompt_profile.as_ref(), &chat_mode);
    let cfg = normalize_marketing_config(
        Some(&req.marketing_config),
        &req.site_name,
        &chat_mode,
        prompt_profile.as_ref(),
    );
    let audience = if req.hmac_verified {
        "authenticated"
    } else {
        "public"
    };
    let effective_site_id = if !req.site_id.is_empty()
        && req.site_id != "00000000-0000-0000-0000-000000000000"
    {
        Some(req.site_id.as_str())
    } else {
        None
    };
    let (chunks, rag_engine) = hybrid_search_chunks(
        gateway,
        pool,
        &req.tenant_id,
        &text,
        effective_site_id,
        Some(audience),
        5,
        true,
    )
    .await;
    let top_score = chunks.first().map(chunk_score).unwrap_or(0.42);
    let raw_citations: Vec<Value> = chunks
        .iter()
        .filter(|c| chunk_score(c) >= 0.45)
        .map(|c| {
            json!({
                "title": format!("《{}》", chunk_str(c, "sourceTitle")),
                "score": chunk_score(c),
            })
        })
        .collect();
    let citations = if cfg.show_citations {
        raw_citations
    } else {
        Vec::new()
    };

    let detected_now = match req.detected_lead_now.as_ref().filter(|v| py_truthy(Some(v))) {
        Some(v) => Some(v.clone()),
        None => detect_lead_contact(&text),
    };
    let already_captured = req.lead_captured;
    let explicit_handoff = ["转人工", "人工客服", "人工班主任", "找主管", "投诉"]
        .iter()
        .any(|k| text.contains(k));
    let tc_raw = if req.turn_count == 0 { 1 } else { req.turn_count };
    let turn_count = tc_raw.max(1);
    let show_lead_card = should_show_lead_card(
        &chat_mode,
        &cfg,
        &text,
        turn_count,
        already_captured,
        detected_now.as_ref(),
        explicit_handoff,
    );
    let chat_runtime = gateway
        .resolver
        .get_active_chat_runtime(&req.tenant_id, effective_site_id)
        .await;
    let has_live_llm = chat_runtime
        .get("configured")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    ChatCtx {
        text,
        chat_mode,
        prompt_profile,
        cfg,
        chunks,
        rag_engine,
        top_score,
        citations,
        detected_now,
        already_captured,
        explicit_handoff,
        show_lead_card,
        has_live_llm,
        chat_runtime,
    }
}

fn format_sla_phrase(sla_text: &str) -> String {
    let clean = if sla_text.is_empty() {
        "10 分钟内专属专家回电"
    } else {
        sla_text
    }
    .trim();
    if ["回电", "联系", "回复", "响应", "跟进"]
        .iter()
        .any(|k| clean.contains(k))
    {
        format!("预计 **{clean}**")
    } else {
        format!("将在 **{clean}** 与您联系")
    }
}

struct DetReply {
    reply: String,
    handoff: bool,
    handoff_reason: Option<String>,
    sentiment: String,
    top_score: f64,
    tool_calls: Vec<Value>,
    show_lead_card: bool,
}

fn build_deterministic_reply(req: &ChatRequest, ctx: &ChatCtx) -> DetReply {
    let text = ctx.text.as_str();
    let chat_mode = ctx.chat_mode.as_str();
    let cfg = &ctx.cfg;
    let chunks = &ctx.chunks;
    let mut top_score = ctx.top_score;
    let detected_now = ctx.detected_now.as_ref().filter(|v| py_truthy(Some(v)));
    let already_captured = ctx.already_captured;
    let explicit_handoff = ctx.explicit_handoff;
    let mut show_lead_card = ctx.show_lead_card;

    let mut tool_calls: Vec<Value> = Vec::new();
    let mut handoff = false;
    let mut handoff_reason: Option<String> = None;
    let mut sentiment = "平和".to_string();
    let mut reply = String::new();

    if let Some(det) = detected_now {
        sentiment = "高意向".to_string();
        let label = contact_label(det);
        tool_calls.push(json!({
            "name": "lead_capture_upsert",
            "args": format!("site='{}', contact='{label}'", req.site_name),
            "result": "status='captured', owner='专属顾问队列'",
            "status": "ok",
        }));
        reply = format!(
            "太好了，我已经记下您的联系方式（{label}）！\n\n我这边马上安排资深{}跟进，{}，为您提供 **{}**。在等待期间，您还有其他想先了解的细节吗？",
            cfg.persona_title,
            format_sla_phrase(&cfg.sla_text),
            cfg.value_hook
        );
        top_score = top_score.max(0.94);
        show_lead_card = false;
    } else if explicit_handoff {
        handoff = true;
        sentiment = "急迫".to_string();
        handoff_reason = Some("访客主动请求转接人工坐席 · 已携带页面与对话上下文入队".to_string());
        reply = format!(
            "好的，我马上帮您转接专属{}，并同步您刚才的沟通内容，很快就会为您跟进处理。",
            cfg.persona_title
        );
        if chat_mode != "service" && !already_captured {
            reply.push_str(&format!(
                "\n\n您也可以在下方留下手机号，方便{}第一时间回电联系您（{}）。",
                cfg.persona_title,
                format_sla_phrase(&cfg.sla_text)
            ));
        }
    } else if ["账单", "多扣", "超额", "减免", "退款"]
        .iter()
        .any(|k| text.contains(k))
    {
        static AMOUNT_RE: OnceLock<Regex> = OnceLock::new();
        let amount_re = AMOUNT_RE.get_or_init(|| Regex::new(r"(\d{3,6})").expect("regex"));
        let amount: i64 = amount_re
            .captures(text)
            .ok()
            .flatten()
            .and_then(|cap| {
                cap.get(1)
                    .and_then(|m| m.as_str().parse::<i64>().ok())
            })
            .unwrap_or(1280);
        tool_calls.push(json!({
            "name": "billing_get_overage_detail",
            "args": format!("site='{}', month='current'", req.site_name),
            "result": format!("overage_cny={amount}, peak_source='api_key_usage'"),
            "status": "ok",
        }));
        if req.policy.supervisor_enabled && (amount as f64) > req.policy.refund_cap_cny {
            handoff = true;
            sentiment = "焦虑".to_string();
            handoff_reason = Some(format!(
                "命中金额护栏（涉及金额 {amount} 元 > 自动审批上限 {} 元）· 已转人工财务审批",
                req.policy.refund_cap_cny as i64
            ));
            reply = format!(
                "我这边已经帮您核对到本期相关计费明细（涉及金额约 {amount} 元）。\n\n因为涉及金额较高，需要由专属人工顾问为您提交进一步审核与减免方案，我已帮您加急转接处理。"
            );
            top_score = 0.68;
        } else {
            reply = format!(
                "已帮您核实相关账单与退款规则：涉及金额 {amount} 元在快速受理范围内，我可以为您登记核销单并在 1 个工作日内按原路退回。"
            );
            top_score = top_score.max(0.91);
        }
    } else if text.to_uppercase().contains("ORD-")
        || ["订单", "物流", "发货", "教材"]
            .iter()
            .any(|k| text.contains(k))
    {
        static ORDER_RE: OnceLock<Regex> = OnceLock::new();
        let order_re =
            ORDER_RE.get_or_init(|| Regex::new(r"ORD-[A-Za-z0-9\-]+").expect("regex"));
        let upper = text.to_uppercase();
        let order_id = order_re
            .captures(&upper)
            .ok()
            .flatten()
            .and_then(|cap| cap.get(0).map(|m| m.as_str().to_string()))
            .unwrap_or_else(|| "ORD-20261204".to_string());
        tool_calls.push(json!({
            "name": "order_query_logistics",
            "args": format!("order_id='{order_id}'"),
            "result": "status='运输中', carrier='顺丰速运', tracking='SF1029485712', eta='明日 14:00前'",
            "status": "ok",
        }));
        reply = format!(
            "我帮您查到订单 **{order_id}** 的最新进度：\n- 物流状态：运输中（顺丰速运 SF1029485712）\n- 预计送达：明日 14:00 前\n\n如果收件地址或签收时间有变更，随时告诉我帮您协调处理。"
        );
        top_score = top_score.max(0.94);
    } else if is_phone_objection(text) {
        show_lead_card = false;
        reply = "完全理解，没关系的！您先在对话框里随便问我就好，绝不会反复打扰您。\n\n您可以先告诉我您最关心哪方面（比如功能、版本区别或具体使用场景），我先把核心信息发给您参考。".to_string();
        if let Some(first) = chunks.first() {
            if chunk_score(first) >= 0.45 {
                reply.push_str(&format!(
                    "\n\n先供您参考一段相关说明：{}",
                    first_chars(chunk_str(first, "content").trim(), 220)
                ));
            }
        }
    } else if chunks.first().map(|c| chunk_score(c) >= 0.45).unwrap_or(false) {
        let mut body = chunk_str(&chunks[0], "content").trim().to_string();
        if chunks.len() > 1 && chunk_score(&chunks[1]) >= 0.68 {
            body.push_str(&format!(
                "\n\n另外补充一点：{}",
                chunk_str(&chunks[1], "content").trim()
            ));
        }
        if (chat_mode == "marketing" || chat_mode == "hybrid")
            && show_lead_card
            && !already_captured
        {
            body.push_str(&format!(
                "\n\n如果您希望结合自己的具体情况做更细致的评估，可以把手机号发给我（或在下方直接提交），我安排资深{}跟进（{}），为您提供 **{}**。",
                cfg.persona_title,
                format_sla_phrase(&cfg.sla_text),
                cfg.value_hook
            ));
        }
        reply = body;
        if is_high_intent(text, &cfg.high_intent_keywords) {
            sentiment = "高意向".to_string();
        }
    } else if already_captured {
        reply = format!(
            "明白您关心的问题！我已经把这条诉求同步备注给正在对接您的{}了，稍后回电时会重点结合您的实际情况为您拆解。您还有其他想补充的背景信息吗？",
            cfg.persona_title
        );
    } else if (chat_mode == "marketing" || chat_mode == "hybrid") && cfg.phone_guide_enabled {
        sentiment = if is_high_intent(text, &cfg.high_intent_keywords) {
            "高意向".to_string()
        } else {
            "平和".to_string()
        };
        reply = format!(
            "您问的这个问题很关键，具体方案通常需要结合您的实际场景和需求细节来定，这样给您的建议才会更贴合、不走弯路。\n\n方便留个您的手机号吗？我立刻安排咱们这边的资深{}对接（{}），为您提供一次 **{}**。您也可以先简单说说您的具体情况，我先帮您做初步解答！",
            cfg.persona_title,
            format_sla_phrase(&cfg.sla_text),
            cfg.value_hook
        );
        if handoff_reason.is_none() {
            handoff_reason = Some(
                "后台备注：当前知识库未覆盖该细分问题，已由 AI 顾问自然承接并引导留电".to_string(),
            );
        }
    } else {
        handoff = true;
        handoff_reason = Some(format!(
            "后台备注：知识匹配分 {}% 低于阈值 {}%，已同步提醒人工顾问关注",
            (top_score * 100.0) as i64,
            req.policy.confidence_threshold as i64
        ));
        reply = format!(
            "您好，这个问题涉及比较具体的业务细节，为了给您一个最准确的答复，我已经同步请专属{}为您核实确认。\n\n您也可以先补充一下具体场景或相关编号，我这边同步整理给顾问，帮您更快处理。",
            cfg.persona_title
        );
    }

    DetReply {
        reply: strip_frontstage_jargon(&reply),
        handoff,
        handoff_reason,
        sentiment,
        top_score,
        tool_calls,
        show_lead_card,
    }
}

fn build_llm_messages(req: &ChatRequest, ctx: &ChatCtx) -> (String, Vec<Value>) {
    let system_prompt = build_persona_system_prompt(
        req,
        &ctx.cfg,
        &ctx.chunks,
        ctx.already_captured,
        ctx.detected_now.as_ref(),
        ctx.show_lead_card,
        ctx.prompt_profile.as_ref(),
    );
    let mut llm_messages: Vec<Value> = vec![json!({"role": "system", "content": system_prompt})];
    let skip = req.history.len().saturating_sub(10);
    for h in &req.history[skip..] {
        let sender_val = h
            .get("sender")
            .filter(|v| py_truthy(Some(v)))
            .or_else(|| h.get("senderType").filter(|v| py_truthy(Some(v))));
        let sender = sender_val.map(py_str).unwrap_or_default();
        let content = or_str(h.get("content"), "").trim().to_string();
        if content.is_empty() {
            continue;
        }
        if sender == "visitor" {
            llm_messages.push(json!({"role": "user", "content": content}));
        } else if sender == "ai" || sender == "agent" {
            llm_messages.push(json!({"role": "assistant", "content": content}));
        }
    }
    let text = ctx.text.as_str();
    let need_append = match llm_messages.last() {
        None => true,
        Some(last) => {
            last.get("role").and_then(|v| v.as_str()) != Some("user")
                || last.get("content").and_then(|v| v.as_str()) != Some(text)
        }
    };
    if need_append {
        llm_messages.push(json!({"role": "user", "content": text}));
    }
    (system_prompt, llm_messages)
}

fn lead_capture_tool_calls(req: &ChatRequest, detected_now: Option<&Value>) -> Vec<Value> {
    let Some(det) = detected_now.filter(|v| py_truthy(Some(v))) else {
        return Vec::new();
    };
    let label = contact_label(det);
    vec![json!({
        "name": "lead_capture_upsert",
        "args": format!("site='{}', contact='{label}'", req.site_name),
        "result": "status='captured', owner='专属顾问队列'",
        "status": "ok",
    })]
}

#[allow(clippy::too_many_arguments)]
fn finalize_chat_payload(
    req: &ChatRequest,
    ctx: &ChatCtx,
    reply: &str,
    top_score: f64,
    sentiment: &str,
    handoff: bool,
    handoff_reason: Option<&str>,
    tool_calls: Vec<Value>,
    engine_mode: &str,
    show_lead_card: bool,
) -> Value {
    let cfg = &ctx.cfg;
    let chunks = &ctx.chunks;
    let text = ctx.text.as_str();
    let has_detected = ctx.detected_now.as_ref().map(|v| py_truthy(Some(v))).unwrap_or(false);
    let lead_done = ctx.already_captured || has_detected;
    let followups = build_followups(
        &ctx.chat_mode,
        cfg,
        text,
        chunks,
        lead_done,
        show_lead_card,
    );
    let summary = format!(
        "访客在 {} 咨询：{}{}",
        req.site_name,
        first_chars(text, 48),
        if has_detected {
            "（已留电）"
        } else if handoff {
            "（已转人工）"
        } else {
            ""
        }
    );
    let copilot = if !chunks.is_empty() {
        format!(
            "建议回应要点：结合「{}」先直接确认访客诉求，再跟进预约沟通或办理时效。",
            chunk_str(&chunks[0], "sourceTitle")
        )
    } else {
        format!(
            "建议以{}口吻先安抚并确认访客核心需求，再引导留电或安排回访。",
            cfg.persona_title
        )
    };
    let (prompt_id, prompt_name, prompt_version) = match &ctx.prompt_profile {
        Some(pp) => (
            json!(pp.id),
            json!(pp.name),
            json!(pp.version),
        ),
        None => (Value::Null, Value::Null, Value::Null),
    };
    let kb_hit_count = chunks.iter().filter(|c| chunk_score(c) >= 0.45).count() as i64;
    let confidence = format!("{:.2}", top_score).parse::<f64>().unwrap_or(top_score);
    json!({
        "reply": strip_frontstage_jargon(reply),
        "confidence": confidence,
        "sentiment": sentiment,
        "handoff": handoff,
        "handoffReason": handoff_reason,
        "summary": summary,
        "copilotSuggestion": copilot,
        "citations": ctx.citations,
        "toolCalls": tool_calls,
        "engineMode": engine_mode,
        "followups": followups,
        "showLeadCard": show_lead_card && !lead_done,
        "detectedLead": ctx.detected_now,
        "personaName": cfg.persona_name,
        "personaTitle": cfg.persona_title,
        "promptId": prompt_id,
        "promptName": prompt_name,
        "promptVersion": prompt_version,
        "kbHitCount": kb_hit_count,
    })
}

pub async fn respond_chat(
    gateway: &ProviderGateway,
    pool: &PgPool,
    req: &ChatRequest,
) -> Value {
    let ctx = prepare_chat_context(gateway, pool, req).await;
    let cfg = &ctx.cfg;
    let rag_engine = ctx.rag_engine.clone();
    let engine_mode = format!("{rag_engine}-persona-{}", ctx.chat_mode);

    if ctx.explicit_handoff || !ctx.has_live_llm {
        let det = build_deterministic_reply(req, &ctx);
        return finalize_chat_payload(
            req,
            &ctx,
            &det.reply,
            det.top_score,
            &det.sentiment,
            det.handoff,
            det.handoff_reason.as_deref(),
            det.tool_calls,
            &engine_mode,
            det.show_lead_card,
        );
    }

    let (_, llm_messages) = build_llm_messages(req, &ctx);
    let llm_res = gateway
        .chat_completion(
            &req.tenant_id,
            "chat_reply",
            &llm_messages,
            Some(&req.site_id),
            false,
            cfg.temperature_override,
            None,
        )
        .await;
    if let Some(res) = llm_res {
        if let Some(llm_text) = res
            .get("text")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            let raw_reply = if req.policy.supervisor_enabled {
                scrub_pii(llm_text)
            } else {
                llm_text.to_string()
            };
            let has_detected = ctx
                .detected_now
                .as_ref()
                .map(|v| py_truthy(Some(v)))
                .unwrap_or(false);
            let top_score = ctx.top_score.max(if has_detected {
                0.94
            } else if !ctx.chunks.is_empty() {
                0.88
            } else {
                0.78
            });
            let sentiment = if has_detected
                || is_high_intent(&ctx.text, &ctx.cfg.high_intent_keywords)
            {
                "高意向"
            } else {
                "平和"
            };
            let model = res
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let engine_mode_llm = format!("llm({model})+{rag_engine}");
            let tool_calls = lead_capture_tool_calls(req, ctx.detected_now.as_ref());
            return finalize_chat_payload(
                req,
                &ctx,
                &raw_reply,
                top_score,
                sentiment,
                false,
                None,
                tool_calls,
                &engine_mode_llm,
                ctx.show_lead_card,
            );
        }
    }

    let det = build_deterministic_reply(req, &ctx);
    finalize_chat_payload(
        req,
        &ctx,
        &det.reply,
        det.top_score,
        &det.sentiment,
        det.handoff,
        det.handoff_reason.as_deref(),
        det.tool_calls,
        &format!("{engine_mode}-fallback"),
        det.show_lead_card,
    )
}

pub async fn stream_chat<F: FnMut(&str, &Value)>(
    gateway: &ProviderGateway,
    pool: &PgPool,
    req: &ChatRequest,
    emit: &mut F,
) {
    let cfg_preview = normalize_marketing_config(
        Some(&req.marketing_config),
        &req.site_name,
        &req.chat_mode,
        None,
    );
    emit(
        "status",
        &json!({"text": format!("{}正在输入…", cfg_preview.persona_name)}),
    );
    let ctx = prepare_chat_context(gateway, pool, req).await;
    let rag_engine = ctx.rag_engine.clone();
    let engine_mode = format!("{rag_engine}-persona-{}", ctx.chat_mode);
    let use_llm = ctx.has_live_llm && !ctx.explicit_handoff;
    if use_llm {
        let (_, llm_messages) = build_llm_messages(req, &ctx);
        let mut streamed_parts: Vec<String> = Vec::new();
        let mut meta_info: Option<Value> = None;
        {
            let mut on_event = |ev: StreamEvent| match ev {
                StreamEvent::Delta(text) => {
                    streamed_parts.push(text.clone());
                    emit("delta", &json!({"text": text}));
                }
                StreamEvent::Meta(m) => {
                    meta_info = Some(m);
                }
            };
            gateway
                .chat_completion_stream(
                    &req.tenant_id,
                    "chat_reply",
                    &llm_messages,
                    Some(&req.site_id),
                    ctx.cfg.temperature_override,
                    None,
                    &mut on_event,
                )
                .await;
        }
        if let Some(meta) = meta_info.as_ref() {
            if !streamed_parts.is_empty() {
                let full_text = streamed_parts.concat();
                let final_reply = if req.policy.supervisor_enabled {
                    scrub_pii(&full_text)
                } else {
                    full_text
                };
                let has_detected = ctx
                    .detected_now
                    .as_ref()
                    .map(|v| py_truthy(Some(v)))
                    .unwrap_or(false);
                let top_score = ctx.top_score.max(if has_detected {
                    0.94
                } else if !ctx.chunks.is_empty() {
                    0.88
                } else {
                    0.78
                });
                let sentiment = if has_detected
                    || is_high_intent(&ctx.text, &ctx.cfg.high_intent_keywords)
                {
                    "高意向"
                } else {
                    "平和"
                };
                let model = meta
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let engine_mode_llm = format!("llm({model})+{rag_engine}");
                let tool_calls = lead_capture_tool_calls(req, ctx.detected_now.as_ref());
                let done = finalize_chat_payload(
                    req,
                    &ctx,
                    &final_reply,
                    top_score,
                    sentiment,
                    false,
                    None,
                    tool_calls,
                    &engine_mode_llm,
                    ctx.show_lead_card,
                );
                emit("done", &done);
                return;
            }
        }
    }

    let det = build_deterministic_reply(req, &ctx);
    let full_reply = det.reply.clone();
    let chars: Vec<char> = full_reply.chars().collect();
    for chunk in chars.chunks(10) {
        let text: String = chunk.iter().collect();
        emit("delta", &json!({"text": text}));
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
    let done = finalize_chat_payload(
        req,
        &ctx,
        &det.reply,
        det.top_score,
        &det.sentiment,
        det.handoff,
        det.handoff_reason.as_deref(),
        det.tool_calls,
        &engine_mode,
        det.show_lead_card,
    );
    emit("done", &done);
}

// ---------------- HTTP handlers ----------------

fn parse_chat_body(body: &Bytes) -> Result<ChatRequest, Response> {
    let v: Value = serde_json::from_slice(body).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid request payload"})),
        )
            .into_response()
    })?;
    ChatRequest::from_value(&v).map_err(|msg| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": msg})),
        )
            .into_response()
    })
}

fn sse_bytes(event: &str, payload: &Value) -> Bytes {
    let body = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    Bytes::from(format!("event: {event}\ndata: {body}\n\n"))
}

pub async fn chat_respond_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let req = match parse_chat_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let res = respond_chat(&state.ai, &state.db, &req).await;
    Json(res).into_response()
}

pub async fn chat_stream_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let req = match parse_chat_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, std::convert::Infallible>>();
    let ai = state.ai.clone();
    let pool = state.db.clone();
    tokio::spawn(async move {
        let mut emit = |event: &str, payload: &Value| {
            let bytes = sse_bytes(event, payload);
            let _ = tx.send(Ok(bytes));
        };
        stream_chat(&ai, &pool, &req, &mut emit).await;
    });
    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut resp = Response::new(Body::from_stream(body_stream));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}


/// Probe helper: returns the prepared context + persona prompt + LLM messages.
pub async fn build_prompt_debug(
    gateway: &ProviderGateway,
    pool: &PgPool,
    req: &ChatRequest,
) -> Value {
    let ctx = prepare_chat_context(gateway, pool, req).await;
    let (system_prompt, messages) = build_llm_messages(req, &ctx);
    json!({
        "systemPrompt": system_prompt,
        "messages": messages,
        "cfg": &ctx.cfg,
        "chunks": &ctx.chunks,
        "detectedNow": &ctx.detected_now,
        "showLeadCard": ctx.show_lead_card,
        "citations": &ctx.citations,
        "topScore": ctx.top_score,
        "ragEngine": ctx.rag_engine,
        "chatMode": ctx.chat_mode,
        "promptProfile": &ctx.prompt_profile,
        "explicitHandoff": ctx.explicit_handoff,
        "alreadyCaptured": ctx.already_captured,
        "hasLiveLlm": ctx.has_live_llm,
    })
}

/// Probe helper: collects SSE events from stream_chat as [event, payload] pairs.
pub async fn chat_stream_events(
    gateway: &ProviderGateway,
    pool: &PgPool,
    req: &ChatRequest,
) -> Vec<Value> {
    let mut events: Vec<Value> = Vec::new();
    {
        let mut emit = |event: &str, payload: &Value| {
            events.push(json!([event, payload]));
        };
        stream_chat(gateway, pool, req, &mut emit).await;
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_lead_phone_cn_and_wechat() {
        assert_eq!(
            detect_lead_contact("微信：abc_12345"),
            Some(json!({"wechat": "abc_12345"}))
        );
        assert_eq!(
            detect_lead_contact("幺三八幺二三四五六七八"),
            Some(json!({"phone": "13812345678"}))
        );
        assert_eq!(
            detect_lead_contact("13812345678 微信同号"),
            Some(json!({"phone": "13812345678", "wechat": "13812345678"}))
        );
        assert_eq!(detect_lead_contact("没有联系方式"), None);
    }

    #[test]
    fn scrub_pii_patterns() {
        assert_eq!(
            scrub_pii("电话 138-1234-5678 邮箱 a.b@c.com ORD-ABCD1234 SF1234567890 6222021234567890123"),
            "电话 [手机号] 邮箱 [邮箱] [订单号] [运单号] [卡号]"
        );
        assert_eq!(
            scrub_pii("密钥 sk_abcdef123456"),
            "密钥 [密钥已脱敏]"
        );
        assert_eq!(scrub_pii("身份证 110105199001011234"), "身份证 [身份证号]");
    }

    #[test]
    fn strip_jargon_patterns() {
        assert_eq!(
            strip_frontstage_jargon("防幻觉护栏 Hybrid RAG 置信度85% 好"),
            "专属顾问核实机制 资料库 好"
        );
        assert_eq!(strip_frontstage_jargon("（检索置信度：72%）内容"), "内容");
    }

    #[test]
    fn normalize_prompt_profile_defaults() {
        let raw = json!({
            "id": 0,
            "name": "",
            "slug": " s ",
            "category": "custom",
            "version": "2",
            "variables": {
                "phoneGuideEnabled": false,
                "phoneGuideLevel": "bad",
                "leadTriggerTiming": "bad",
                "maxReplyChars": "9999",
                "temperature": "abc"
            }
        });
        let pp = normalize_prompt_profile(Some(&raw), "hybrid").unwrap();
        assert_eq!(pp.id, None);
        assert_eq!(pp.name, "默认提示词");
        assert_eq!(pp.slug, "s");
        assert_eq!(pp.category, "custom");
        assert_eq!(pp.version, 2);
        assert!(!pp.variables.phone_guide_enabled);
        assert_eq!(pp.variables.phone_guide_level, "balanced");
        assert_eq!(pp.variables.lead_trigger_timing, "inherit");
        assert_eq!(pp.variables.max_reply_chars, 1500);
        assert_eq!(pp.variables.temperature, None);
        assert!(normalize_prompt_profile(Some(&json!(null)), "hybrid").is_none());
    }

    #[test]
    fn normalize_marketing_config_overrides() {
        let raw = json!({
            "personaName": " 顾问甲 ",
            "leadTriggerTiming": "weird",
            "showCitations": "yes",
            "leadFormConfig": {"enabled": true},
            "quickActions": [
                {"enabled": false, "phoneNumber": "111"},
                {"phoneNumber": " 400-1 "}
            ],
            "highIntentKeywords": ["价格", "  "]
        });
        let pp_raw = json!({
            "variables": {
                "phoneGuideEnabled": false,
                "phoneGuideLevel": "gentle",
                "leadTriggerTiming": "after_answer",
                "maxReplyChars": 320,
                "objectionHandling": " 异议 ",
                "valueHookOverride": " 钩子 ",
                "slaTextOverride": " SLA ",
                "temperature": 0.7
            }
        });
        let pp = normalize_prompt_profile(Some(&pp_raw), "hybrid").unwrap();
        let cfg = normalize_marketing_config(Some(&raw), "官网", "hybrid", Some(&pp));
        assert_eq!(cfg.persona_name, "顾问甲");
        assert_eq!(cfg.hotline, "400-1");
        assert_eq!(cfg.lead_trigger_timing, "after_answer");
        assert_eq!(cfg.high_intent_keywords, vec!["价格".to_string()]);
        assert_eq!(cfg.lead_form_enabled, false);
        assert_eq!(cfg.show_citations, true);
        assert_eq!(cfg.phone_guide_enabled, false);
        assert_eq!(cfg.phone_guide_level, "gentle");
        assert_eq!(cfg.max_reply_chars, 320);
        assert_eq!(cfg.objection_handling, "异议");
        assert_eq!(cfg.value_hook, "钩子");
        assert_eq!(cfg.sla_text, "SLA");
        assert_eq!(cfg.temperature_override, Some(0.7));
    }
}


/// Port of POST /v1/prompts/test (PromptTestRequest) from main.py.
pub async fn run_prompt_test(
    gateway: &ProviderGateway,
    pool: &PgPool,
    req: &ChatRequest,
    dry_run_only: bool,
) -> Value {
    let started = std::time::Instant::now();
    let ctx = prepare_chat_context(gateway, pool, req).await;
    let cfg = &ctx.cfg;
    let rag_engine = ctx.rag_engine.clone();
    let (compiled_prompt, llm_messages) = build_llm_messages(req, &ctx);
    let rag_hits: Vec<Value> = ctx
        .chunks
        .iter()
        .map(|c| {
            json!({
                "chunkId": c.get("chunkId").cloned().unwrap_or(Value::Null),
                "sourceId": c.get("sourceId").cloned().unwrap_or(Value::Null),
                "sourceTitle": c.get("sourceTitle").cloned().unwrap_or(Value::Null),
                "sourceType": c.get("sourceType").cloned().unwrap_or_else(|| json!("knowledge")),
                "content": first_chars(&chunk_str(c, "content"), 400),
                "score": c.get("score").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let payload: Value = if dry_run_only {
        finalize_chat_payload(
            req,
            &ctx,
            "（仅编译提示词与知识检索预览，未触发真实大模型调用）",
            ctx.top_score,
            "平和",
            false,
            None,
            lead_capture_tool_calls(req, ctx.detected_now.as_ref()),
            &format!("dry-run+{rag_engine}"),
            ctx.show_lead_card,
        )
    } else if ctx.has_live_llm && !ctx.explicit_handoff {
        let llm_res = gateway
            .chat_completion(
                &req.tenant_id,
                "chat_reply",
                &llm_messages,
                Some(&req.site_id),
                false,
                cfg.temperature_override,
                None,
            )
            .await;
        match llm_res {
            Some(res)
                if res
                    .get("text")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .is_some() =>
            {
                let llm_text = res.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let raw_reply = if req.policy.supervisor_enabled {
                    scrub_pii(llm_text)
                } else {
                    llm_text.to_string()
                };
                let top_score = ctx
                    .top_score
                    .max(if !ctx.chunks.is_empty() { 0.9 } else { 0.8 });
                let has_detected = ctx
                    .detected_now
                    .as_ref()
                    .map(|v| py_truthy(Some(v)))
                    .unwrap_or(false);
                let sentiment = if has_detected
                    || is_high_intent(&ctx.text, &ctx.cfg.high_intent_keywords)
                {
                    "高意向"
                } else {
                    "平和"
                };
                let model = res
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                finalize_chat_payload(
                    req,
                    &ctx,
                    &raw_reply,
                    top_score,
                    sentiment,
                    false,
                    None,
                    lead_capture_tool_calls(req, ctx.detected_now.as_ref()),
                    &format!("llm({model})+{rag_engine}"),
                    ctx.show_lead_card,
                )
            }
            _ => {
                let det = build_deterministic_reply(req, &ctx);
                finalize_chat_payload(
                    req,
                    &ctx,
                    &det.reply,
                    det.top_score,
                    &det.sentiment,
                    det.handoff,
                    det.handoff_reason.as_deref(),
                    det.tool_calls,
                    &format!("{rag_engine}-llm-fallback"),
                    det.show_lead_card,
                )
            }
        }
    } else {
        let det = build_deterministic_reply(req, &ctx);
        finalize_chat_payload(
            req,
            &ctx,
            &det.reply,
            det.top_score,
            &det.sentiment,
            det.handoff,
            det.handoff_reason.as_deref(),
            det.tool_calls,
            &format!("{rag_engine}-persona-{}", ctx.chat_mode),
            det.show_lead_card,
        )
    };

    let mut out = payload.as_object().cloned().unwrap_or_default();
    out.insert("compiledSystemPrompt".into(), json!(compiled_prompt));
    out.insert("ragEngine".into(), json!(rag_engine));
    out.insert("ragHits".into(), json!(rag_hits));
    out.insert(
        "llmConfigured".into(),
        json!(
            ctx.chat_runtime
                .get("configured")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        ),
    );
    out.insert(
        "activeModel".into(),
        ctx.chat_runtime.get("model").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "activeProviderName".into(),
        ctx.chat_runtime
            .get("providerName")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert(
        "latencyMs".into(),
        json!(started.elapsed().as_millis() as i64),
    );
    Value::Object(out)
}

pub async fn prompt_test_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "Invalid request payload"})),
            )
                .into_response()
        }
    };
    let dry_run_only = v
        .get("dryRunOnly")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let req = match ChatRequest::from_value(&v) {
        Ok(r) => r,
        Err(msg) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": msg})),
            )
                .into_response()
        }
    };
    let res = run_prompt_test(&state.ai, &state.db, &req, dry_run_only).await;
    Json(res).into_response()
}
