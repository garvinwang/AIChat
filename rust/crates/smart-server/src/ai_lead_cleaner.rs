//! Port of apps/ai-engine/app/lead_cleaner.py (task 3.4): deterministic lead cleaning
//! rules + AI structured cleaning with deterministic guardrail merge.

use crate::ai_gateway::ProviderGateway;
use crate::util::{py_json_dumps, py_round_ndigits};
use fancy_regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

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

const MAJOR_CITIES: &[&str] = &[
    "北京", "上海", "广州", "深圳", "杭州", "成都", "重庆", "武汉", "南京", "苏州", "西安", "天津",
    "长沙", "郑州", "东莞", "佛山", "宁波", "青岛", "合肥", "无锡", "厦门", "福州", "济南", "沈阳",
    "大连", "昆明", "哈尔滨", "长春", "石家庄", "太原", "南昌", "南宁", "贵阳", "海口", "兰州",
    "银川", "西宁", "呼和浩特", "乌鲁木齐", "珠海", "中山", "惠州", "温州", "嘉兴", "绍兴", "常州",
    "南通", "徐州", "泉州", "香港", "澳门", "台北",
];

const HIGH_INTENT_WORDS: &[&str] = &[
    "报价", "价格", "多少钱", "费用", "私有化", "定制", "演示", "合作", "合同", "紧急", "尽快", "今天",
    "本周", "安排", "回电", "联系", "方案", "部署", "购买", "律师", "起诉", "赔偿", "立案", "报名",
    "试听", "预约",
];

const SPAM_PATTERNS: &[&str] = &[r"^1(\d)\1{9}$", r"^1234567890\d$", r"^13800000000$"];

#[derive(Clone, Debug)]
pub struct LeadFieldDef {
    pub key: String,
    pub label: String,
    pub type_: String,
    pub options: Vec<String>,
    pub required: bool,
    pub extraction_hint: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LeadCleanRequest {
    pub tenant_id: String,
    pub site_id: Option<String>,
    pub site_name: String,
    pub raw_text: String,
    pub raw_form: Value,
    pub messages: Vec<Value>,
    pub existing_lead: Value,
    pub custom_field_defs: Vec<LeadFieldDef>,
}

impl LeadCleanRequest {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or_else(|| "Invalid request payload".to_string())?;
        let tenant_id = match obj.get("tenantId") {
            Some(Value::String(s)) => s.clone(),
            _ => return Err("Field required: tenantId".to_string()),
        };
        let site_id = match obj.get("siteId") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            _ => return Err("Invalid field: siteId".to_string()),
        };
        let site_name = match obj.get("siteName") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => "AIChat".to_string(),
            _ => return Err("Invalid field: siteName".to_string()),
        };
        let raw_text = match obj.get("rawText") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => String::new(),
            _ => return Err("Invalid field: rawText".to_string()),
        };
        let raw_form = match obj.get("rawForm") {
            Some(v) if v.is_object() => v.clone(),
            None | Some(Value::Null) => json!({}),
            _ => return Err("Invalid field: rawForm".to_string()),
        };
        let messages = match obj.get("messages") {
            Some(Value::Array(a)) => a.clone(),
            None | Some(Value::Null) => Vec::new(),
            _ => return Err("Invalid field: messages".to_string()),
        };
        let existing_lead = match obj.get("existingLead") {
            Some(v) if v.is_object() => v.clone(),
            None | Some(Value::Null) => json!({}),
            _ => return Err("Invalid field: existingLead".to_string()),
        };
        let mut defs = Vec::new();
        if let Some(Value::Array(arr)) = obj.get("customFieldDefs") {
            for d in arr {
                let Some(do_) = d.as_object() else { continue };
                let s = |k: &str| do_.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
                let options = do_
                    .get("options")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                defs.push(LeadFieldDef {
                    key: s("key"),
                    label: s("label"),
                    type_: do_
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("text")
                        .to_string(),
                    options,
                    required: do_.get("required").and_then(|v| v.as_bool()).unwrap_or(false),
                    extraction_hint: do_
                        .get("extractionHint")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                });
            }
        }
        Ok(LeadCleanRequest {
            tenant_id,
            site_id,
            site_name,
            raw_text,
            raw_form,
            messages,
            existing_lead,
            custom_field_defs: defs,
        })
    }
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

fn py_str(v: &Value) -> String {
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
            .map(|f| {
                if f == f.trunc() && f.abs() < 1e21 {
                    format!("{}", f as i64)
                } else {
                    format!("{f}")
                }
            })
            .unwrap_or_else(|| n.to_string()),
        Value::String(s) => s.clone(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter()
                .map(|x| match x {
                    Value::String(s) => format!("'{s}'"),
                    other => py_str(other),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(_) => "{...}".to_string(),
    }
}

fn py_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(Some(val)) => py_str(val),
        _ => String::new(),
    }
}

fn py_get_str_default(obj: &Map<String, Value>, key: &str, default: &str) -> String {
    match obj.get(key) {
        Some(v) => py_str(v),
        None => default.to_string(),
    }
}

fn not_none_or_empty(v: &Value) -> bool {
    !(v.is_null() || matches!(v, Value::String(s) if s.is_empty()))
}

fn first_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn translate_cn_digits(s: &str) -> String {
    s.chars()
        .map(|c| {
            CN_DIGIT_MAP
                .iter()
                .find(|(k, _)| *k == c)
                .map(|(_, v)| *v)
                .unwrap_or(c)
        })
        .collect()
}

fn normalize_phone_value(raw: Option<&Value>) -> String {
    if !py_truthy(raw) {
        return String::new();
    }
    let s = py_str(raw.unwrap()).trim().to_string();
    if s.starts_with("wx:") {
        return String::new();
    }
    static STRIP_RE: OnceLock<Regex> = OnceLock::new();
    let strip_re = STRIP_RE
        .get_or_init(|| Regex::new(r"[\s\-+()（）\.]").expect("regex"));
    let translated = translate_cn_digits(&s);
    let mut digits = strip_re.replace_all(&translated, "").into_owned();
    if digits.starts_with("0086") {
        digits = digits[4..].to_string();
    } else if digits.starts_with("86") && digits.chars().count() == 13 {
        digits = digits[2..].to_string();
    }
    static FULL_RE: OnceLock<Regex> = OnceLock::new();
    let full_re = FULL_RE.get_or_init(|| Regex::new(r"^1[3-9]\d{9}$").expect("regex"));
    if full_re.is_match(&digits).unwrap_or(false) {
        return digits.to_string();
    }
    static FIND_RE: OnceLock<Regex> = OnceLock::new();
    let find_re = FIND_RE
        .get_or_init(|| Regex::new(r"(?<!\d)(1[3-9]\d{9})(?!\d)").expect("regex"));
    if let Ok(Some(cap)) = find_re.captures(&digits) {
        return cap.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
    }
    String::new()
}

fn extract_phone_from_text(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    static PHONE_RE: OnceLock<Regex> = OnceLock::new();
    let phone_re = PHONE_RE.get_or_init(|| {
        Regex::new(r"(?<!\d)(?:\+?86[\s\-]?)?(1[3-9]\d)[\s\-\.]?(\d{4})[\s\-\.]?(\d{4})(?!\d)")
            .expect("regex")
    });
    if let Ok(Some(m)) = phone_re.captures(text) {
        let g = |i: usize| m.get(i).map(|x| x.as_str()).unwrap_or("");
        return format!("{}{}{}", g(1), g(2), g(3));
    }
    static CNSEQ_RE: OnceLock<Regex> = OnceLock::new();
    let cnseq_re = CNSEQ_RE.get_or_init(|| {
        Regex::new(r"[零〇一幺壹二两贰三叁四肆五伍六陆七柒八捌九玖0-9\s\-]{11,18}").expect("regex")
    });
    for m in cnseq_re.find_iter(text).flatten() {
        let p = normalize_phone_value(Some(&json!(m.as_str())));
        if !p.is_empty() {
            return p;
        }
    }
    String::new()
}

fn mentions_same_wechat(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)(微信同号|同微|同微信|手机同微|手机微信同号|微信就是手机|微信也是这个号|加我微信就行|同v|v同号)",
        )
        .expect("regex")
    });
    re.is_match(text).unwrap_or(false)
}

fn clean_wechat(raw: Option<&Value>, phone: &str, full_text: &str) -> String {
    let mut val = py_str_or_empty(raw).trim().to_string();
    if !val.is_empty() {
        if mentions_same_wechat(&val) && !phone.is_empty() {
            return phone.to_string();
        }
        static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
        let prefix_re = PREFIX_RE.get_or_init(|| {
            Regex::new(r"(?i)^(?:微信|微信号|vx|wx|wechat|v信)[\s:：号是]*").expect("regex")
        });
        val = prefix_re.replace_all(&val, "").trim().to_string();
        if val.contains(' ') {
            if let Some(first) = val.split_whitespace().next() {
                if first.chars().count() >= 5 {
                    val = first.to_string();
                }
            }
        }
        static WX_FULL_RE: OnceLock<Regex> = OnceLock::new();
        let wx_full_re =
            WX_FULL_RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_\-]{5,32}$").expect("regex"));
        if wx_full_re.is_match(&val).unwrap_or(false) {
            return val;
        }
    }
    static HINT_RE: OnceLock<Regex> = OnceLock::new();
    if HINT_RE
        .get_or_init(|| Regex::new(r"(?i)(?:微信|vx|wx|wechat|v信)").expect("regex"))
        .is_match(full_text)
        .unwrap_or(false)
    {
        static WX_RE: OnceLock<Regex> = OnceLock::new();
        let wx_re = WX_RE.get_or_init(|| {
            Regex::new(
                r"(?i)(?:微信|微信号|vx|wx|wechat|v信)[\s:：号是]*([a-zA-Z][a-zA-Z0-9_\-]{4,24}|1[3-9]\d{9})",
            )
            .expect("regex")
        });
        if let Ok(Some(m)) = wx_re.captures(full_text) {
            return m
                .get(1)
                .map(|x| x.as_str().trim().to_string())
                .unwrap_or_default();
        }
    }
    if !phone.is_empty() && mentions_same_wechat(full_text) {
        return phone.to_string();
    }
    String::new()
}

fn extract_email(raw: Option<&Value>, full_text: &str) -> String {
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    let email_re = EMAIL_RE.get_or_init(|| {
        Regex::new(r"[a-zA-Z0-9._%+\-]+@[a-zA-Z0-9.\-]+\.[a-zA-Z]{2,}").expect("regex")
    });
    let raw_s = py_str_or_empty(raw);
    for candidate in [raw_s.as_str(), full_text] {
        if let Ok(Some(m)) = email_re.find(candidate) {
            return m.as_str().to_lowercase();
        }
    }
    String::new()
}

fn extract_name(raw: Option<&Value>, full_text: &str) -> String {
    if let Some(rv) = raw {
        if py_truthy(Some(rv)) {
            let s = py_str(rv).trim().to_string();
            if !s.is_empty() {
                return first_chars(&s, 40);
            }
        }
    }
    let patterns: [&str; 3] = [
        r"(?:联系人|姓名|称呼|我叫|鄙姓)[\s:：]*([\x{4e00}-\x{9fa5}]{1,4}(?:先生|女士|总|经理|老师|律师|博士)?)",
        r"我姓([\x{4e00}-\x{9fa5}])",
        r"([\x{4e00}-\x{9fa5}]{1,2}(?:先生|女士|总))",
    ];
    let invalid_words = || -> Vec<String> {
        let mut v: Vec<String> = vec![
            "律师", "老师", "顾问", "专家", "经理", "客服", "人工", "公司", "科技", "集团", "我们",
            "这边", "企业", "客户", "访客",
        ]
        .into_iter()
        .map(|s| s.to_string())
        .collect();
        v.extend(MAJOR_CITIES.iter().map(|s| s.to_string()));
        v
    };
    for (idx, pat) in patterns.iter().enumerate() {
        let re = Regex::new(pat).expect("regex");
        if let Ok(Some(m)) = re.captures(full_text) {
            let found = m
                .get(1)
                .map(|x| x.as_str().trim().to_string())
                .unwrap_or_default();
            if idx == 1 {
                return format!("{found}先生/女士");
            }
            if !invalid_words().iter().any(|w| w == &found)
                && !["公司", "科技", "咨询", "部署", "想要", "了解"]
                    .iter()
                    .any(|c| found.contains(c))
            {
                return first_chars(&found, 30);
            }
        }
    }
    String::new()
}

fn extract_company(raw: Option<&Value>, full_text: &str) -> String {
    if let Some(rv) = raw {
        if py_truthy(Some(rv)) {
            let s = py_str(rv).trim().to_string();
            if !s.is_empty() {
                return first_chars(&s, 80);
            }
        }
    }
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let prefix_re = PREFIX_RE
        .get_or_init(|| Regex::new(r"^(?:我是|我们是|来自|属于|在)").expect("regex"));
    static RE1: OnceLock<Regex> = OnceLock::new();
    let re1 = RE1.get_or_init(|| {
        Regex::new(
            r"(?:公司|企业|机构|单位)[\s:：是叫为]*([\x{4e00}-\x{9fa5}A-Za-z0-9（）()]{2,26}(?:有限公司|科技|集团|律所|事务所|工作室|教育|医疗|学院|平台|商贸|信息|网络))",
        )
        .expect("regex")
    });
    if let Ok(Some(m)) = re1.captures(full_text) {
        let val = m.get(1).map(|x| x.as_str().trim()).unwrap_or("");
        let val = prefix_re.replace_all(val, "");
        return first_chars(&val, 80);
    }
    static RE2: OnceLock<Regex> = OnceLock::new();
    let re2 = RE2.get_or_init(|| {
        Regex::new(
            r"([\x{4e00}-\x{9fa5}A-Za-z0-9]{2,18}(?:科技有限公司|有限公司|律师事务所|集团|工作室))",
        )
        .expect("regex")
    });
    if let Ok(Some(m)) = re2.captures(full_text) {
        let val = m.get(1).map(|x| x.as_str().trim()).unwrap_or("");
        let val = prefix_re.replace_all(val, "");
        return first_chars(&val, 80);
    }
    String::new()
}

fn extract_city(raw: Option<&Value>, full_text: &str) -> String {
    if let Some(rv) = raw {
        if py_truthy(Some(rv)) {
            let s = py_str(rv).trim().to_string();
            if !s.is_empty() {
                return first_chars(&s, 30);
            }
        }
    }
    for city in MAJOR_CITIES {
        if full_text.contains(city) {
            return (*city).to_string();
        }
    }
    String::new()
}

fn extract_budget(raw: Option<&Value>, full_text: &str) -> String {
    if let Some(rv) = raw {
        if py_truthy(Some(rv)) {
            let s = py_str(rv).trim().to_string();
            if !s.is_empty() {
                return first_chars(&s, 50);
            }
        }
    }
    static RE1: OnceLock<Regex> = OnceLock::new();
    let re1 = RE1.get_or_init(|| {
        Regex::new(
            r"(?:预算|标的|金额|大概|费用)[^\d]{0,6}(\d+(?:\.\d+)?(?:\s*[-~到至]\s*\d+(?:\.\d+)?)?\s*(?:万|w|W|k|K|千|元|块))",
        )
        .expect("regex")
    });
    if let Ok(Some(m)) = re1.captures(full_text) {
        let g = m.get(1).map(|x| x.as_str().replace(' ', "")).unwrap_or_default();
        return first_chars(&g, 50);
    }
    static RE2: OnceLock<Regex> = OnceLock::new();
    let re2 = RE2.get_or_init(|| {
        Regex::new(r"(\d+(?:\.\d+)?\s*[-~到至]\s*\d+(?:\.\d+)?\s*(?:万|w|W|k|K|元))")
            .expect("regex")
    });
    if let Ok(Some(m)) = re2.captures(full_text) {
        let g = m.get(1).map(|x| x.as_str().replace(' ', "")).unwrap_or_default();
        return first_chars(&g, 50);
    }
    String::new()
}

fn is_suspected_spam(phone: &str, wechat: &str, full_text: &str) -> bool {
    if !phone.is_empty() {
        for pat in SPAM_PATTERNS {
            let re = Regex::new(pat).expect("regex");
            if re.is_match(phone).unwrap_or(false) {
                return true;
            }
        }
    }
    static NON_WORD_RE: OnceLock<Regex> = OnceLock::new();
    let non_word_re =
        NON_WORD_RE.get_or_init(|| Regex::new(r"[\s\d\W]+").expect("regex"));
    let lower_full = full_text.to_lowercase();
    let stripped = non_word_re.replace_all(&lower_full, "");
    if phone.is_empty() && wechat.is_empty() {
        return true;
    }
    matches!(
        stripped.as_ref(),
        "test" | "testing" | "asdf" | "aaa" | "测试" | "随便测试"
    )
}

fn strip_contact_noise(s: &str) -> String {
    static RE1: OnceLock<Regex> = OnceLock::new();
    let re1 = RE1.get_or_init(|| {
        Regex::new(
            r"(?i)(?:手机|电话|联系方式|微信|vx|wx)[\s:：号是]*(?:(?:\+?86[\s\-]?)?[零〇一幺壹二两贰三叁四肆五伍六陆七柒八捌九玖0-9\s\-\.]{10,18}|[a-zA-Z][a-zA-Z0-9_\-]{4,24})",
        )
        .expect("regex")
    });
    static RE2: OnceLock<Regex> = OnceLock::new();
    let re2 = RE2.get_or_init(|| {
        Regex::new(r"(?<!\d)(?:\+?86[\s\-]?)?1[3-9]\d[\s\-\.]?\d{4}[\s\-\.]?\d{4}(?!\d)")
            .expect("regex")
    });
    static RE3: OnceLock<Regex> = OnceLock::new();
    let re3 = RE3.get_or_init(|| {
        Regex::new(r"(?i)(微信同号|同微|同微信|手机同微|手机微信同号)").expect("regex")
    });
    static RE4: OnceLock<Regex> = OnceLock::new();
    let re4 = RE4.get_or_init(|| Regex::new(r"[，,、；;\s]{2,}").expect("regex"));
    let s = re1.replace_all(s, "");
    let s = re2.replace_all(&s, "");
    let s = re3.replace_all(&s, "");
    let s = re4.replace_all(&s, "，");
    s.trim_matches(|c| matches!(c, '，' | ',' | '、' | '；' | ';' | ' '))
        .to_string()
}

pub fn deterministic_clean(req: &LeadCleanRequest) -> Value {
    let empty = Map::new();
    let form = req.raw_form.as_object().unwrap_or(&empty);
    let existing = req.existing_lead.as_object().unwrap_or(&empty);
    let form_custom = form
        .get("customFields")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let existing_custom = existing
        .get("customFields")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    let mut visitor_lines: Vec<String> = Vec::new();
    for m in &req.messages {
        let Some(mo) = m.as_object() else { continue };
        if py_truthy(mo.get("internalNote")) {
            continue;
        }
        let sender_val = match mo.get("senderType") {
            Some(v) => v.clone(),
            None => mo.get("sender").cloned().unwrap_or(Value::Null),
        };
        if sender_val.as_str() == Some("visitor") {
            visitor_lines.push(py_get_str_default(mo, "content", "").trim().to_string());
        }
    }

    let mut form_text_parts: Vec<String> = Vec::new();
    for (k, v) in form {
        if k == "customFields" && v.is_object() {
            for (ck, cv) in v.as_object().unwrap() {
                if not_none_or_empty(cv) {
                    form_text_parts.push(format!("{ck}: {}", py_str(cv)));
                }
            }
        } else if not_none_or_empty(v) {
            form_text_parts.push(format!("{k}: {}", py_str(v)));
        }
    }

    let candidate_parts = [
        req.raw_text.trim().to_string(),
        form_text_parts.join("\n"),
        visitor_lines.join("\n"),
    ];
    let combined_text = candidate_parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    let mut phone = normalize_phone_value(form.get("phone"));
    if phone.is_empty() {
        phone = extract_phone_from_text(&req.raw_text);
    }
    if phone.is_empty() {
        phone = extract_phone_from_text(&visitor_lines.join("\n"));
    }
    if phone.is_empty() {
        phone = normalize_phone_value(existing.get("phone"));
    }
    let mut wechat = clean_wechat(form.get("wechat"), &phone, &combined_text);
    if wechat.is_empty() {
        wechat = clean_wechat(existing.get("wechat"), &phone, &combined_text);
    }
    let email_raw = match form.get("email") {
        Some(v) if py_truthy(Some(v)) => Some(v),
        _ => existing.get("email"),
    };
    let email = extract_email(email_raw, &combined_text);
    let name_raw = match form.get("name") {
        Some(v) if py_truthy(Some(v)) => Some(v),
        _ => existing.get("name"),
    };
    let name = extract_name(name_raw, &combined_text);
    let company_raw = match form.get("company") {
        Some(v) if py_truthy(Some(v)) => Some(v),
        _ => existing.get("company"),
    };
    let company = extract_company(company_raw, &combined_text);
    let city_raw = match form.get("city") {
        Some(v) if py_truthy(Some(v)) => Some(v),
        _ => existing.get("city"),
    };
    let city = extract_city(city_raw, &combined_text);
    let budget_raw = match form.get("budget") {
        Some(v) if py_truthy(Some(v)) => Some(v),
        _ => existing.get("budget"),
    };
    let budget = extract_budget(budget_raw, &combined_text);

    let mut custom_fields: Map<String, Value> = Map::new();
    for (k, v) in &existing_custom {
        if not_none_or_empty(v) {
            custom_fields.insert(k.clone(), json!(py_str(v).trim()));
        }
    }
    for (k, v) in &form_custom {
        if not_none_or_empty(v) {
            custom_fields.insert(k.clone(), json!(py_str(v).trim()));
        }
    }
    for fdef in &req.custom_field_defs {
        if custom_fields
            .get(&fdef.key)
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false)
        {
            continue;
        }
        // key in form and form[key] not in (None, "")
        if let Some(fv) = form.get(&fdef.key) {
            if not_none_or_empty(fv) {
                custom_fields.insert(fdef.key.clone(), json!(py_str(fv).trim()));
                continue;
            }
        }
        if let Some(fv) = form.get(&fdef.label) {
            if not_none_or_empty(fv) {
                custom_fields.insert(fdef.key.clone(), json!(py_str(fv).trim()));
                continue;
            }
        }
        for opt in &fdef.options {
            if !opt.is_empty() && combined_text.contains(opt.as_str()) {
                custom_fields.insert(fdef.key.clone(), json!(opt));
                break;
            }
        }
    }

    let mut tags: Vec<&str> = Vec::new();
    if ["私有化", "离线", "本地部署"].iter().any(|k| combined_text.contains(k)) {
        tags.push("私有化部署");
    }
    if ["报价", "价格", "多少钱", "收费", "预算"].iter().any(|k| combined_text.contains(k)) {
        tags.push("询价意向");
    }
    if ["演示", "试用", "评估", "诊断"].iter().any(|k| combined_text.contains(k)) {
        tags.push("预约演示/诊断");
    }
    if ["律师", "离婚", "劳动", "合同", "赔偿", "纠纷"].iter().any(|k| combined_text.contains(k)) {
        tags.push("法律咨询");
    }
    if ["课程", "升学", "提分", "试听", "报名"].iter().any(|k| combined_text.contains(k)) {
        tags.push("教育培训");
    }
    if ["紧急", "尽快", "今天", "马上", "这周"].iter().any(|k| combined_text.contains(k)) {
        tags.push("急需跟进");
    }
    if !company.is_empty() {
        tags.push("企业客户");
    }
    if tags.is_empty() {
        tags.push("潜在线索");
    }
    let tags: Vec<String> = tags.iter().take(5).map(|s| s.to_string()).collect();

    let intent_hits = HIGH_INTENT_WORDS
        .iter()
        .filter(|w| combined_text.contains(**w))
        .count() as i64;
    let mut score: i64 = 50;
    if !phone.is_empty() {
        score += 18;
    }
    if !wechat.is_empty() {
        score += 6;
    }
    if !name.is_empty() {
        score += 5;
    }
    if !company.is_empty() {
        score += 8;
    }
    if !budget.is_empty() {
        score += 8;
    }
    score += std::cmp::min(15, intent_hits * 5);
    score = std::cmp::max(10, std::cmp::min(98, score));

    let spam = is_suspected_spam(&phone, &wechat, &combined_text);
    let (intent_level, clean_status): (&str, &str) = if spam {
        score = std::cmp::min(score, 20);
        ("C", "invalid")
    } else {
        let lvl = if score >= 78 {
            "A"
        } else if score >= 55 {
            "B"
        } else {
            "C"
        };
        let st = if !phone.is_empty() || !wechat.is_empty() {
            "cleaned"
        } else {
            "needs_review"
        };
        (lvl, st)
    };

    let raw_intent = py_str_or_empty(form.get("intentSummary")).trim().to_string();
    let intent_summary: String = if !raw_intent.is_empty() && !raw_intent.starts_with("通过") {
        let cleaned = strip_contact_noise(&raw_intent);
        let sliced = first_chars(&cleaned, 120);
        if sliced.is_empty() {
            first_chars(&raw_intent, 120)
        } else {
            sliced
        }
    } else if !visitor_lines.is_empty() {
        let clean_lines: Vec<String> = visitor_lines
            .iter()
            .map(|ln| strip_contact_noise(ln))
            .collect();
        let meaningful: Vec<&String> = clean_lines
            .iter()
            .filter(|ln| ln.chars().count() >= 4)
            .collect();
        let joined_q = meaningful
            .iter()
            .take(3)
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("；");
        if !joined_q.is_empty() {
            format!("咨询需求：{}", first_chars(&joined_q, 100))
        } else {
            format!("在「{}」主动提交联系方式等待顾问回访", req.site_name)
        }
    } else if !req.raw_text.trim().is_empty() {
        let clean_raw = strip_contact_noise(&req.raw_text);
        let sliced = first_chars(&clean_raw, 110);
        if sliced.is_empty() {
            format!("通过文本解析录入「{}」线索", req.site_name)
        } else {
            sliced
        }
    } else {
        let existing_summary = py_str_or_empty(existing.get("intentSummary"));
        let base = if existing_summary.is_empty() {
            format!("在「{}」留资等待跟进", req.site_name)
        } else {
            existing_summary
        };
        first_chars(&base, 120)
    };

    let mut notes_parts: Vec<String> = Vec::new();
    if !phone.is_empty() {
        notes_parts.push("手机号已规范为 11 位标准格式".to_string());
    }
    if !wechat.is_empty() && !phone.is_empty() && wechat == phone && mentions_same_wechat(&combined_text)
    {
        notes_parts.push("识别「微信同号」并自动回填微信号".to_string());
    } else if !wechat.is_empty() {
        notes_parts.push("已提取规范微信号".to_string());
    }
    if !company.is_empty() || !city.is_empty() || !budget.is_empty() {
        let mut found_meta: Vec<&str> = Vec::new();
        if !company.is_empty() {
            found_meta.push("公司");
        }
        if !city.is_empty() {
            found_meta.push("城市");
        }
        if !budget.is_empty() {
            found_meta.push("预算");
        }
        notes_parts.push(format!("自动补全{}字段", found_meta.join("/")));
    }
    if !custom_fields.is_empty() {
        notes_parts.push(format!("映射 {} 项站点自定义字段", custom_fields.len()));
    }
    if spam {
        notes_parts.push("检测到疑似测试/无效联系方式，建议人工复核".to_string());
    }
    let clean_notes = if notes_parts.is_empty() {
        "规则引擎基础清洗完成".to_string()
    } else {
        notes_parts.join("；")
    };

    json!({
        "phone": phone,
        "wechat": wechat,
        "name": name,
        "company": company,
        "email": email,
        "city": city,
        "budget": budget,
        "intentSummary": intent_summary,
        "intentLevel": intent_level,
        "leadScore": score,
        "tags": tags,
        "customFields": Value::Object(custom_fields),
        "cleanStatus": clean_status,
        "confidence": if spam { 0.45 } else { 0.76 },
        "cleanNotes": clean_notes,
        "cleanMode": "deterministic-rules",
    })
}

fn extract_json_obj(text: &str) -> Option<Value> {
    let cleaned = text.trim();
    static FENCE_RE: OnceLock<Regex> = OnceLock::new();
    let fence_re = FENCE_RE
        .get_or_init(|| Regex::new(r"```(?:json)?\s*([\s\S]*?)```").expect("regex"));
    let cleaned = match fence_re.captures(cleaned) {
        Ok(Some(cap)) => cap
            .get(1)
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_else(|| cleaned.to_string()),
        _ => cleaned.to_string(),
    };
    if let Ok(parsed) = serde_json::from_str::<Value>(&cleaned) {
        return if parsed.is_object() { Some(parsed) } else { None };
    }
    static BRACE_RE: OnceLock<Regex> = OnceLock::new();
    let brace_re = BRACE_RE.get_or_init(|| Regex::new(r"(\{[\s\S]*\})").expect("regex"));
    if let Ok(Some(cap)) = brace_re.captures(&cleaned) {
        if let Some(m) = cap.get(1) {
            if let Ok(parsed) = serde_json::from_str::<Value>(m.as_str()) {
                return if parsed.is_object() { Some(parsed) } else { None };
            }
        }
    }
    None
}

pub async fn clean_lead_structured(
    req: &LeadCleanRequest,
    gateway: &ProviderGateway,
) -> Value {
    let baseline = deterministic_clean(req);
    let base_phone = baseline.get("phone").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_wechat = baseline.get("wechat").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_name = baseline.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_company = baseline.get("company").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_email = baseline.get("email").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_city = baseline.get("city").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_budget = baseline.get("budget").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let base_intent = baseline
        .get("intentSummary")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let base_level = baseline
        .get("intentLevel")
        .and_then(|v| v.as_str())
        .unwrap_or("C")
        .to_string();
    let base_score = baseline.get("leadScore").and_then(|v| v.as_i64()).unwrap_or(50);
    let base_tags = baseline.get("tags").cloned().unwrap_or_else(|| json!([]));
    let base_custom = baseline
        .get("customFields")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let base_status = baseline
        .get("cleanStatus")
        .and_then(|v| v.as_str())
        .unwrap_or("needs_review")
        .to_string();
    let base_notes = baseline
        .get("cleanNotes")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let mut transcript_lines: Vec<String> = Vec::new();
    let start = req.messages.len().saturating_sub(24);
    for m in &req.messages[start..] {
        let Some(mo) = m.as_object() else { continue };
        if py_truthy(mo.get("internalNote")) {
            continue;
        }
        let role_val = mo
            .get("senderType")
            .filter(|v| py_truthy(Some(v)))
            .or_else(|| mo.get("sender").filter(|v| py_truthy(Some(v))));
        let role = match role_val {
            Some(v) => py_str(v),
            None => "unknown".to_string(),
        };
        let content = py_str_or_empty(mo.get("content")).trim().to_string();
        if !content.is_empty() {
            transcript_lines.push(format!("[{role}] {content}"));
        }
    }

    let mut custom_schema_lines: Vec<String> = Vec::new();
    for fdef in &req.custom_field_defs {
        let opt_part = if !fdef.options.is_empty() {
            format!("（可选值：{}）", fdef.options.join(", "))
        } else {
            String::new()
        };
        let hint_part = match &fdef.extraction_hint {
            Some(h) if !h.is_empty() => format!("｜提取提示：{h}"),
            _ => String::new(),
        };
        custom_schema_lines.push(format!(
            "- {}（{}，类型 {}）{opt_part}{hint_part}",
            fdef.key, fdef.label, fdef.type_
        ));
    }
    let schema_block = if !custom_schema_lines.is_empty() {
        format!(
            "\n站点自定义业务字段（需尽量从表单和对话中提取并填入 customFields）：\n{}",
            custom_schema_lines.join("\n")
        )
    } else {
        "\n站点自定义业务字段：无（如有明确额外业务键值可适度补充，否则返回 {}）".to_string()
    };

    let system_prompt = concat!(
        "你是企业级 CRM 线索数据治理与结构化清洗专家。\n",
        "请综合分析【客户原始表单】、【自由文本】、【多轮客服对话记录】与【已有线索字段】，",
        "输出严格、干净、可直接入库的标准 JSON 对象（不要输出任何额外解释）：\n",
        "{\n",
        "  \"phone\": \"清洗后的 11 位中国大陆手机号（去除+86/空格/横杠，将中文数字转为阿拉伯数字；无则空字符串）\",\n",
        "  \"wechat\": \"规范后的微信号（若客户明确说微信同号/同微/手机就是微信，直接填入标准化手机号；无则空字符串）\",\n",
        "  \"name\": \"干净的客户称呼或姓名（如 张先生 / 沈清岚；无则空字符串）\",\n",
        "  \"company\": \"公司/企业/机构名称（无则空字符串）\",\n",
        "  \"email\": \"标准小写邮箱（无则空字符串）\",\n",
        "  \"city\": \"所在城市或地区（如 深圳 / 北京；无则空字符串）\",\n",
        "  \"budget\": \"预算或规模表述（如 5-10万 / 50人团队；无则空字符串）\",\n",
        "  \"intentSummary\": \"不超过80字的结构化需求摘要：概括客户核心诉求、业务场景和期望下一步（不要原样粘贴手机号或闲聊）\",\n",
        "  \"intentLevel\": \"A 或 B 或 C（A=高意向/明确询价/紧急需求，B=中意向/正常咨询，C=低意向/仅试探或无效）\",\n",
        "  \"leadScore\": 0到100之间的整数评分,\n",
        "  \"tags\": [\"2到4个精炼业务标签\"],\n",
        "  \"customFields\": {\"自定义字段key\": \"清洗后的值\"},\n",
        "  \"cleanStatus\": \"cleaned 或 needs_review 或 invalid（明显乱填/全同数字测试号/纯测试无需求标为 invalid；联系方式缺失或有歧义标为 needs_review；其余标 cleaned）\",\n",
        "  \"confidence\": 0.0到1.0之间的清洗置信度,\n",
        "  \"cleanNotes\": \"不超过60字的中文清洗说明，写清本次AI标准化或补全了哪些关键信息\"\n",
        "}\n",
        "严格要求：\n",
        "1. 绝不编造不存在的手机号、微信号、公司或预算；\n",
        "2. 保留已有线索中有效且不冲突的字段，新信息更完整时进行升级融合；\n",
        "3. customFields 中仅填写有明确依据的字段。"
    );

    let raw_form_dump = if py_truthy(Some(&req.raw_form)) {
        py_json_dumps(&req.raw_form)
    } else {
        "{}".to_string()
    };
    let existing_dump = if py_truthy(Some(&req.existing_lead)) {
        py_json_dumps(&req.existing_lead)
    } else {
        "{}".to_string()
    };
    let raw_text_part = if req.raw_text.trim().is_empty() {
        "（无）".to_string()
    } else {
        req.raw_text.trim().to_string()
    };
    let transcript_part = if transcript_lines.is_empty() {
        "（无关联对话）".to_string()
    } else {
        transcript_lines.join("\n")
    };
    let user_content = format!(
        "所属站点：{}\n{}\n\n【原始表单 JSON】：\n{}\n\n【原始补充文本】：\n{}\n\n【已有线索档案】：\n{}\n\n【关联对话记录】：\n{}",
        req.site_name, schema_block, raw_form_dump, raw_text_part, existing_dump, transcript_part
    );

    let messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_content}),
    ];
    let mut llm_res: Option<Value> = None;
    for scene_name in ["lead_extraction", "auto_analysis", "chat_reply"] {
        llm_res = gateway
            .chat_completion(
                &req.tenant_id,
                scene_name,
                &messages,
                req.site_id.as_deref(),
                true,
                None,
                None,
            )
            .await;
        if llm_res
            .as_ref()
            .and_then(|r| r.get("text"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .is_some()
        {
            break;
        }
    }
    let llm_text = match llm_res
        .as_ref()
        .and_then(|r| r.get("text"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        Some(t) => t.to_string(),
        None => return baseline,
    };
    let model = llm_res
        .as_ref()
        .and_then(|r| r.get("model"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let parsed = match extract_json_obj(&llm_text) {
        Some(p) => p,
        None => return baseline,
    };
    let pobj = parsed.as_object().cloned().unwrap_or_default();

    let phone = {
        let p = normalize_phone_value(pobj.get("phone"));
        if !p.is_empty() { p } else { base_phone.clone() }
    };
    let raw_llm_wx = py_str_or_empty(pobj.get("wechat")).trim().to_string();
    static WX_RE: OnceLock<Regex> = OnceLock::new();
    let wx_re = WX_RE.get_or_init(|| Regex::new(r"^[a-zA-Z0-9_\-]{5,32}$").expect("regex"));
    let mut wechat = if wx_re.is_match(&raw_llm_wx).unwrap_or(false) {
        raw_llm_wx
    } else {
        base_wechat.clone()
    };
    if wechat.is_empty()
        && !phone.is_empty()
        && mentions_same_wechat(&user_content)
    {
        wechat = phone.clone();
    }
    let name = {
        let s = first_chars(py_str_or_empty(pobj.get("name")).trim(), 60);
        if !s.is_empty() { s } else { base_name.clone() }
    };
    let company = {
        let s = first_chars(py_str_or_empty(pobj.get("company")).trim(), 100);
        if !s.is_empty() { s } else { base_company.clone() }
    };
    let email_raw = py_str_or_empty(pobj.get("email")).trim().to_lowercase();
    static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
    let email_re = EMAIL_RE.get_or_init(|| {
        Regex::new(r"^[a-zA-Z0-9._%+\-]+@[a-zA-Z0-9.\-]+\.[a-zA-Z]{2,}$").expect("regex")
    });
    let email = if email_re.is_match(&email_raw).unwrap_or(false) {
        email_raw
    } else {
        base_email.clone()
    };
    let city = {
        let s = first_chars(py_str_or_empty(pobj.get("city")).trim(), 40);
        if !s.is_empty() { s } else { base_city.clone() }
    };
    let budget = {
        let s = first_chars(py_str_or_empty(pobj.get("budget")).trim(), 60);
        if !s.is_empty() { s } else { base_budget.clone() }
    };
    let intent_summary = {
        let s = first_chars(py_str_or_empty(pobj.get("intentSummary")).trim(), 240);
        if !s.is_empty() { s } else { base_intent.clone() }
    };
    let raw_level = py_str_or_empty(pobj.get("intentLevel")).trim().to_uppercase();
    let intent_level = if matches!(raw_level.as_str(), "A" | "B" | "C") {
        raw_level
    } else {
        base_level.clone()
    };
    let lead_score = match pobj.get("leadScore") {
        None => base_score,
        Some(v) => {
            let f = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            };
            match f {
                Some(x) => {
                    let rounded = format!("{:.0}", x).parse::<i64>().unwrap_or(base_score);
                    rounded.clamp(0, 100)
                }
                None => base_score,
            }
        }
    };
    let tags: Vec<String> = match pobj.get("tags") {
        Some(Value::Array(arr)) => {
            let v: Vec<String> = arr
                .iter()
                .map(|t| first_chars(py_str(t).trim(), 20))
                .filter(|s| !s.is_empty())
                .take(5)
                .collect();
            if v.is_empty() {
                base_tags
                    .as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default()
            } else {
                v
            }
        }
        _ => base_tags
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default(),
    };
    let mut merged_custom = base_custom;
    if let Some(Value::Object(custom)) = pobj.get("customFields") {
        for (k, v) in custom {
            let key_s = first_chars(k.trim(), 40);
            let val_s = if v.is_null() {
                String::new()
            } else {
                first_chars(py_str(v).trim(), 160)
            };
            if !key_s.is_empty() && !val_s.is_empty() {
                merged_custom.insert(key_s, json!(val_s));
            }
        }
    }
    let raw_status = py_str_or_empty(pobj.get("cleanStatus")).trim().to_string();
    let mut clean_status = if matches!(raw_status.as_str(), "cleaned" | "needs_review" | "invalid") {
        raw_status
    } else {
        base_status
    };
    if phone.is_empty() && wechat.is_empty() && clean_status == "cleaned" {
        clean_status = "needs_review".to_string();
    }
    let confidence = match pobj.get("confidence") {
        None => py_round_ndigits(0.9_f64.max(0.0).min(1.0), 3),
        Some(v) => {
            let f = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                _ => None,
            };
            match f {
                Some(x) => py_round_ndigits(x.max(0.0).min(1.0), 3),
                None => 0.88,
            }
        }
    };
    let clean_notes = {
        let s = first_chars(py_str_or_empty(pobj.get("cleanNotes")).trim(), 200);
        if !s.is_empty() { s } else { base_notes }
    };
    json!({
        "phone": phone,
        "wechat": wechat,
        "name": name,
        "company": company,
        "email": email,
        "city": city,
        "budget": budget,
        "intentSummary": intent_summary,
        "intentLevel": intent_level,
        "leadScore": lead_score,
        "tags": tags,
        "customFields": Value::Object(merged_custom),
        "cleanStatus": clean_status,
        "confidence": confidence,
        "cleanNotes": clean_notes,
        "cleanMode": format!("ai:{model}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_req() -> LeadCleanRequest {
        LeadCleanRequest {
            tenant_id: "t".into(),
            site_id: None,
            site_name: "测试站点".into(),
            raw_text: "".into(),
            raw_form: json!({}),
            messages: vec![],
            existing_lead: json!({}),
            custom_field_defs: vec![],
        }
    }

    #[test]
    fn deterministic_clean_form_text() {
        let req = LeadCleanRequest {
            raw_text: "预算 5-10万，联系人张三先生 电话 幺三八幺二三四五六七八，微信同号，上海某某科技有限公司，邮箱 A@B.COM".into(),
            raw_form: json!({"city": "  深圳 "}),
            ..base_req()
        };
        let out = deterministic_clean(&req);
        assert_eq!(out["phone"], "13812345678");
        assert_eq!(out["wechat"], "13812345678");
        assert_eq!(out["city"], "深圳");
        assert_eq!(out["email"], "a@b.com");
        assert_eq!(out["name"], "张三先生");
        assert_eq!(out["company"], "上海某某科技有限公司");
        assert_eq!(out["budget"], "5-10万");
        assert_eq!(out["cleanStatus"], "cleaned");
        assert!(out["intentLevel"] == "A" || out["intentLevel"] == "B");
        assert_eq!(out["cleanMode"], "deterministic-rules");
    }

    #[test]
    fn deterministic_clean_spam_and_custom_fields() {
        let req = LeadCleanRequest {
            raw_text: "手机号 13800000000 随便测试".into(),
            raw_form: json!({"phone": "13800000000", "customFields": {"existing": "x"}, "套餐": "企业版"}),
            existing_lead: json!({"customFields": {"old": "keep", "empty": ""}}),
            custom_field_defs: vec![
                LeadFieldDef {
                    key: "plan".into(),
                    label: "套餐".into(),
                    type_: "text".into(),
                    options: vec![],
                    required: false,
                    extraction_hint: None,
                },
                LeadFieldDef {
                    key: "city_opt".into(),
                    label: "城市选项".into(),
                    type_: "select".into(),
                    options: vec!["北京".into(), "上海".into()],
                    required: false,
                    extraction_hint: None,
                },
            ],
            ..base_req()
        };
        let out = deterministic_clean(&req);
        assert_eq!(out["cleanStatus"], "invalid");
        assert_eq!(out["intentLevel"], "C");
        assert!(out["leadScore"].as_i64().unwrap() <= 20);
        assert_eq!(out["customFields"]["old"], "keep");
        assert_eq!(out["customFields"]["empty"], Value::Null);
        assert_eq!(out["customFields"]["plan"], "企业版");
        assert_command_absent(&out["customFields"], "city_opt");
    }

    fn assert_command_absent(obj: &Value, key: &str) {
        assert!(obj.get(key).is_none(), "unexpected key {key} in {obj}");
    }

    #[test]
    fn extract_json_fence_and_loose() {
        let v = extract_json_obj("```json\n{\"phone\":\"13812345678\"}\n```").unwrap();
        assert_eq!(v["phone"], "13812345678");
        let v2 = extract_json_obj("prefix {\"a\": 1} suffix").unwrap();
        assert_eq!(v2["a"], 1);
        assert!(extract_json_obj("```json\n[1,2]\n```").is_none());
    }
}

use crate::ai_runtime::verify_internal_token;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use std::sync::Arc;

pub async fn clean_lead_handler(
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
    let req = match LeadCleanRequest::from_value(&v) {
        Ok(r) => r,
        Err(msg) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": msg})),
            )
                .into_response()
        }
    };
    let res = clean_lead_structured(&req, &state.ai).await;
    Json(res).into_response()
}
