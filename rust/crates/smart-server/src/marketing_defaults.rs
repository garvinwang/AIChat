//! Port of apps/api/src/lib/marketing-defaults.ts.

use crate::util::{js_number_to_string, js_or, js_slice, js_string, js_truthy};
use fancy_regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEFAULT_HIGH_INTENT_KEYWORDS: &[&str] = &[
    "价格", "报价", "费用", "怎么收费", "多少钱", "方案", "私有化", "定制", "演示", "合作", "咨询",
    "律师", "老师", "诊断", "预约", "评估", "电话", "联系",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuickActionButton {
    pub id: String,
    pub label: String,
    pub icon: String,
    pub action_type: String,
    pub payload: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_hours: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LeadCustomField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extraction_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LeadFormConfig {
    pub enabled: bool,
    pub title: String,
    pub subtitle: String,
    pub phone_label: String,
    pub phone_placeholder: String,
    pub ask_name: bool,
    pub ask_wechat: bool,
    pub submit_text: String,
    pub privacy_note: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub require_phone: bool,
    pub custom_fields: Vec<LeadCustomField>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MarketingConfig {
    pub persona_name: String,
    pub persona_title: String,
    pub persona_avatar: String,
    pub persona_tone: String,
    pub value_hook: String,
    pub sla_text: String,
    pub lead_trigger_timing: String,
    pub high_intent_keywords: Vec<String>,
    pub custom_system_prompt: String,
    pub lead_form_config: LeadFormConfig,
    pub quick_actions: Vec<QuickActionButton>,
    pub persist_visitor_history: bool,
    pub show_citations: bool,
}

fn default_persona_name(site_name: &str) -> String {
    let re = Regex::new(r"^示例站点\s*[·•\-]\s*").expect("regex");
    let stripped = re.replace(site_name, "").into_owned();
    let short = js_slice(&stripped, 6);
    format!("{}{}", short, "顾问")
}

fn normalize_avatar_value(raw: Option<&Value>, fallback: &str) -> String {
    let s = match raw {
        Some(v) if js_truthy(Some(v)) => js_string(Some(v)),
        _ => String::new(),
    }
    .trim()
    .to_string();
    if ["consultant", "lawyer", "teacher", "support"].contains(&s.as_str()) {
        return s;
    }
    let re = Regex::new(r"(?i)^https?://[^\s/$.?#].[^\s]*$").expect("regex");
    if re.is_match(&s).unwrap_or(false) {
        return js_slice(&s, 500);
    }
    fallback.to_string()
}

pub fn normalize_chat_mode(raw: Option<&Value>) -> &'static str {
    match raw.and_then(|v| v.as_str()) {
        Some("service") => "service",
        Some("marketing") => "marketing",
        Some("hybrid") => "hybrid",
        _ => "hybrid",
    }
}

pub fn build_default_marketing_config(site_name: &str, chat_mode: &str) -> MarketingConfig {
    let high_intent_keywords: Vec<String> = DEFAULT_HIGH_INTENT_KEYWORDS
        .iter()
        .map(|s| s.to_string())
        .collect();
    MarketingConfig {
        persona_name: default_persona_name(site_name),
        persona_title: "专属方案顾问".to_string(),
        persona_avatar: "consultant".to_string(),
        persona_tone: "专业亲切、自然像真人沟通，简洁明了不啰嗦".to_string(),
        value_hook: "免费 1 对 1 专属诊断与方案评估".to_string(),
        sla_text: "10 分钟内专属专家回电".to_string(),
        lead_trigger_timing: "intent_or_turn2".to_string(),
        high_intent_keywords,
        custom_system_prompt: String::new(),
        lead_form_config: LeadFormConfig {
            enabled: chat_mode != "service",
            title: "留下您的手机号，安排专家免费沟通".to_string(),
            subtitle: "仅用于本次咨询回访，信息严格保密".to_string(),
            phone_label: "手机号".to_string(),
            phone_placeholder: "请输入 11 位手机号".to_string(),
            ask_name: true,
            ask_wechat: false,
            submit_text: "立即预约回电".to_string(),
            privacy_note: "隐私保护 · 不会向第三方泄露您的联系方式".to_string(),
            channel: None,
            require_phone: false,
            custom_fields: vec![],
        },
        quick_actions: vec![
            QuickActionButton {
                id: "qa_phone".into(),
                label: "咨询电话".into(),
                icon: "phone".into(),
                action_type: "instant_reply".into(),
                payload: "您可以随时拨打我们的官方咨询热线，工作日与周末均有专属顾问接听。".into(),
                phone_number: Some("400-800-8820".into()),
                service_hours: Some("每日 09:00 - 21:00".into()),
                enabled: true,
            },
            QuickActionButton {
                id: "qa_lead".into(),
                label: "预约免费诊断".into(),
                icon: "spark".into(),
                action_type: "open_lead_card".into(),
                payload: "".into(),
                phone_number: None,
                service_hours: None,
                enabled: true,
            },
            QuickActionButton {
                id: "qa_pricing".into(),
                label: "版本与报价".into(),
                icon: "tag".into(),
                action_type: "send_question".into(),
                payload: "请问有哪些版本和收费方案？".into(),
                phone_number: None,
                service_hours: None,
                enabled: true,
            },
        ],
        persist_visitor_history: false,
        show_citations: chat_mode != "marketing",
    }
}

pub fn normalize_marketing_config(
    raw: Option<&Value>,
    site_name: &str,
    chat_mode: &str,
) -> MarketingConfig {
    let def = build_default_marketing_config(site_name, chat_mode);
    let empty = serde_json::Map::new();
    let src = match raw {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };

    let lf = match src.get("leadFormConfig") {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };

    let timing_raw = js_or(src.get("leadTriggerTiming"), &def.lead_trigger_timing);
    let lead_trigger_timing = if ["first_turn", "after_answer", "intent_or_turn2"].contains(&timing_raw.as_str()) {
        timing_raw
    } else {
        def.lead_trigger_timing.clone()
    };

    let quick_actions: Vec<QuickActionButton> = match src.get("quickActions") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|item| matches!(item, Value::Object(_)))
            .take(6)
            .enumerate()
            .map(|(idx, item)| {
                let obj = item.as_object().expect("object");
                let at = js_or(obj.get("actionType"), "send_question");
                let action_type = if ["instant_reply", "send_question", "open_lead_card", "open_link"]
                    .contains(&at.as_str())
                {
                    at
                } else {
                    "send_question".to_string()
                };
                QuickActionButton {
                    id: js_or(obj.get("id"), &format!("qa_{}", idx + 1)),
                    label: js_slice(&js_or(obj.get("label"), "快捷咨询"), 16),
                    icon: js_or(obj.get("icon"), "spark"),
                    action_type,
                    payload: js_or(obj.get("payload"), ""),
                    phone_number: if js_truthy(obj.get("phoneNumber")) {
                        Some(js_string(obj.get("phoneNumber")))
                    } else {
                        None
                    },
                    service_hours: if js_truthy(obj.get("serviceHours")) {
                        Some(js_string(obj.get("serviceHours")))
                    } else {
                        None
                    },
                    enabled: !matches!(obj.get("enabled"), Some(Value::Bool(false))),
                }
            })
            .collect(),
        _ => def.quick_actions.clone(),
    };

    let high_intent_keywords: Vec<String> = match src.get("highIntentKeywords") {
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|k| js_string(Some(k)).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => def.high_intent_keywords.clone(),
    };

    let key_clean_re = Regex::new(r"[^a-zA-Z0-9_\u{4e00}-\u{9fa5}]").expect("regex");

    let custom_fields: Vec<LeadCustomField> = match lf.get("customFields") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|f| matches!(f, Value::Object(_)))
            .take(8)
            .enumerate()
            .map(|(idx, f)| {
                let obj = f.as_object().expect("object");
                let raw_type = js_or(obj.get("type"), "text");
                let field_type = if ["select", "number", "textarea"].contains(&raw_type.as_str()) {
                    raw_type
                } else {
                    "text".to_string()
                };
                let raw_key_before = js_or(obj.get("key"), &format!("field_{}", idx + 1));
                let raw_key_sanitized = key_clean_re.replace_all(raw_key_before.trim(), "_");
                let raw_key = js_slice(&raw_key_sanitized, 40);
                let key_for_label = if raw_key.is_empty() {
                    format!("field_{}", idx + 1)
                } else {
                    raw_key.clone()
                };
                let raw_label_fallback = if js_truthy(obj.get("label")) {
                    js_string(obj.get("label"))
                } else if !raw_key.is_empty() {
                    raw_key.clone()
                } else {
                    format!("自定义字段 {}", idx + 1)
                };
                let label = js_slice(raw_label_fallback.trim(), 32);
                let options = match obj.get("options") {
                    Some(Value::Array(opts)) => Some(
                        opts.iter()
                            .map(|o| js_string(Some(o)).trim().to_string())
                            .filter(|s| !s.is_empty())
                            .take(12)
                            .collect::<Vec<_>>(),
                    ),
                    _ => None,
                };
                LeadCustomField {
                    key: key_for_label,
                    label,
                    field_type,
                    placeholder: if js_truthy(obj.get("placeholder")) {
                        Some(js_slice(js_string(obj.get("placeholder")).trim(), 60))
                    } else {
                        None
                    },
                    options,
                    required: js_truthy(obj.get("required")),
                    extraction_hint: if js_truthy(obj.get("extractionHint")) {
                        Some(js_slice(js_string(obj.get("extractionHint")).trim(), 120))
                    } else {
                        None
                    },
                }
            })
            .collect(),
        _ => def.lead_form_config.custom_fields.clone(),
    };

    MarketingConfig {
        persona_name: {
            let t = js_or(src.get("personaName"), &def.persona_name).trim().to_string();
            if t.is_empty() { def.persona_name.clone() } else { t }
        },
        persona_title: {
            let t = js_or(src.get("personaTitle"), &def.persona_title).trim().to_string();
            if t.is_empty() { def.persona_title.clone() } else { t }
        },
        persona_avatar: normalize_avatar_value(src.get("personaAvatar"), &def.persona_avatar),
        persona_tone: {
            let t = js_or(src.get("personaTone"), &def.persona_tone).trim().to_string();
            if t.is_empty() { def.persona_tone.clone() } else { t }
        },
        value_hook: {
            let t = js_or(src.get("valueHook"), &def.value_hook).trim().to_string();
            if t.is_empty() { def.value_hook.clone() } else { t }
        },
        sla_text: {
            let t = js_or(src.get("slaText"), &def.sla_text).trim().to_string();
            if t.is_empty() { def.sla_text.clone() } else { t }
        },
        lead_trigger_timing,
        high_intent_keywords,
        custom_system_prompt: js_or(src.get("customSystemPrompt"), ""),
        lead_form_config: LeadFormConfig {
            enabled: match lf.get("enabled") {
                Some(Value::Bool(b)) => *b,
                _ => def.lead_form_config.enabled,
            },
            title: js_or(lf.get("title"), &def.lead_form_config.title),
            subtitle: js_or(lf.get("subtitle"), &def.lead_form_config.subtitle),
            phone_label: js_or(lf.get("phoneLabel"), &def.lead_form_config.phone_label),
            phone_placeholder: js_or(
                lf.get("phonePlaceholder"),
                &def.lead_form_config.phone_placeholder,
            ),
            ask_name: match lf.get("askName") {
                Some(Value::Bool(b)) => *b,
                _ => def.lead_form_config.ask_name,
            },
            ask_wechat: match lf.get("askWechat") {
                Some(Value::Bool(b)) => *b,
                _ => def.lead_form_config.ask_wechat,
            },
            submit_text: js_or(lf.get("submitText"), &def.lead_form_config.submit_text),
            privacy_note: js_or(lf.get("privacyNote"), &def.lead_form_config.privacy_note),
            channel: lf
                .get("channel")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            require_phone: match lf.get("requirePhone") {
                Some(Value::Bool(b)) => *b,
                _ => false,
            },
            custom_fields,
        },
        quick_actions,
        persist_visitor_history: js_truthy(src.get("persistVisitorHistory")),
        show_citations: match src.get("showCitations") {
            Some(Value::Bool(b)) => *b,
            _ => chat_mode != "marketing",
        },
    }
}

// Unused helper retained to mirror JS number formatting if needed later.
#[allow(dead_code)]
pub fn number_to_string(f: f64) -> String {
    js_number_to_string(f)
}
