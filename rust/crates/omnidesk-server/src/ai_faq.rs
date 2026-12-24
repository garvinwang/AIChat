//! Ports of apps/ai-engine/app/faq_pipeline.py + FAQ generation/mining endpoints in
//! apps/ai-engine/app/main.py (task 3.4).

use crate::ai_gateway::ProviderGateway;
use crate::ai_rag::find_duplicate_chunk;
use crate::util::{py_json_dumps, py_round_ndigits};
use fancy_regex::{Captures, Regex};
use serde_json::{json, Map, Value};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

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
        Value::Array(_) => "[...]".to_string(),
        Value::Object(_) => "{...}".to_string(),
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

fn char_len(s: &str) -> usize {
    s.chars().count()
}

// ---------------- PII sanitize / tokenize / small talk ----------------

pub fn sanitize_pii(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    static RES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let res = RES.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?<!\d)1[3-9]\d[\-\s]?\d{4}[\-\s]?\d{4}(?!\d)").expect("regex"),
                "<联系电话>",
            ),
            (
                Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").expect("regex"),
                "<联系邮箱>",
            ),
            (
                Regex::new(r"(?i)\bORD-[A-Za-z0-9\-]+\b").expect("regex"),
                "ORD-YYYYMMDD（订单编号示例）",
            ),
            (
                Regex::new(r"(?i)\bSF\d{8,14}\b").expect("regex"),
                "SF**********（运单号示例）",
            ),
            (
                Regex::new(r"\b(?:sk|whsec|pk)_[A-Za-z0-9_\-]{4,}\b").expect("regex"),
                "<API_KEY>",
            ),
            (
                Regex::new(r"我姓[\x{4e00}-\x{9fff}]{1,2}[，,、\s]*").expect("regex"),
                "",
            ),
            (
                Regex::new(r"[\x{4e00}-\x{9fff}]{1,2}(?:老师|先生|女士)您好[，,！!]*")
                    .expect("regex"),
                "您好，",
            ),
        ]
    });
    let mut cleaned = text.to_string();
    for (re, repl) in res {
        cleaned = replace_all(&cleaned, re, |_| (*repl).to_string());
    }
    cleaned.trim().to_string()
}

const STOP_TOKENS: &[&str] = &[
    "我们", "你们", "请问", "一下", "可以", "怎么", "如何", "什么", "为什么", "这个", "那个",
    "有没有", "是否", "帮我", "现在", "目前", "需要", "想要", "还是", "或者", "如果", "因为",
    "所以", "就是", "已经", "比较", "非常",
];

pub fn tokenize_zh_en(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut raw_tokens: Vec<String> = Vec::new();
    static EN_RE: OnceLock<Regex> = OnceLock::new();
    let en_re = EN_RE.get_or_init(|| Regex::new(r"[a-z0-9][a-z0-9_\-\.]{1,}").expect("regex"));
    for m in en_re.find_iter(&lower).flatten() {
        let w = m.as_str();
        if !STOP_TOKENS.contains(&w) {
            raw_tokens.push(w.to_string());
        }
    }
    static ZH_RE: OnceLock<Regex> = OnceLock::new();
    let zh_re = ZH_RE.get_or_init(|| Regex::new(r"[\x{4e00}-\x{9fff}]{2,}").expect("regex"));
    for m in zh_re.find_iter(&lower).flatten() {
        let seg = m.as_str();
        let chars: Vec<char> = seg.chars().collect();
        if chars.len() <= 4 {
            if !STOP_TOKENS.contains(&seg) {
                raw_tokens.push(seg.to_string());
            }
        } else {
            for i in 0..chars.len() - 1 {
                let gram: String = chars[i..i + 2].iter().collect();
                if !STOP_TOKENS.contains(&gram.as_str()) {
                    raw_tokens.push(gram);
                }
            }
        }
    }
    let mut dedup: Vec<String> = Vec::new();
    for t in raw_tokens {
        if !dedup.contains(&t) {
            dedup.push(t);
        }
    }
    dedup.truncate(80);
    dedup
}

fn is_small_talk(text: &str) -> bool {
    let t = text.trim();
    if char_len(t) < 4 {
        return true;
    }
    static PAT1: OnceLock<Regex> = OnceLock::new();
    static PAT2: OnceLock<Regex> = OnceLock::new();
    let p1 = PAT1.get_or_init(|| {
        Regex::new(r"(?i)^(你好|您好|在吗|有人吗|hi|hello|hey|谢谢|感谢|好的|收到|明白|ok|okay|拜拜|再见)[！!。.\s]*$")
            .expect("regex")
    });
    let p2 = PAT2.get_or_init(|| {
        Regex::new(r"(?i)^(转人工|人工客服|人工班主任|找人工|找主管)[！!。.\s]*$")
            .expect("regex")
    });
    if p1.is_match(t).unwrap_or(false) || p2.is_match(t).unwrap_or(false) {
        return true;
    }
    let sanitized = sanitize_pii(t);
    matches!(
        sanitized.as_str(),
        "<联系电话>" | "<联系邮箱>" | "手机号 <联系电话>" | "手机号 <联系电话>，今天上午方便电话。"
    )
}

fn token_overlap(a: &str, b: &str) -> f64 {
    let ta: HashSet<String> = tokenize_zh_en(a).into_iter().collect();
    let tb: HashSet<String> = tokenize_zh_en(b).into_iter().collect();
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let inter = ta.intersection(&tb).count();
    let denom = std::cmp::min(ta.len(), tb.len());
    inter as f64 / std::cmp::max(1, denom) as f64
}

// ---------------- Requests ----------------

#[derive(Clone, Debug)]
pub struct FaqPolicy {
    pub duplicate_similarity_threshold: f64,
    pub auto_publish_confidence: f64,
}

#[derive(Clone, Debug)]
pub struct FaqAnalyzeRequest {
    pub tenant_id: String,
    pub site_id: Option<String>,
    pub site_name: String,
    pub mode: String,
    pub conversation_id: Option<String>,
    pub messages: Vec<Value>,
    pub question_text: Option<String>,
    pub keyword_text: Option<String>,
    pub keyword_category: Option<String>,
    pub keyword_hint: Option<String>,
    pub policy: FaqPolicy,
}

impl FaqAnalyzeRequest {
    pub fn from_value(v: &Value) -> Result<Self, String> {
        let obj = v.as_object().ok_or_else(|| "Invalid request payload".to_string())?;
        let tenant_id = match obj.get("tenantId") {
            Some(Value::String(s)) => s.clone(),
            _ => return Err("Field required: tenantId".to_string()),
        };
        let opt_s = |k: &str| -> Option<String> {
            match obj.get(k) {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            }
        };
        let site_name = match obj.get("siteName") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => "全部站点".to_string(),
            _ => return Err("Invalid field: siteName".to_string()),
        };
        let mode = match obj.get("mode") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => "conversation".to_string(),
            _ => return Err("Invalid field: mode".to_string()),
        };
        let messages = match obj.get("messages") {
            Some(Value::Array(a)) => a.clone(),
            None | Some(Value::Null) => Vec::new(),
            _ => return Err("Invalid field: messages".to_string()),
        };
        let policy_obj = obj.get("policy").and_then(|v| v.as_object());
        let threshold = policy_obj
            .and_then(|p| p.get("duplicateSimilarityThreshold"))
            .and_then(|v| py_to_f64(Some(v)))
            .unwrap_or(0.56);
        let auto_pub = policy_obj
            .and_then(|p| p.get("autoPublishConfidence"))
            .and_then(|v| py_to_f64(Some(v)))
            .unwrap_or(0.85);
        Ok(FaqAnalyzeRequest {
            tenant_id,
            site_id: opt_s("siteId"),
            site_name,
            mode,
            conversation_id: opt_s("conversationId"),
            messages,
            question_text: opt_s("questionText"),
            keyword_text: opt_s("keywordText"),
            keyword_category: opt_s("keywordCategory"),
            keyword_hint: opt_s("keywordHint"),
            policy: FaqPolicy {
                duplicate_similarity_threshold: threshold,
                auto_publish_confidence: auto_pub,
            },
        })
    }
}

#[derive(Clone, Debug)]
struct Topic {
    raw_question: String,
    followups: Vec<String>,
    agent_replies: Vec<String>,
    ai_replies: Vec<String>,
    combined_text: String,
    is_small_talk: bool,
}

impl Topic {
    fn to_json(&self) -> Value {
        json!({
            "rawQuestion": self.raw_question,
            "followups": self.followups,
            "agentReplies": self.agent_replies,
            "aiReplies": self.ai_replies,
            "combinedText": self.combined_text,
            "isSmallTalk": self.is_small_talk,
        })
    }
}

#[derive(Clone, Debug)]
struct BusinessKeyword {
    id: String,
    site_id: Option<String>,
    keyword: String,
    category: String,
    synonyms: Vec<String>,
    priority: String,
    intent_hint: String,
}

impl BusinessKeyword {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "siteId": self.site_id,
            "keyword": self.keyword,
            "category": self.category,
            "synonyms": self.synonyms,
            "priority": self.priority,
            "intentHint": self.intent_hint,
        })
    }
}

#[derive(Clone, Debug)]
struct GroundChunk {
    chunk_id: String,
    source_id: String,
    source_title: String,
    audience: String,
    content: String,
    score: f64,
}

impl GroundChunk {
    fn to_json(&self) -> Value {
        json!({
            "chunkId": self.chunk_id,
            "sourceId": self.source_id,
            "sourceTitle": self.source_title,
            "audience": self.audience,
            "content": self.content,
            "score": self.score,
        })
    }
}

#[derive(Clone, Debug)]
struct FaqCandidate {
    id: String,
    slug: String,
    question: String,
    summary: String,
    answer_md: String,
    category: String,
    keywords: Vec<String>,
    keyword_ids: Vec<String>,
    audience: String,
    status: String,
    version: i64,
    knowledge_source_id: Option<String>,
    similarity: f64,
}

impl FaqCandidate {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "slug": self.slug,
            "question": self.question,
            "summary": self.summary,
            "answerMd": self.answer_md,
            "category": self.category,
            "keywords": self.keywords,
            "keywordIds": self.keyword_ids,
            "audience": self.audience,
            "status": self.status,
            "version": self.version,
            "knowledgeSourceId": self.knowledge_source_id,
            "similarity": self.similarity,
        })
    }

    fn summary_json(&self) -> Value {
        json!({
            "id": self.id,
            "slug": self.slug,
            "question": self.question,
            "similarity": self.similarity,
            "version": self.version,
            "status": self.status,
        })
    }
}

// ---------------- Topic extraction ----------------

fn extract_topics(req: &FaqAnalyzeRequest) -> Vec<Topic> {
    let keyword_text = req.keyword_text.as_deref().filter(|s| !s.is_empty());
    if req.mode == "keyword_gap" && keyword_text.is_some() {
        let kw = keyword_text.unwrap().trim().to_string();
        let q = if kw.ends_with('？') || kw.ends_with('?') {
            kw.clone()
        } else {
            format!("关于「{kw}」的常见问题与配置/使用说明")
        };
        let hint_opt = req.keyword_hint.as_deref().filter(|s| !s.is_empty());
        let followups = hint_opt.map(|h| vec![h.trim().to_string()]).unwrap_or_default();
        let combined = format!("{kw} {}", req.keyword_hint.as_deref().unwrap_or(""))
            .trim()
            .to_string();
        return vec![Topic {
            raw_question: q,
            followups,
            agent_replies: vec![],
            ai_replies: vec![],
            combined_text: combined,
            is_small_talk: false,
        }];
    }
    let question_text = req.question_text.as_deref().filter(|s| !s.is_empty());
    if req.mode == "question" && question_text.is_some() {
        let sanitized = sanitize_pii(question_text.unwrap());
        return vec![Topic {
            raw_question: sanitized.clone(),
            followups: vec![],
            agent_replies: vec![],
            ai_replies: vec![],
            combined_text: sanitized.clone(),
            is_small_talk: is_small_talk(&sanitized),
        }];
    }

    let mut visitor_msgs: Vec<(usize, String)> = Vec::new();
    let mut agent_replies: Vec<(usize, String)> = Vec::new();
    let mut ai_replies: Vec<(usize, String)> = Vec::new();
    for (idx, m) in req.messages.iter().enumerate() {
        let Some(mo) = m.as_object() else { continue };
        let sender_val = match mo.get("sender") {
            Some(v) if py_truthy(Some(v)) => Some(v.clone()),
            _ => mo.get("senderType").cloned(),
        };
        let sender = py_str_or_empty(sender_val.as_ref()).to_lowercase();
        let content = sanitize_pii(&py_str_or_empty(mo.get("content")));
        if content.is_empty() {
            continue;
        }
        if sender == "visitor" {
            visitor_msgs.push((idx, content));
        } else if sender == "agent" {
            agent_replies.push((idx, content));
        } else if sender == "ai" {
            ai_replies.push((idx, content));
        }
    }
    let substantive_visitors: Vec<(usize, String)> = visitor_msgs
        .iter()
        .filter(|(_, txt)| !is_small_talk(txt))
        .cloned()
        .collect();
    if substantive_visitors.is_empty() {
        let sample = visitor_msgs.first().map(|(_, t)| t.clone()).unwrap_or_default();
        return vec![Topic {
            raw_question: if sample.is_empty() {
                "未检测到有效业务提问".to_string()
            } else {
                sample.clone()
            },
            followups: vec![],
            agent_replies: vec![],
            ai_replies: vec![],
            combined_text: sample,
            is_small_talk: true,
        }];
    }

    struct Group {
        start_idx: usize,
        end_idx: usize,
        primary: String,
        followups: Vec<String>,
    }
    let mut groups: Vec<Group> = Vec::new();
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let prefix_re = PREFIX_RE.get_or_init(|| {
        Regex::new(r"^(?:那|这笔|这个|它|如果那样|那能)").expect("regex")
    });
    for (idx, txt) in &substantive_visitors {
        let explicit_new_topic = ["另外", "顺便问", "还有个问题", "第二个问题", "再问一下"]
            .iter()
            .any(|m| txt.contains(m));
        if groups.is_empty() {
            groups.push(Group {
                start_idx: *idx,
                end_idx: *idx,
                primary: txt.clone(),
                followups: vec![],
            });
            continue;
        }
        let can_new = groups.len() < 3;
        let overlap = token_overlap(&groups.last().unwrap().primary, txt);
        let is_new = (explicit_new_topic
            || (overlap < 0.12
                && char_len(txt) >= 14
                && (txt.contains('？')
                    || txt.contains('?')
                    || txt.contains("怎么")
                    || txt.contains("如何"))))
            && can_new;
        if is_new && !prefix_re.is_match(txt).unwrap_or(false) {
            groups.push(Group {
                start_idx: *idx,
                end_idx: *idx,
                primary: txt.clone(),
                followups: vec![],
            });
            continue;
        }
        let prev = groups.last_mut().unwrap();
        prev.followups.push(txt.clone());
        prev.end_idx = *idx;
    }

    let mut topics: Vec<Topic> = Vec::new();
    for (g_idx, g) in groups.iter().enumerate() {
        let next_start = groups
            .get(g_idx + 1)
            .map(|ng| ng.start_idx)
            .unwrap_or(1_000_000_000);
        let g_agent: Vec<String> = agent_replies
            .iter()
            .filter(|(idx, _)| *idx >= g.start_idx && *idx < next_start)
            .map(|(_, t)| t.clone())
            .collect();
        let g_ai: Vec<String> = ai_replies
            .iter()
            .filter(|(idx, _)| *idx >= g.start_idx && *idx < next_start)
            .map(|(_, t)| t.clone())
            .collect();
        let mut parts: Vec<String> = vec![g.primary.clone()];
        parts.extend(g.followups.clone());
        parts.extend(g_agent.clone());
        parts.extend(g_ai.clone());
        let combined = parts.join(" ").trim().to_string();
        topics.push(Topic {
            raw_question: g.primary.clone(),
            followups: g.followups.clone(),
            agent_replies: g_agent,
            ai_replies: g_ai,
            combined_text: combined,
            is_small_talk: false,
        });
    }
    topics
}

// ---------------- DB helpers ----------------

async fn fetch_business_keywords(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Option<&str>,
) -> Vec<BusinessKeyword> {
    let site_filter = site_id.filter(|s| !s.is_empty());
    let rows = if let Some(sid) = site_filter {
        sqlx::query(
            "SELECT id::text AS id, site_id::text AS site_id, keyword, category, synonyms, priority, intent_hint
             FROM business_keywords
             WHERE tenant_id = $1::uuid AND enabled = TRUE AND (site_id = $2::uuid OR site_id IS NULL)
             ORDER BY CASE priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END, hit_count DESC",
        )
        .bind(tenant_id)
        .bind(sid)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    } else {
        sqlx::query(
            "SELECT id::text AS id, site_id::text AS site_id, keyword, category, synonyms, priority, intent_hint
             FROM business_keywords
             WHERE tenant_id = $1::uuid AND enabled = TRUE
             ORDER BY CASE priority WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END, hit_count DESC",
        )
        .bind(tenant_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default()
    };
    rows.iter()
        .map(|r| BusinessKeyword {
            id: r.try_get::<String, _>("id").unwrap_or_default(),
            site_id: r.try_get::<Option<String>, _>("site_id").ok().flatten(),
            keyword: r.try_get::<String, _>("keyword").unwrap_or_default(),
            category: r.try_get::<String, _>("category").unwrap_or_default(),
            synonyms: r
                .try_get::<Option<Vec<String>>, _>("synonyms")
                .ok()
                .flatten()
                .unwrap_or_default(),
            priority: r.try_get::<String, _>("priority").unwrap_or_default(),
            intent_hint: r
                .try_get::<Option<String>, _>("intent_hint")
                .ok()
                .flatten()
                .unwrap_or_default(),
        })
        .collect()
}

fn match_business_keywords(text: &str, all_keywords: &[BusinessKeyword]) -> Vec<BusinessKeyword> {
    let lower = text.to_lowercase();
    let text_tokens: HashSet<String> = tokenize_zh_en(text).into_iter().collect();
    let mut matched: Vec<(f64, BusinessKeyword)> = Vec::new();
    for kw in all_keywords {
        let mut score = 0.0_f64;
        let main_kw = kw.keyword.to_lowercase();
        if lower.contains(&main_kw) {
            score += 1.0;
        } else {
            let kw_tokens: HashSet<String> = tokenize_zh_en(&main_kw).into_iter().collect();
            if !kw_tokens.is_empty() {
                let inter = kw_tokens.intersection(&text_tokens).count();
                if inter as f64 / kw_tokens.len() as f64 >= 0.55 {
                    score += 0.72;
                }
            }
        }
        for syn in &kw.synonyms {
            let s_low = syn.to_lowercase();
            if lower.contains(&s_low) {
                score += 0.85;
                break;
            }
            let syn_tokens: HashSet<String> = tokenize_zh_en(&s_low).into_iter().collect();
            if !syn_tokens.is_empty() {
                let inter = syn_tokens.intersection(&text_tokens).count();
                if inter as f64 / syn_tokens.len() as f64 >= 0.65 {
                    score += 0.6;
                    break;
                }
            }
        }
        if score > 0.0 {
            let priority_bonus = if kw.priority == "high" {
                0.15
            } else if kw.priority == "medium" {
                0.05
            } else {
                0.0
            };
            matched.push((score + priority_bonus, kw.clone()));
        }
    }
    matched.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    matched.into_iter().take(5).map(|(_, k)| k).collect()
}

async fn find_similar_faqs(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Option<&str>,
    query_text: &str,
    matched_kw_ids: &[String],
    top_k: usize,
) -> Vec<FaqCandidate> {
    let q_tokens: HashSet<String> = tokenize_zh_en(query_text).into_iter().collect();
    let kw_id_set: HashSet<String> = matched_kw_ids.iter().cloned().collect();
    let site_filter = site_id.filter(|s| !s.is_empty());
    let mut where_parts = vec!["tenant_id = $2::uuid".to_string(), "status != 'archived'".to_string()];
    if site_filter.is_some() {
        where_parts.push("(site_id = $3::uuid OR site_id IS NULL)".to_string());
    }
    let sql = format!(
        "SELECT id::text AS id, slug, question, summary, answer_md, category, keywords,
                keyword_ids::text[] AS keyword_ids, audience, status, version,
                knowledge_source_id::text AS knowledge_source_id,
                COALESCE(ts_rank(tsv, plainto_tsquery('simple', $1)), 0)::float8 AS bm25,
                COALESCE(similarity(question, $1), 0)::float8 AS sim_q,
                COALESCE(similarity(answer_md, $1), 0)::float8 AS sim_a
         FROM faq_documents
         WHERE {}
         ORDER BY updated_at DESC
         LIMIT 80",
        where_parts.join(" AND ")
    );
    let mut q = sqlx::query(&sql).bind(query_text).bind(tenant_id);
    if let Some(sid) = site_filter {
        q = q.bind(sid);
    }
    let rows = q.fetch_all(pool).await.unwrap_or_default();
    let mut candidates: Vec<FaqCandidate> = Vec::new();
    for r in &rows {
        let faq_q: String = r
            .try_get::<Option<String>, _>("question")
            .ok()
            .flatten()
            .unwrap_or_default();
        let faq_a: String = r
            .try_get::<Option<String>, _>("answer_md")
            .ok()
            .flatten()
            .unwrap_or_default();
        let faq_kws: Vec<String> = r
            .try_get::<Option<Vec<String>>, _>("keywords")
            .ok()
            .flatten()
            .unwrap_or_default();
        let faq_kw_ids: Vec<String> = r
            .try_get::<Option<Vec<String>>, _>("keyword_ids")
            .ok()
            .flatten()
            .unwrap_or_default();
        let q_haystack = format!("{faq_q} {}", faq_kws.join(" "));
        let faq_tokens: HashSet<String> = tokenize_zh_en(&q_haystack).into_iter().collect();
        let overlap_q = if !q_tokens.is_empty() && !faq_tokens.is_empty() {
            let inter = q_tokens.intersection(&faq_tokens).count();
            inter as f64
                / std::cmp::max(1, std::cmp::min(q_tokens.len(), faq_tokens.len())) as f64
        } else {
            0.0
        };
        let faq_kw_set: HashSet<String> = faq_kw_ids.iter().cloned().collect();
        let kw_id_overlap = if !kw_id_set.is_empty() && !faq_kw_set.is_empty() {
            let inter = kw_id_set.intersection(&faq_kw_set).count();
            inter as f64
                / std::cmp::max(1, std::cmp::min(kw_id_set.len(), faq_kw_set.len())) as f64
        } else {
            0.0
        };
        let bm25: f64 = r.try_get("bm25").unwrap_or(0.0);
        let sim_q: f64 = r.try_get("sim_q").unwrap_or(0.0);
        let sim_a: f64 = r.try_get("sim_a").unwrap_or(0.0);
        let bm25 = (bm25 * 3.5).min(1.0);
        let sim_q = (sim_q * 1.4).min(1.0);
        let sim_a = (sim_a * 1.3).min(1.0);
        let fused = py_round_ndigits(
            overlap_q * 0.44
                + sim_q * 0.24
                + kw_id_overlap * 0.22
                + bm25.max(sim_a) * 0.10,
            3,
        )
        .min(0.99);
        if fused >= 0.18 {
            let version_raw: Option<i32> = r.try_get("version").ok();
            let version = match version_raw {
                Some(v) if v != 0 => v as i64,
                _ => 1,
            };
            candidates.push(FaqCandidate {
                id: r.try_get::<String, _>("id").unwrap_or_default(),
                slug: r.try_get::<String, _>("slug").unwrap_or_default(),
                question: faq_q,
                summary: r
                    .try_get::<Option<String>, _>("summary")
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
                answer_md: faq_a,
                category: r
                    .try_get::<Option<String>, _>("category")
                    .ok()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "常见问题".to_string()),
                keywords: faq_kws,
                keyword_ids: faq_kw_ids,
                audience: r
                    .try_get::<Option<String>, _>("audience")
                    .ok()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "public".to_string()),
                status: r
                    .try_get::<Option<String>, _>("status")
                    .ok()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "draft".to_string()),
                version,
                knowledge_source_id: r
                    .try_get::<Option<String>, _>("knowledge_source_id")
                    .ok()
                    .flatten(),
                similarity: fused,
            });
        }
    }
    candidates.sort_by(|a, b| {
        b.similarity
            .partial_cmp(&a.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    candidates.truncate(top_k);
    candidates
}

async fn query_grounding_chunks(
    pool: &PgPool,
    tenant_id: &str,
    query_text: &str,
    site_id: Option<&str>,
    exclude_source_id: Option<&str>,
    top_k: usize,
) -> Vec<GroundChunk> {
    let tokens = tokenize_zh_en(query_text);
    let site_filter = site_id.filter(|s| !s.is_empty());
    let exclude_filter = exclude_source_id.filter(|s| !s.is_empty());
    let mut where_parts = vec!["kc.tenant_id = $2::uuid".to_string()];
    let mut next = 3usize;
    if site_filter.is_some() {
        where_parts.push(format!(
            "(${next}::uuid = ANY(kc.site_ids) OR cardinality(kc.site_ids) = 0)"
        ));
        next += 1;
    }
    if exclude_filter.is_some() {
        where_parts.push(format!("kc.source_id != ${next}::uuid"));
    }
    let sql = format!(
        "SELECT kc.id::text AS id, kc.source_id::text AS source_id, ks.title,
                kc.audience, kc.content,
                COALESCE(ts_rank(kc.tsv, plainto_tsquery('simple', $1)), 0)::float8 AS bm25,
                COALESCE(similarity(kc.content, $1), 0)::float8 AS trgm
         FROM knowledge_chunks kc
         JOIN knowledge_sources ks ON ks.id = kc.source_id
         WHERE {}
         LIMIT 60",
        where_parts.join(" AND ")
    );
    let mut q = sqlx::query(&sql).bind(query_text).bind(tenant_id);
    if let Some(sid) = site_filter {
        q = q.bind(sid);
    }
    if let Some(es) = exclude_filter {
        q = q.bind(es);
    }
    let rows = q.fetch_all(pool).await.unwrap_or_default();
    let mut scored: Vec<GroundChunk> = Vec::new();
    for r in &rows {
        let title: String = r
            .try_get::<Option<String>, _>("title")
            .ok()
            .flatten()
            .unwrap_or_default();
        let content: String = r
            .try_get::<Option<String>, _>("content")
            .ok()
            .flatten()
            .unwrap_or_default();
        let title_l = title.to_lowercase();
        let haystack = format!("{title_l} {}", content.to_lowercase());
        let hits = tokens.iter().filter(|t| haystack.contains(t.as_str())).count();
        let title_hits = tokens
            .iter()
            .filter(|t| title_l.contains(t.as_str()))
            .count();
        let denom = std::cmp::max(1, std::cmp::min(tokens.len(), 6)) as f64;
        let ratio = (hits as f64 / denom).min(1.0);
        let title_bonus = (title_hits as f64 * 0.08).min(0.22);
        let bm25: f64 = r.try_get("bm25").unwrap_or(0.0);
        let trgm: f64 = r.try_get("trgm").unwrap_or(0.0);
        let score = py_round_ndigits(
            ratio * 0.62
                + title_bonus
                + (bm25 * 3.0).min(1.0) * 0.12
                + (trgm * 1.8).min(1.0) * 0.16,
            3,
        )
        .min(0.98);
        if hits >= 2 || score >= 0.25 {
            scored.push(GroundChunk {
                chunk_id: r.try_get::<String, _>("id").unwrap_or_default(),
                source_id: r.try_get::<String, _>("source_id").unwrap_or_default(),
                source_title: title,
                audience: r
                    .try_get::<Option<String>, _>("audience")
                    .ok()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "public".to_string()),
                content,
                score,
            });
        }
    }
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(top_k);
    scored
}

fn inherit_strictest_audience(chunks: &[GroundChunk], existing: Option<&str>) -> String {
    let rank = |a: &str| -> i32 {
        match a {
            "authenticated" => 1,
            "vip" => 2,
            _ => 0,
        }
    };
    let mut strictest = existing.filter(|s| !s.is_empty()).unwrap_or("public").to_string();
    for c in chunks {
        if c.score >= 0.30 {
            let aud = if c.audience.is_empty() {
                "public"
            } else {
                c.audience.as_str()
            };
            if rank(aud) > rank(&strictest) {
                strictest = aud.to_string();
            }
        }
    }
    strictest
}

// ---------------- Deterministic composition ----------------

fn is_novel_sentence(
    sentence: &str,
    existing_tokens: &HashSet<String>,
) -> bool {
    let s = sentence.trim();
    if char_len(s) < 12 {
        return false;
    }
    let toks: HashSet<String> = tokenize_zh_en(s).into_iter().collect();
    if toks.is_empty() {
        return false;
    }
    let uncovered = toks.iter().filter(|t| !existing_tokens.contains(*t)).count();
    uncovered as f64 / toks.len() as f64 >= 0.42
}

fn extract_novel_points(
    existing_md: &str,
    existing_keywords: &[String],
    topic: &Topic,
    matched_keywords: &[BusinessKeyword],
    kb_chunks: &[GroundChunk],
) -> (Vec<String>, Vec<String>) {
    let existing_tokens: HashSet<String> = tokenize_zh_en(existing_md).into_iter().collect();
    let existing_kw_lower: HashSet<String> = existing_keywords
        .iter()
        .map(|k| k.to_lowercase())
        .collect();
    let new_keywords: Vec<String> = matched_keywords
        .iter()
        .filter(|kw| !existing_kw_lower.contains(&kw.keyword.to_lowercase()))
        .map(|kw| kw.keyword.clone())
        .collect();
    let mut novel_snippets: Vec<String> = Vec::new();
    for rep in &topic.agent_replies {
        if is_novel_sentence(rep, &existing_tokens) {
            novel_snippets.push(format!("**人工顾问补充实践**：{rep}"));
        }
    }
    for fu in &topic.followups {
        if is_novel_sentence(fu, &existing_tokens) {
            novel_snippets.push(format!(
                "**用户延伸追问场景**：针对「{fu}」，请结合具体额度/权限条件按对应规则核验处理。"
            ));
        }
    }
    for ch in kb_chunks.iter().take(2) {
        if ch.score >= 0.45 && is_novel_sentence(&ch.content, &existing_tokens) {
            novel_snippets.push(format!(
                "**权威知识库补充（{}）**：{}",
                ch.source_title, ch.content
            ));
        }
    }
    if topic.agent_replies.is_empty() {
        for ai_rep in &topic.ai_replies {
            if is_novel_sentence(ai_rep, &existing_tokens) && novel_snippets.len() < 2 {
                novel_snippets.push(format!("**补充处理说明**：{ai_rep}"));
            }
        }
    }
    for kw in matched_keywords {
        let hint = if kw.intent_hint.is_empty() {
            ""
        } else {
            kw.intent_hint.as_str()
        };
        if !hint.is_empty()
            && is_novel_sentence(hint, &existing_tokens)
            && novel_snippets.len() < 3
        {
            novel_snippets.push(format!("**核心业务口径（{}）**：{hint}", kw.keyword));
        }
    }
    novel_snippets.truncate(3);
    (novel_snippets, new_keywords)
}

fn normalize_question_title(raw_q: &str, matched_keywords: &[BusinessKeyword]) -> String {
    let mut q = raw_q.trim().replace('\n', " ");
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let prefix_re = PREFIX_RE.get_or_init(|| {
        Regex::new(r"^(请问|帮我查一下|想问一下|咨询一下)[，,：:\s]*").expect("regex")
    });
    q = prefix_re.replace_all(&q, "").to_string();
    if char_len(&q) > 72 {
        let head = first_chars(&q, 70);
        let head = head.trim_end_matches(|c| matches!(c, '，' | ',' | '。' | '；' | ';'));
        q = format!("{head}？");
    }
    if !q.ends_with('？') && !q.ends_with('?') {
        q.push('？');
    }
    if char_len(&q) < 12 {
        if let Some(first) = matched_keywords.first() {
            q = format!("关于「{}」的常见问题：{q}", first.keyword);
        }
    }
    q
}

fn compose_new_faq_md(
    question: &str,
    topic: &Topic,
    matched_keywords: &[BusinessKeyword],
    kb_chunks: &[GroundChunk],
) -> (String, String) {
    let agent_replies = &topic.agent_replies;
    let ai_replies = &topic.ai_replies;
    let followups = &topic.followups;
    let core_answer: String = if !agent_replies.is_empty() {
        agent_replies[0].clone()
    } else if !kb_chunks.is_empty() && kb_chunks[0].score >= 0.45 {
        kb_chunks[0].content.clone()
    } else if !ai_replies.is_empty() {
        ai_replies[0].clone()
    } else if let Some(first_kw) = matched_keywords.first() {
        if !first_kw.intent_hint.is_empty() {
            first_kw.intent_hint.clone()
        } else {
            format!("针对「{question}」，请参考以下标准化操作与业务规则说明。")
        }
    } else {
        format!("针对「{question}」，请参考以下标准化操作与业务规则说明。")
    };
    let summary = first_chars(core_answer.replace('\n', " ").trim(), 160);
    let mut sections: Vec<String> = vec![
        "## 核心结论".to_string(),
        String::new(),
        core_answer.clone(),
        String::new(),
    ];
    let mut detail_points: Vec<String> = Vec::new();
    for ch in kb_chunks.iter().take(3) {
        if ch.content.trim() != core_answer.trim() && ch.score >= 0.35 {
            detail_points.push(format!(
                "- **参考规范（{}）**：{}",
                ch.source_title, ch.content
            ));
        }
    }
    if !ai_replies.is_empty() && ai_replies[0].trim() != core_answer.trim() {
        detail_points.push(format!("- **客服解答要点**：{}", ai_replies[0]));
    }
    for kw in matched_keywords.iter().take(2) {
        let hint = kw.intent_hint.trim();
        if !hint.is_empty()
            && !core_answer.contains(hint)
            && !detail_points.iter().any(|p| p.contains(hint))
        {
            detail_points.push(format!("- **{}口径说明**：{hint}", kw.keyword));
        }
    }
    if !detail_points.is_empty() {
        sections.push("## 详细规则与操作建议".to_string());
        sections.push(String::new());
        sections.extend(detail_points);
        sections.push(String::new());
    }
    if !followups.is_empty() {
        sections.push("## 延伸关注场景".to_string());
        sections.push(String::new());
        for fu in followups.iter().take(2) {
            sections.push(format!("- **常见追问**：{fu}"));
        }
        sections.push(String::new());
    }
    if !matched_keywords.is_empty() {
        let kw_tags = matched_keywords
            .iter()
            .map(|k| format!("`{}`", k.keyword))
            .collect::<Vec<_>>()
            .join("、");
        sections.push("## 关联业务关键词".to_string());
        sections.push(String::new());
        sections.push(format!("本文档围绕以下核心业务主题沉淀：{kw_tags}。"));
    }
    (sections.join("\n").trim().to_string(), summary)
}

fn parse_json_loose(content: &str) -> Option<Value> {
    static FENCE_STRIP_RE: OnceLock<Regex> = OnceLock::new();
    let strip_re = FENCE_STRIP_RE
        .get_or_init(|| Regex::new(r"(?i)^```(?:json)?\s*|\s*```$").expect("regex"));
    let cleaned = replace_all(content.trim(), strip_re, |_| String::new());
    if let Ok(parsed) = serde_json::from_str::<Value>(&cleaned) {
        return if parsed.is_object() { Some(parsed) } else { None };
    }
    static BRACE_RE: OnceLock<Regex> = OnceLock::new();
    let brace_re = BRACE_RE.get_or_init(|| Regex::new(r"\{[\s\S]*\}").expect("regex"));
    if let Ok(Some(m)) = brace_re.find(&cleaned) {
        if let Ok(parsed) = serde_json::from_str::<Value>(m.as_str()) {
            return if parsed.is_object() { Some(parsed) } else { None };
        }
    }
    None
}

async fn call_llm_json(
    gateway: &ProviderGateway,
    system_prompt: &str,
    user_prompt: &str,
    tenant_id: Option<&str>,
    site_id: Option<&str>,
) -> (Option<Value>, Option<String>) {
    if let Some(tid) = tenant_id {
        let messages = vec![
            json!({"role": "system", "content": system_prompt}),
            json!({"role": "user", "content": user_prompt}),
        ];
        let llm_res = gateway
            .chat_completion(tid, "faq_generation", &messages, site_id, true, None, None)
            .await;
        if let Some(res) = llm_res {
            if let Some(text) = res
                .get("text")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                if let Some(parsed) = parse_json_loose(text) {
                    let model = res
                        .get("model")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("gateway")
                        .to_string();
                    return (Some(parsed), Some(format!("llm:{model}")));
                }
            }
        }
    }
    let api_key = &gateway.resolver.llm_api_key;
    if api_key.is_empty() {
        return (None, None);
    }
    let url = format!("{}/chat/completions", gateway.resolver.llm_base_url);
    let body = json!({
        "model": gateway.resolver.llm_model,
        "temperature": 0.2,
        "response_format": {"type": "json_object"},
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_prompt},
        ],
    });
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .timeout(std::time::Duration::from_secs(18))
        .json(&body)
        .send()
        .await;
    let Ok(resp) = resp else { return (None, None) };
    if resp.status().as_u16() != 200 {
        return (None, None);
    }
    let Ok(data) = resp.json::<Value>().await else {
        return (None, None);
    };
    let content = data
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if let Some(parsed) = parse_json_loose(&content) {
        return (
            Some(parsed),
            Some(format!("llm:{}", gateway.resolver.llm_model)),
        );
    }
    (None, None)
}

pub async fn analyze_for_faq(
    req: &FaqAnalyzeRequest,
    gateway: &ProviderGateway,
    pool: &PgPool,
) -> Value {
    let topics = extract_topics(req);
    let all_keywords = fetch_business_keywords(pool, &req.tenant_id, req.site_id.as_deref()).await;
    let threshold = req
        .policy
        .duplicate_similarity_threshold
        .max(0.35)
        .min(0.92);
    let mut engine_mode = "hybrid-rag-deterministic".to_string();
    let mut results: Vec<Value> = Vec::new();

    for topic in &topics {
        let raw_q = topic.raw_question.clone();
        let combined_text = topic.combined_text.clone();
        if topic.is_small_talk {
            results.push(json!({
                "extractedQuestion": raw_q,
                "matchedKeywords": [],
                "matchedKeywordIds": [],
                "candidateFaqs": [],
                "decision": "skip",
                "decisionReason": "对话内容属于寒暄、纯转人工请求或个人联系方式，不具备沉淀为通用 FAQ 的业务价值",
                "targetFaqId": null,
                "confidence": 0.95,
                "audience": "public",
                "sourceKbIds": [],
                "engineMode": engine_mode,
            }));
            continue;
        }
        let matched_kws = match_business_keywords(&combined_text, &all_keywords);
        let matched_kw_names: Vec<String> =
            matched_kws.iter().map(|k| k.keyword.clone()).collect();
        let matched_kw_ids: Vec<String> = matched_kws.iter().map(|k| k.id.clone()).collect();
        let default_category = match req.keyword_category.as_deref().filter(|s| !s.is_empty()) {
            Some(c) => c.to_string(),
            None => matched_kws
                .first()
                .map(|k| k.category.clone())
                .unwrap_or_else(|| "常见问题".to_string()),
        };
        let query_for_sim = format!("{raw_q} {}", topic.followups.join(" "));
        let candidates = find_similar_faqs(
            pool,
            &req.tenant_id,
            req.site_id.as_deref(),
            &query_for_sim,
            &matched_kw_ids,
            5,
        )
        .await;
        let top_cand: Option<&FaqCandidate> = candidates.first().filter(|c| c.similarity >= threshold);
        let all_top_cand = candidates.first();
        let exclude_source_id = top_cand.and_then(|c| c.knowledge_source_id.as_deref());
        let query_for_kb = format!(
            "{} {raw_q} {}",
            matched_kw_names.join(" "),
            topic.followups.join(" ")
        );
        let kb_chunks = query_grounding_chunks(
            pool,
            &req.tenant_id,
            &query_for_kb,
            req.site_id.as_deref(),
            exclude_source_id,
            4,
        )
        .await;
        let mut source_kb_ids: Vec<String> = Vec::new();
        for c in &kb_chunks {
            if c.score >= 0.38 && !source_kb_ids.contains(&c.source_id) {
                source_kb_ids.push(c.source_id.clone());
            }
        }
        let inherited_audience = inherit_strictest_audience(
            &kb_chunks,
            top_cand.map(|c| c.audience.as_str()),
        );
        let cand_summary_list: Vec<Value> = candidates
            .iter()
            .map(|c| c.summary_json())
            .collect();

        let system_prompt = "你是企业 AI 客服系统的 FAQ 知识架构师。请根据【用户问题与对话】【业务核心关键词】【权威知识库切片】以及【已有相似 FAQ 候选】，判断应该执行 create（新增FAQ）、update（完善已有FAQ）还是 skip（跳过）。\n严格约束：\n1. 禁止包含真实手机号、邮箱、订单号、API Key 或客户隐私。\n2. 如果候选 FAQ 中已有高度相关条目：仅当本次对话/问题提供了已有 FAQ 未覆盖的新追问、新边界条件、新步骤或人工坐席补充方案时才返回 update，否则返回 skip。\n3. 仅返回合法 JSON 对象，包含字段：decision('create'|'update'|'skip'), decisionReason, targetFaqId(update/skip时填命中id否则null), question, summary, answerMd, category, keywords(string[]), changeSummary(update时必填), confidence(0~1浮点数)。";
        let user_prompt_obj = json!({
            "siteName": req.site_name,
            "mode": req.mode,
            "topic": topic.to_json(),
            "matchedKeywords": matched_kws.iter().map(|k| k.to_json()).collect::<Vec<_>>(),
            "groundingKnowledge": kb_chunks.iter().map(|c| c.to_json()).collect::<Vec<_>>(),
            "existingFaqCandidates": candidates.iter().take(3).map(|c| c.to_json()).collect::<Vec<_>>(),
        });
        let user_prompt = py_json_dumps(&user_prompt_obj);
        let (llm_out, llm_mode_label) = call_llm_json(
            gateway,
            system_prompt,
            &user_prompt,
            Some(&req.tenant_id),
            req.site_id.as_deref(),
        )
        .await;

        if let Some(llm_obj) = llm_out {
            let dec = llm_obj
                .get("decision")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if matches!(dec, "create" | "update" | "skip") {
                let mut target_id = llm_obj
                    .get("targetFaqId")
                    .cloned()
                    .unwrap_or(Value::Null);
                if dec != "create" && !py_truthy(Some(&target_id)) {
                    if let Some(tc) = all_top_cand {
                        target_id = json!(tc.id);
                    }
                }
                let mut kws_merged: Vec<Value> = Vec::new();
                if let Some(Value::Array(arr)) = llm_obj.get("keywords") {
                    for item in arr {
                        if !kws_merged.contains(item) {
                            kws_merged.push(item.clone());
                        }
                    }
                }
                for name in &matched_kw_names {
                    let v = json!(name);
                    if !kws_merged.contains(&v) {
                        kws_merged.push(v);
                    }
                }
                kws_merged.truncate(8);
                engine_mode = llm_mode_label
                    .clone()
                    .unwrap_or_else(|| "llm+hybrid-rag".to_string());
                let fallback_norm = normalize_question_title(&raw_q, &matched_kws);
                let q_src = if py_truthy(llm_obj.get("question")) {
                    py_str(llm_obj.get("question").unwrap())
                } else {
                    fallback_norm
                };
                let extracted_q = sanitize_pii(&q_src);
                let summary = sanitize_pii(&py_str_or_empty(llm_obj.get("summary")));
                let answer_md = sanitize_pii(&py_str_or_empty(llm_obj.get("answerMd")));
                let category_val = if py_truthy(llm_obj.get("category")) {
                    llm_obj.get("category").cloned().unwrap()
                } else {
                    json!(default_category)
                };
                let change_summary = if py_truthy(llm_obj.get("changeSummary")) {
                    py_str(llm_obj.get("changeSummary").unwrap())
                } else {
                    String::new()
                };
                let decision_reason = if py_truthy(llm_obj.get("decisionReason")) {
                    py_str(llm_obj.get("decisionReason").unwrap())
                } else {
                    "LLM 结合已有 FAQ 与知识库完成判定".to_string()
                };
                let conf_raw = match llm_obj.get("confidence") {
                    None => 0.88,
                    Some(v) => py_to_f64(Some(v)).unwrap_or(0.88),
                };
                let confidence = py_round_ndigits(conf_raw.max(0.5).min(0.99), 3);
                results.push(json!({
                    "extractedQuestion": extracted_q.clone(),
                    "matchedKeywords": kws_merged,
                    "matchedKeywordIds": matched_kw_ids,
                    "candidateFaqs": cand_summary_list,
                    "decision": dec,
                    "decisionReason": decision_reason,
                    "targetFaqId": target_id,
                    "question": extracted_q,
                    "summary": summary,
                    "answerMd": answer_md,
                    "category": category_val,
                    "changeSummary": change_summary,
                    "confidence": confidence,
                    "audience": inherited_audience,
                    "sourceKbIds": source_kb_ids,
                    "engineMode": engine_mode,
                }));
                continue;
            }
        }

        let norm_q = normalize_question_title(&raw_q, &matched_kws);
        if let Some(tc) = top_cand {
            let (novel_snippets, new_kws) = extract_novel_points(
                &tc.answer_md,
                &tc.keywords,
                topic,
                &matched_kws,
                &kb_chunks,
            );
            if !novel_snippets.is_empty() || !new_kws.is_empty() {
                let base_md = tc.answer_md.trim_end().to_string();
                let updated_md = if !novel_snippets.is_empty() {
                    let bullets = novel_snippets
                        .iter()
                        .map(|s| format!("- {s}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let heading = "## 最新对话补充与延伸解答";
                    if base_md.contains(heading) {
                        format!("{base_md}\n{bullets}")
                    } else {
                        format!("{base_md}\n\n{heading}\n\n{bullets}")
                    }
                } else {
                    base_md.clone()
                };
                let mut merged_kws: Vec<String> = Vec::new();
                for s in tc
                    .keywords
                    .iter()
                    .chain(matched_kw_names.iter())
                    .chain(new_kws.iter())
                {
                    if !merged_kws.contains(s) {
                        merged_kws.push(s.clone());
                    }
                }
                merged_kws.truncate(8);
                let mut merged_kw_ids: Vec<String> = Vec::new();
                for s in tc.keyword_ids.iter().chain(matched_kw_ids.iter()) {
                    if !merged_kw_ids.contains(s) {
                        merged_kw_ids.push(s.clone());
                    }
                }
                let mut change_parts: Vec<String> = Vec::new();
                if !novel_snippets.is_empty() {
                    change_parts.push(format!(
                        "新增 {} 条对话场景/知识库补充说明",
                        novel_snippets.len()
                    ));
                }
                if !new_kws.is_empty() {
                    change_parts.push(format!(
                        "补充覆盖核心关键词：{}",
                        new_kws.join("、")
                    ));
                }
                let change_summary = change_parts.join("；");
                let conf = py_round_ndigits(
                    (0.82_f64
                        + if !kb_chunks.is_empty() { 0.06 } else { 0.0 }
                        + if !topic.agent_replies.is_empty() { 0.05 } else { 0.0 })
                    .min(0.96),
                    3,
                );
                let sim_pct = (tc.similarity * 100.0) as i64;
                let decision_reason = format!(
                    "命中已有 FAQ《{}》（综合相似度 {sim_pct}%），检测到新对话包含未覆盖的增量价值（{change_summary}），建议完善原 FAQ 文档与页面",
                    tc.question
                );
                let summary = if !tc.summary.is_empty() {
                    tc.summary.clone()
                } else {
                    first_chars(&updated_md, 150)
                };
                let category = if !tc.category.is_empty() {
                    tc.category.clone()
                } else {
                    default_category.clone()
                };
                results.push(json!({
                    "extractedQuestion": norm_q,
                    "matchedKeywords": merged_kws,
                    "matchedKeywordIds": merged_kw_ids,
                    "candidateFaqs": cand_summary_list,
                    "decision": "update",
                    "decisionReason": decision_reason,
                    "targetFaqId": tc.id,
                    "question": tc.question,
                    "summary": summary,
                    "answerMd": updated_md,
                    "category": category,
                    "changeSummary": change_summary,
                    "confidence": conf,
                    "audience": inherited_audience,
                    "sourceKbIds": source_kb_ids,
                    "engineMode": "hybrid-rag-deterministic",
                }));
            } else {
                let sim_pct = (tc.similarity * 100.0) as i64;
                let decision_reason = format!(
                    "已有 FAQ《{}》（综合相似度 {sim_pct}%）已完整覆盖该问题要点，本次记录无明显增量信息；已自动为原 FAQ 累计提问热度",
                    tc.question
                );
                results.push(json!({
                    "extractedQuestion": norm_q,
                    "matchedKeywords": matched_kw_names,
                    "matchedKeywordIds": matched_kw_ids,
                    "candidateFaqs": cand_summary_list,
                    "decision": "skip",
                    "decisionReason": decision_reason,
                    "targetFaqId": tc.id,
                    "confidence": py_round_ndigits(tc.similarity, 3),
                    "audience": tc.audience,
                    "sourceKbIds": source_kb_ids,
                    "engineMode": "hybrid-rag-deterministic",
                }));
            }
        } else {
            let has_substance = !matched_kws.is_empty()
                || !kb_chunks.is_empty()
                || !topic.agent_replies.is_empty()
                || !topic.ai_replies.is_empty()
                || req.mode == "question"
                || req.mode == "keyword_gap";
            if !has_substance {
                results.push(json!({
                    "extractedQuestion": norm_q,
                    "matchedKeywords": [],
                    "matchedKeywordIds": [],
                    "candidateFaqs": cand_summary_list,
                    "decision": "skip",
                    "decisionReason": "未命中任何核心业务关键词、知识库支撑或有效坐席回复，信息量不足以生成可靠 FAQ",
                    "targetFaqId": null,
                    "confidence": 0.55,
                    "audience": "public",
                    "sourceKbIds": [],
                    "engineMode": "hybrid-rag-deterministic",
                }));
                continue;
            }
            let (answer_md, summary) =
                compose_new_faq_md(&norm_q, topic, &matched_kws, &kb_chunks);
            let mut conf = 0.76_f64;
            if !kb_chunks.is_empty() && kb_chunks[0].score >= 0.45 {
                conf += 0.10;
            }
            if !matched_kws.is_empty() {
                conf += 0.06;
            }
            if !topic.agent_replies.is_empty() {
                conf += 0.05;
            }
            let conf = py_round_ndigits(conf.min(0.96), 3);
            let sim_note = match all_top_cand {
                Some(tc) => format!(
                    "最相近 FAQ 相似度仅 {}%（低于查重阈值 {}%）",
                    (tc.similarity * 100.0) as i64,
                    (threshold * 100.0) as i64
                ),
                None => "当前站点尚无相关 FAQ 文档".to_string(),
            };
            let kw_note = if !matched_kw_names.is_empty() {
                format!("命中业务核心词「{}」", matched_kw_names.join("、"))
            } else {
                "属于新发现的用户高频关注主题".to_string()
            };
            let decision_reason = format!(
                "{sim_note}，且{kw_note}，已结合知识库与对话内容自动新增 FAQ 文档与独立页面"
            );
            results.push(json!({
                "extractedQuestion": norm_q,
                "matchedKeywords": matched_kw_names,
                "matchedKeywordIds": matched_kw_ids,
                "candidateFaqs": cand_summary_list,
                "decision": "create",
                "decisionReason": decision_reason,
                "targetFaqId": null,
                "question": norm_q,
                "summary": summary,
                "answerMd": answer_md,
                "category": default_category,
                "changeSummary": "AI 自动新建 FAQ 文档与页面",
                "confidence": conf,
                "audience": inherited_audience,
                "sourceKbIds": source_kb_ids,
                "engineMode": "hybrid-rag-deterministic",
            }));
        }
    }

    json!({
        "mode": req.mode,
        "engineMode": engine_mode,
        "topicCount": results.len(),
        "items": results,
    })
}

// ---------------- FAQ generation / mining ----------------

pub(crate) fn extract_json_any(text: &str) -> Option<Value> {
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
        return Some(parsed);
    }
    static ANY_RE: OnceLock<Regex> = OnceLock::new();
    let any_re = ANY_RE.get_or_init(|| Regex::new(r"(\{[\s\S]*\}|\[[\s\S]*\])").expect("regex"));
    if let Ok(Some(cap)) = any_re.captures(&cleaned) {
        if let Some(m) = cap.get(1) {
            if let Ok(parsed) = serde_json::from_str::<Value>(m.as_str()) {
                return Some(parsed);
            }
        }
    }
    None
}

pub async fn generate_faq_from_source(
    gateway: &ProviderGateway,
    pool: &PgPool,
    tenant_id: &str,
    source_title: &str,
    chunks: &[String],
    count: i64,
) -> Value {
    let joined_chunks = chunks
        .iter()
        .take(12)
        .enumerate()
        .map(|(i, c)| format!("[片段{}] {}", i + 1, first_chars(c, 700)))
        .collect::<Vec<_>>()
        .join("\n\n");
    let count = count.max(1).min(20);
    let system_prompt = "你是企业知识库运营专家。请从给定文档内容中提炼高质量、可直接用于客服问答的中文 FAQ，严格返回 JSON 对象：{\"items\":[{\"question\":\"标准问法\",\"similarQuestions\":[\"相似问1\",\"相似问2\"],\"answer\":\"准确、清晰、结构化的答复（不超过260字）\"}]}。不要编造文档中不存在的数据或承诺。";
    let user_content = format!(
        "文档标题：《{}》\n需要提炼条数：{}\n\n文档内容：\n{}",
        source_title, count, joined_chunks
    );
    let messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_content}),
    ];
    let llm_res = gateway
        .chat_completion(tenant_id, "faq_generation", &messages, None, true, None, None)
        .await;
    let mut raw_items: Vec<Value> = Vec::new();
    let mut mode = "deterministic-fallback".to_string();
    if let Some(res) = llm_res.as_ref() {
        if let Some(text) = res.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let parsed = extract_json_any(text);
            let model = res
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match parsed {
                Some(Value::Object(ref obj)) => {
                    if let Some(Value::Array(items)) = obj.get("items") {
                        raw_items = items.clone();
                        mode = format!("ai:{model}");
                    }
                }
                Some(Value::Array(items)) => {
                    raw_items = items;
                    mode = format!("ai:{model}");
                }
                _ => {}
            }
        }
    }
    if raw_items.is_empty() {
        static FIRST_LINE_RE: OnceLock<Regex> = OnceLock::new();
        let fl_re = FIRST_LINE_RE
            .get_or_init(|| Regex::new(r"^[【#\-\s]+|[】\s]+$").expect("regex"));
        for (i, chunk) in chunks.iter().take(count as usize).enumerate() {
            let clean_c = chunk.trim();
            if clean_c.is_empty() {
                continue;
            }
            let first_line_raw = clean_c.split('\n').next().unwrap_or("");
            let cleaned = replace_all(first_line_raw, fl_re, |_| String::new());
            let first_line = first_chars(&cleaned, 36);
            let question = format!(
                "关于「{}」中的{}，具体规则是什么？",
                source_title,
                if first_line.is_empty() {
                    format!("核心说明 {}", i + 1)
                } else {
                    first_line.clone()
                }
            );
            let similar = format!("{} {} 怎么处理？", source_title, first_line);
            raw_items.push(json!({
                "question": question,
                "similarQuestions": [similar],
                "answer": first_chars(clean_c, 320),
            }));
        }
    }
    let mut enriched: Vec<Value> = Vec::new();
    for item in raw_items.iter().take(count as usize) {
        let q = py_str_or_empty(item.get("question")).trim().to_string();
        let a = py_str_or_empty(item.get("answer")).trim().to_string();
        if q.is_empty() || a.is_empty() {
            continue;
        }
        let (dup_id, dup_score) = find_duplicate_chunk(gateway, pool, tenant_id, &q).await;
        let similar_qs: Vec<String> = match item.get("similarQuestions") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|s| py_str(s).trim().to_string())
                .filter(|s| !s.is_empty())
                .take(5)
                .collect(),
            _ => Vec::new(),
        };
        enriched.push(json!({
            "question": q,
            "similarQuestions": similar_qs,
            "answer": a,
            "duplicateChunkId": dup_id,
            "duplicateScore": py_round_ndigits(dup_score, 3),
        }));
    }
    json!({"mode": mode, "items": enriched})
}

pub async fn mine_faq_from_conversations(
    gateway: &ProviderGateway,
    pool: &PgPool,
    tenant_id: &str,
    transcripts: &[Value],
    max_items: i64,
) -> Value {
    let max_items = max_items.max(1).min(15);
    let mut scrubbed_blocks: Vec<String> = Vec::new();
    for t in transcripts.iter().take(15) {
        let Some(to) = t.as_object() else { continue };
        let cid = py_get_str_default(to, "conversationId", "");
        let gap = py_str_or_empty(to.get("knowledgeGapTopic"));
        let msgs = match to.get("messages") {
            Some(Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        let mut lines: Vec<String> = Vec::new();
        for m in msgs.iter().take(12) {
            let Some(mo) = m.as_object() else { continue };
            if py_truthy(mo.get("internalNote")) {
                continue;
            }
            lines.push(format!(
                "  {}: {}",
                py_get_str_default(mo, "senderType", "unknown"),
                crate::ai_chat::scrub_pii(&py_get_str_default(mo, "content", ""))
            ));
        }
        let gap_s = crate::ai_chat::scrub_pii(&gap);
        let gap_part = if gap_s.is_empty() { "无" } else { &gap_s };
        scrubbed_blocks.push(format!(
            "会话 {}（缺口主题：{}）：\n{}",
            first_chars(&cid, 8),
            gap_part,
            lines.join("\n")
        ));
    }
    let system_prompt = "你是客服知识运营专家。请从已脱敏的历史客服会话与知识缺口中，提炼高频且可复用的通用 FAQ。严禁在输出中保留任何个人手机号、邮箱、订单号、密钥或特定客户名称。严格返回 JSON 对象：{\"items\":[{\"question\":\"通用标准问法\",\"similarQuestions\":[\"相似问1\"],\"answer\":\"可复用的标准答复\"}]}。";
    let user_content = format!(
        "最多提炼 {} 条 FAQ：\n\n{}",
        max_items,
        scrubbed_blocks.join("\n\n")
    );
    let messages = vec![
        json!({"role": "system", "content": system_prompt}),
        json!({"role": "user", "content": user_content}),
    ];
    let llm_res = gateway
        .chat_completion(tenant_id, "faq_generation", &messages, None, true, None, None)
        .await;
    let mut raw_items: Vec<Value> = Vec::new();
    let mut mode = "deterministic-fallback".to_string();
    if let Some(res) = llm_res.as_ref() {
        if let Some(text) = res.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let parsed = extract_json_any(text);
            if let Some(Value::Object(obj)) = parsed {
                if let Some(Value::Array(items)) = obj.get("items") {
                    raw_items = items.clone();
                    let model = res
                        .get("model")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    mode = format!("ai:{model}");
                }
            }
        }
    }
    if raw_items.is_empty() {
        for t in transcripts.iter().take(max_items as usize) {
            let Some(to) = t.as_object() else { continue };
            let msgs: Vec<&Value> = match to.get("messages") {
                Some(Value::Array(a)) => a.iter().collect(),
                _ => Vec::new(),
            };
            let v_msg = msgs
                .iter()
                .filter_map(|m| m.as_object())
                .find(|mo| mo.get("senderType").and_then(|v| v.as_str()) == Some("visitor"))
                .map(|mo| {
                    crate::ai_chat::scrub_pii(&py_get_str_default(mo, "content", ""))
                })
                .unwrap_or_default();
            let a_msg = msgs
                .iter()
                .rev()
                .filter_map(|m| m.as_object())
                .find(|mo| {
                    matches!(
                        mo.get("senderType").and_then(|v| v.as_str()),
                        Some("agent") | Some("ai")
                    ) && !py_truthy(mo.get("internalNote"))
                })
                .map(|mo| {
                    crate::ai_chat::scrub_pii(&py_get_str_default(mo, "content", ""))
                })
                .unwrap_or_default();
            if !v_msg.is_empty() && !a_msg.is_empty() {
                raw_items.push(json!({
                    "question": first_chars(&v_msg, 80),
                    "similarQuestions": [],
                    "answer": first_chars(&a_msg, 320),
                }));
            }
        }
    }
    let mut enriched: Vec<Value> = Vec::new();
    for item in raw_items.iter().take(max_items as usize) {
        let q = crate::ai_chat::scrub_pii(&py_str_or_empty(item.get("question")).trim());
        let a = crate::ai_chat::scrub_pii(&py_str_or_empty(item.get("answer")).trim());
        if q.is_empty() || a.is_empty() {
            continue;
        }
        let (dup_id, dup_score) = find_duplicate_chunk(gateway, pool, tenant_id, &q).await;
        let similar_qs: Vec<String> = match item.get("similarQuestions") {
            Some(Value::Array(arr)) => arr
                .iter()
                .map(|s| py_str(s).trim().to_string())
                .filter(|s| !s.is_empty())
                .map(|s| crate::ai_chat::scrub_pii(&s))
                .take(5)
                .collect(),
            _ => Vec::new(),
        };
        enriched.push(json!({
            "question": q,
            "similarQuestions": similar_qs,
            "answer": a,
            "duplicateChunkId": dup_id,
            "duplicateScore": py_round_ndigits(dup_score, 3),
        }));
    }
    json!({"mode": mode, "items": enriched})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_pii_masks() {
        assert_eq!(
            sanitize_pii("赵老师您好，我姓沈，电话 138-1234-5678 邮箱 a@b.com ORD-1234 SF1234567890 sk_abcdef key"),
            "您好，电话 <联系电话> 邮箱 <联系邮箱> ORD-YYYYMMDD（订单编号示例） SF**********（运单号示例） <API_KEY> key"
        );
    }

    #[test]
    fn tokenize_mixed() {
        let t = tokenize_zh_en("请问这个产品有哪些版本和报价？SDK v2.0");
        assert_eq!(
            t,
            vec!["sdk", "v2.0", "问这", "个产", "产品", "品有", "有哪", "哪些", "些版", "版本", "本和", "和报", "报价"]
        );
    }

    #[test]
    fn small_talk_and_normalize_title() {
        assert!(is_small_talk("你好！"));
        assert!(is_small_talk("转人工"));
        assert!(is_small_talk("手机号 13812345678"));
        assert!(!is_small_talk("请问私有化部署怎么收费？"));
        let kws = vec![BusinessKeyword {
            id: "1".into(),
            site_id: None,
            keyword: "私有化".into(),
            category: "产品".into(),
            synonyms: vec![],
            priority: "high".into(),
            intent_hint: "".into(),
        }];
        assert_eq!(
            normalize_question_title("请问私有化部署报价？", &kws),
            "关于「私有化」的常见问题：私有化部署报价？"
        );
        assert_eq!(
            normalize_question_title("怎么部署", &kws),
            "关于「私有化」的常见问题：怎么部署？"
        );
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

fn unprocessable(msg: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": msg})),
    )
        .into_response()
}

pub async fn faq_analyze_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let req = match FaqAnalyzeRequest::from_value(&v) {
        Ok(r) => r,
        Err(msg) => return unprocessable(&msg),
    };
    let res = analyze_for_faq(&req, &state.ai, &state.db).await;
    Json(res).into_response()
}

pub async fn faq_generate_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let Some(obj) = v.as_object() else {
        return unprocessable("Invalid request payload");
    };
    let tenant_id = match obj.get("tenantId") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: tenantId"),
    };
    let source_title = match obj.get("sourceTitle") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: sourceTitle"),
    };
    let chunks: Vec<String> = match obj.get("chunks") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
        _ => return unprocessable("Field required: chunks"),
    };
    let count = obj.get("count").and_then(|x| x.as_i64()).unwrap_or(8);
    let res = generate_faq_from_source(&state.ai, &state.db, &tenant_id, &source_title, &chunks, count).await;
    Json(res).into_response()
}

pub async fn faq_mine_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(resp) = verify_internal_token(&state, &headers) {
        return resp;
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return unprocessable("Invalid request payload"),
    };
    let Some(obj) = v.as_object() else {
        return unprocessable("Invalid request payload");
    };
    let tenant_id = match obj.get("tenantId") {
        Some(Value::String(s)) => s.clone(),
        _ => return unprocessable("Field required: tenantId"),
    };
    let transcripts = match obj.get("transcripts") {
        Some(Value::Array(a)) => a.clone(),
        None | Some(Value::Null) => Vec::new(),
        _ => return unprocessable("Invalid field: transcripts"),
    };
    let max_items = obj.get("maxItems").and_then(|x| x.as_i64()).unwrap_or(10);
    let res = mine_faq_from_conversations(&state.ai, &state.db, &tenant_id, &transcripts, max_items).await;
    Json(res).into_response()
}
