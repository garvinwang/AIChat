//! Port of apps/api/src/lib/prompt-defaults.ts normalization and
//! PromptsService.resolveEffectivePromptForSite / toProfile.

use crate::util::{js_number, js_or, js_string, js_truthy};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

const DEFAULT_OBJECTION_HANDLING: &str = "若客户表示“先看看/暂时不方便留电话”，绝对不要施压或重复索要；请礼貌尊重并说明“没关系，您随时在线问我都行”，继续专业答疑，仅在客户主动需要详细方案或报价单时再轻度提示可留手机号发送。";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PromptVariablesConfig {
    pub phone_guide_enabled: bool,
    pub phone_guide_level: String,
    pub lead_trigger_timing: String,
    pub max_reply_chars: i64,
    pub objection_handling: String,
    pub value_hook_override: String,
    pub sla_text_override: String,
    pub temperature: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentPromptProfile {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub category: String,
    pub description: String,
    pub version: i64,
    pub role_prompt: String,
    pub knowledge_prompt: String,
    pub lead_guide_prompt: String,
    pub guardrail_prompt: String,
    pub output_style_prompt: String,
    pub variables: PromptVariablesConfig,
}

pub fn normalize_prompt_category(raw: Option<&Value>) -> String {
    match raw.and_then(|v| v.as_str()) {
        Some("hybrid") => "hybrid",
        Some("marketing") => "marketing",
        Some("service") => "service",
        Some("custom") => "custom",
        _ => "hybrid",
    }
    .to_string()
}

pub fn normalize_prompt_variables(raw: Option<&Value>, category: &str) -> PromptVariablesConfig {
    let empty = serde_json::Map::new();
    let src = match raw {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };

    let default_level = if category == "marketing" { "proactive" } else { "balanced" };
    let level_raw = if js_truthy(src.get("phoneGuideLevel")) {
        js_string(src.get("phoneGuideLevel"))
    } else {
        default_level.to_string()
    };
    let phone_guide_level = if ["gentle", "balanced", "proactive"].contains(&level_raw.as_str()) {
        level_raw
    } else {
        "balanced".to_string()
    };

    let timing_raw = js_or(src.get("leadTriggerTiming"), "inherit");
    let lead_trigger_timing =
        if ["inherit", "first_turn", "after_answer", "intent_or_turn2"].contains(&timing_raw.as_str()) {
            timing_raw
        } else {
            "inherit".to_string()
        };

    let max_chars_raw = js_number(src.get("maxReplyChars"));
    let max_reply_chars = if max_chars_raw.is_finite()
        && max_chars_raw >= 80.0
        && max_chars_raw <= 1500.0
    {
        max_chars_raw.round() as i64
    } else {
        260
    };

    let temperature = match src.get("temperature") {
        None => None,
        Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = js_number(Some(v));
            if n.is_finite() {
                Some(n.clamp(0.0, 1.5))
            } else {
                None
            }
        }
    };

    PromptVariablesConfig {
        phone_guide_enabled: match src.get("phoneGuideEnabled") {
            Some(Value::Bool(b)) => *b,
            _ => category != "service",
        },
        phone_guide_level,
        lead_trigger_timing,
        max_reply_chars,
        objection_handling: js_or(src.get("objectionHandling"), DEFAULT_OBJECTION_HANDLING)
            .trim()
            .to_string(),
        value_hook_override: if js_truthy(src.get("valueHookOverride")) {
            js_string(src.get("valueHookOverride")).trim().to_string()
        } else {
            String::new()
        },
        sla_text_override: if js_truthy(src.get("slaTextOverride")) {
            js_string(src.get("slaTextOverride")).trim().to_string()
        } else {
            String::new()
        },
        temperature,
    }
}

pub fn to_profile(row: &sqlx::postgres::PgRow) -> Result<AgentPromptProfile, sqlx::Error> {
    let id: Uuid = row.try_get("id")?;
    let name: Option<String> = row.try_get("name").ok();
    let slug: Option<String> = row.try_get("slug").ok();
    let category_raw: Option<String> = row.try_get("category").ok();
    let description: Option<String> = row.try_get("description").ok();
    let version: Option<i32> = row.try_get("version").ok();
    let role_prompt: Option<String> = row.try_get("role_prompt").ok();
    let knowledge_prompt: Option<String> = row.try_get("knowledge_prompt").ok();
    let lead_guide_prompt: Option<String> = row.try_get("lead_guide_prompt").ok();
    let guardrail_prompt: Option<String> = row.try_get("guardrail_prompt").ok();
    let output_style_prompt: Option<String> = row.try_get("output_style_prompt").ok();
    let variables_json: Option<Value> = row.try_get("variables_json").ok();

    let category = match category_raw.as_deref() {
        Some("hybrid") => "hybrid".to_string(),
        Some("marketing") => "marketing".to_string(),
        Some("service") => "service".to_string(),
        Some("custom") => "custom".to_string(),
        _ => "hybrid".to_string(),
    };

    let or_empty = |v: Option<String>| -> String {
        match v {
            Some(s) if !s.is_empty() => s,
            _ => String::new(),
        }
    };

    Ok(AgentPromptProfile {
        id: id.to_string(),
        name: match name {
            Some(s) if !s.is_empty() => s,
            _ => "默认提示词".to_string(),
        },
        slug: or_empty(slug),
        category: category.clone(),
        description: or_empty(description),
        version: version.unwrap_or(1) as i64,
        role_prompt: or_empty(role_prompt),
        knowledge_prompt: or_empty(knowledge_prompt),
        lead_guide_prompt: or_empty(lead_guide_prompt),
        guardrail_prompt: or_empty(guardrail_prompt),
        output_style_prompt: or_empty(output_style_prompt),
        variables: normalize_prompt_variables(variables_json.as_ref(), &category),
    })
}

const PROMPT_COLUMNS: &str = "SELECT id, name, slug, category, description, version, role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt, variables_json FROM agent_prompts";

/// Mirrors PromptsService.resolveEffectivePromptForSite().
pub async fn resolve_effective_prompt_for_site(
    pool: &PgPool,
    tenant_id: &str,
    site_id: Uuid,
    explicit_prompt_id: Option<Uuid>,
) -> Result<Option<AgentPromptProfile>, sqlx::Error> {
    if let Some(pid) = explicit_prompt_id {
        let sql = format!(
            "{PROMPT_COLUMNS} WHERE id = $1 AND tenant_id = $2::uuid AND enabled = TRUE LIMIT 1"
        );
        if let Some(row) = sqlx::query(&sql).bind(pid).bind(tenant_id).fetch_optional(pool).await? {
            return Ok(Some(to_profile(&row)?));
        }
    }

    let sql = format!(
        "{PROMPT_COLUMNS} WHERE tenant_id = $1::uuid AND enabled = TRUE AND $2::uuid = ANY(site_ids) ORDER BY is_default DESC, updated_at DESC LIMIT 1"
    );
    if let Some(row) = sqlx::query(&sql).bind(tenant_id).bind(site_id).fetch_optional(pool).await? {
        return Ok(Some(to_profile(&row)?));
    }

    let sql = format!(
        "{PROMPT_COLUMNS} WHERE tenant_id = $1::uuid AND enabled = TRUE AND is_default = TRUE ORDER BY updated_at DESC LIMIT 1"
    );
    if let Some(row) = sqlx::query(&sql).bind(tenant_id).fetch_optional(pool).await? {
        return Ok(Some(to_profile(&row)?));
    }

    let sql = format!(
        "{PROMPT_COLUMNS} WHERE tenant_id = $1::uuid AND enabled = TRUE AND cardinality(site_ids) = 0 ORDER BY created_at ASC LIMIT 1"
    );
    if let Some(row) = sqlx::query(&sql).bind(tenant_id).fetch_optional(pool).await? {
        return Ok(Some(to_profile(&row)?));
    }

    Ok(None)
}


/// Transaction-scoped variant of `resolve_effective_prompt_for_site` used by
/// proposal apply when the target prompt must be locked FOR UPDATE in the same tx.
pub async fn resolve_effective_prompt_for_site_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant_id: &str,
    site_id: Uuid,
    explicit_prompt_id: Option<Uuid>,
) -> Result<Option<AgentPromptProfile>, sqlx::Error> {
    if let Some(pid) = explicit_prompt_id {
        let sql = format!(
            "{PROMPT_COLUMNS} WHERE id = $1 AND tenant_id = $2::uuid AND enabled = TRUE LIMIT 1"
        );
        if let Some(row) = sqlx::query(&sql)
            .bind(pid)
            .bind(tenant_id)
            .fetch_optional(&mut **tx)
            .await?
        {
            return Ok(Some(to_profile(&row)?));
        }
    }
    let sql = format!(
        "{PROMPT_COLUMNS} WHERE tenant_id = $1::uuid AND enabled = TRUE AND $2::uuid = ANY(site_ids) ORDER BY is_default DESC, updated_at DESC LIMIT 1"
    );
    if let Some(row) = sqlx::query(&sql)
        .bind(tenant_id)
        .bind(site_id)
        .fetch_optional(&mut **tx)
        .await?
    {
        return Ok(Some(to_profile(&row)?));
    }
    let sql = format!(
        "{PROMPT_COLUMNS} WHERE tenant_id = $1::uuid AND enabled = TRUE AND is_default = TRUE ORDER BY updated_at DESC LIMIT 1"
    );
    if let Some(row) = sqlx::query(&sql)
        .bind(tenant_id)
        .fetch_optional(&mut **tx)
        .await?
    {
        return Ok(Some(to_profile(&row)?));
    }
    let sql = format!(
        "{PROMPT_COLUMNS} WHERE tenant_id = $1::uuid AND enabled = TRUE AND cardinality(site_ids) = 0 ORDER BY created_at ASC LIMIT 1"
    );
    if let Some(row) = sqlx::query(&sql)
        .bind(tenant_id)
        .fetch_optional(&mut **tx)
        .await?
    {
        return Ok(Some(to_profile(&row)?));
    }
    Ok(None)
}
