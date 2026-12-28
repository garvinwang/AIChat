pub mod demo;
pub mod prompts;

use crate::config::Config;
use crate::crypto::hash_password;
use sqlx::PgPool;
use std::collections::HashSet;
use thiserror::Error;

pub const DEFAULT_TENANT_ID: &str = "11111111-1111-4111-8111-111111111111";

const INIT_SCHEMA_SQL: &str = include_str!(
    "../../../../../infra/postgres/init/01-extensions-and-schema.sql"
);

macro_rules! migration {
    ($ver:expr, $file:expr) => {
        (
            $ver,
            $file,
            include_str!(concat!(
                "../../../../migrations/",
                $file
            )),
        )
    };
}

/// Versioned migration chain 002..014 (no 001), embedded from `rust/migrations/`.
const MIGRATIONS: &[(&str, &str, &str)] = &[
    migration!("002", "002_cli_and_ai_center.sql"),
    migration!("003", "003_site_scope_and_demo.sql"),
    migration!("004", "004_user_password_security.sql"),
    migration!("005", "005_chat_modes_and_leads.sql"),
    migration!("006", "006_lead_management_ai_cleaning.sql"),
    migration!("007", "007_username_auth.sql"),
    migration!("008", "008_faq_portal_and_domains.sql"),
    migration!("009", "009_site_telemetry_and_security.sql"),
    migration!("010", "010_system_releases.sql"),
    migration!("011", "011_agent_prompts.sql"),
    migration!("012", "012_standalone_chat_page.sql"),
    migration!("013", "013_unconverted_chat_diagnostics.sql"),
    migration!("014", "014_knowledge_editor_and_chunking.sql"),
    migration!("015", "015_saas_multi_tenant.sql"),
    migration!("016", "016_conversation_evolution_flywheel.sql"),
];

/// FAQ DDL, ported from apps/api/src/db/faq-migrations.ts ensureFaqSchema().
/// Unversioned + idempotent (CREATE TABLE IF NOT EXISTS).
const FAQ_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS business_keywords (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  site_id UUID REFERENCES sites(id) ON DELETE CASCADE,
  keyword TEXT NOT NULL,
  category TEXT NOT NULL DEFAULT '产品能力',
  synonyms TEXT[] NOT NULL DEFAULT '{}',
  priority TEXT NOT NULL DEFAULT 'medium' CHECK (priority IN ('high', 'medium', 'low')),
  intent_hint TEXT NOT NULL DEFAULT '',
  hit_count INTEGER NOT NULL DEFAULT 0,
  enabled BOOLEAN NOT NULL DEFAULT TRUE,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_business_keywords_tenant_site ON business_keywords(tenant_id, site_id);
CREATE INDEX IF NOT EXISTS idx_business_keywords_synonyms ON business_keywords USING GIN (synonyms);
CREATE UNIQUE INDEX IF NOT EXISTS uq_business_keywords_tenant_site_kw
  ON business_keywords (tenant_id, COALESCE(site_id, '00000000-0000-0000-0000-000000000000'::uuid), lower(keyword));

CREATE TABLE IF NOT EXISTS faq_documents (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  site_id UUID REFERENCES sites(id) ON DELETE CASCADE,
  slug TEXT NOT NULL,
  question TEXT NOT NULL,
  summary TEXT NOT NULL DEFAULT '',
  answer_md TEXT NOT NULL,
  answer_html TEXT NOT NULL DEFAULT '',
  category TEXT NOT NULL DEFAULT '常见问题',
  keywords TEXT[] NOT NULL DEFAULT '{}',
  keyword_ids UUID[] NOT NULL DEFAULT '{}',
  audience TEXT NOT NULL DEFAULT 'public' CHECK (audience IN ('public', 'authenticated', 'vip')),
  status TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'pending_review', 'published', 'archived')),
  version INTEGER NOT NULL DEFAULT 1,
  confidence NUMERIC(4, 3) NOT NULL DEFAULT 0.85,
  source_conversation_ids UUID[] NOT NULL DEFAULT '{}',
  source_kb_ids UUID[] NOT NULL DEFAULT '{}',
  knowledge_source_id UUID REFERENCES knowledge_sources(id) ON DELETE SET NULL,
  storage_md_url TEXT,
  storage_html_url TEXT,
  question_hit_count INTEGER NOT NULL DEFAULT 1,
  page_views INTEGER NOT NULL DEFAULT 0,
  helpful_yes INTEGER NOT NULL DEFAULT 0,
  helpful_no INTEGER NOT NULL DEFAULT 0,
  embedding vector(1536),
  tsv tsvector GENERATED ALWAYS AS (
    to_tsvector('simple', coalesce(question, '') || ' ' || coalesce(summary, '') || ' ' || coalesce(answer_md, ''))
  ) STORED,
  published_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  UNIQUE (tenant_id, slug)
);
CREATE INDEX IF NOT EXISTS idx_faq_documents_tenant_status ON faq_documents(tenant_id, status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_faq_documents_site_audience ON faq_documents(site_id, audience, status);
CREATE INDEX IF NOT EXISTS idx_faq_documents_keywords ON faq_documents USING GIN (keywords);
CREATE INDEX IF NOT EXISTS idx_faq_documents_tsv ON faq_documents USING GIN (tsv);

CREATE TABLE IF NOT EXISTS faq_revisions (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  faq_id UUID NOT NULL REFERENCES faq_documents(id) ON DELETE CASCADE,
  version INTEGER NOT NULL,
  action TEXT NOT NULL CHECK (action IN ('create', 'ai_enrich', 'manual_edit', 'rollback')),
  trigger_source TEXT NOT NULL DEFAULT 'conversation',
  trigger_conversation_id UUID REFERENCES conversations(id) ON DELETE SET NULL,
  change_summary TEXT NOT NULL DEFAULT '',
  prev_question TEXT,
  prev_answer_md TEXT,
  new_question TEXT NOT NULL,
  new_answer_md TEXT NOT NULL,
  diff_meta_json JSONB NOT NULL DEFAULT '{}'::jsonb,
  status TEXT NOT NULL DEFAULT 'applied' CHECK (status IN ('applied', 'pending_approval', 'rejected')),
  created_by TEXT NOT NULL DEFAULT 'ai-faq-agent',
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_faq_revisions_faq_created ON faq_revisions(faq_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_faq_revisions_tenant_status ON faq_revisions(tenant_id, status, created_at DESC);

CREATE TABLE IF NOT EXISTS faq_generation_jobs (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  trigger_type TEXT NOT NULL CHECK (trigger_type IN ('auto_on_resolve', 'auto_idle_sweep', 'auto_on_lead', 'manual_conversation', 'batch_scan', 'manual_question', 'keyword_gap')),
  conversation_id UUID REFERENCES conversations(id) ON DELETE SET NULL,
  site_id UUID REFERENCES sites(id) ON DELETE SET NULL,
  analyzed_message_count INTEGER NOT NULL DEFAULT 0,
  input_text TEXT NOT NULL DEFAULT '',
  extracted_question TEXT NOT NULL DEFAULT '',
  matched_keywords TEXT[] NOT NULL DEFAULT '{}',
  candidate_faqs_json JSONB NOT NULL DEFAULT '[]'::jsonb,
  decision TEXT NOT NULL CHECK (decision IN ('create', 'update', 'skip')),
  decision_reason TEXT NOT NULL DEFAULT '',
  target_faq_id UUID REFERENCES faq_documents(id) ON DELETE SET NULL,
  revision_id UUID REFERENCES faq_revisions(id) ON DELETE SET NULL,
  confidence NUMERIC(4, 3),
  engine_mode TEXT NOT NULL DEFAULT 'hybrid-rag-deterministic',
  status TEXT NOT NULL DEFAULT 'completed' CHECK (status IN ('completed', 'failed')),
  error_message TEXT,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_faq_jobs_tenant_created ON faq_generation_jobs(tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_faq_jobs_conversation ON faq_generation_jobs(conversation_id, created_at DESC);
"#;

#[derive(Debug, Error)]
pub enum MigrateError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Debug, Default)]
pub struct MigrateReport {
    pub applied: Vec<String>,
    pub message: String,
}

const DEFAULT_SCENES: &[(&str, f64, i32, i32)] = &[
    ("intent_router", 0.1, 512, 8000),
    ("chat_reply", 0.2, 1536, 25000),
    ("agent_copilot", 0.3, 800, 15000),
    ("embedding", 0.0, 512, 15000),
    ("rerank", 0.0, 256, 10000),
    ("auto_analysis", 0.1, 1200, 25000),
    ("faq_generation", 0.3, 2400, 45000),
    ("lead_extraction", 0.1, 1400, 25000),
];

/// Four-step idempotent convergence:
/// 1) init DDL  2) versioned migrations 002..014  3) FAQ DDL  4) default admin/routes/prompts (+ optional demo seed).
pub async fn run_migrate(pool: &PgPool, cfg: &Config) -> Result<MigrateReport, MigrateError> {
    // 1. Base schema / extensions (idempotent).
    {
        let mut conn = pool.acquire().await?;
        sqlx::raw_sql(INIT_SCHEMA_SQL).execute(&mut *conn).await?;
    }

    // 2. Versioned migration chain, latched by schema_migrations.
    let mut conn = pool.acquire().await?;
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )",
    )
    .execute(&mut *conn)
    .await?;

    let existing: Vec<String> = sqlx::query_scalar("SELECT version FROM schema_migrations")
        .fetch_all(&mut *conn)
        .await?;
    let applied_set: HashSet<String> = existing.into_iter().collect();

    let mut applied = Vec::new();
    for (version, name, sql) in MIGRATIONS {
        if applied_set.contains(*version) {
            continue;
        }
        let mut tx = pool.begin().await?;
        sqlx::raw_sql(sql).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO schema_migrations (version, name) VALUES ($1, $2)")
            .bind(version)
            .bind(name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        applied.push((*name).to_string());
    }
    drop(conn);

    // 3. FAQ DDL (idempotent).
    {
        let mut conn = pool.acquire().await?;
        sqlx::raw_sql(FAQ_SCHEMA_SQL).execute(&mut *conn).await?;
    }

    // 4a. Demo seed (SEED_DEMO_DATA=true): runSeed -> seedFaqDefaults.
    // Run before ensure_default_admin_and_routes so that runSeed sees no tenant yet
    // and actually seeds the full demo dataset on a fresh database (the Node boot
    // order inserted the default tenant first, which made runSeed a no-op).
    if cfg.seed_demo_data {
        let report = demo::run_demo_seed(pool).await?;
        tracing::info!(
            demo_seeded = report.demo_seeded,
            faq_seeded = report.faq_seeded,
            "demo seed complete"
        );
    }

    // 4b. Default tenant + admin + scene routes + built-in prompts.
    ensure_default_admin_and_routes(pool, cfg).await?;

    let message = if applied.is_empty() {
        "All database migrations are up to date.".to_string()
    } else {
        format!("Applied {} migration(s): {}", applied.len(), applied.join(", "))
    };
    Ok(MigrateReport { applied, message })
}

async fn ensure_default_admin_and_routes(pool: &PgPool, cfg: &Config) -> Result<(), sqlx::Error> {
    let policy = serde_json::json!({
        "routerModel": "fast-router",
        "reasonerModel": "reasoner",
        "confidenceThreshold": 72,
        "refundCapCny": 500,
        "supervisorEnabled": true,
    });
    sqlx::query(
        "INSERT INTO tenants (id, name, plan, model_policy_json)
         VALUES ($1::uuid, $2, 'enterprise', $3::jsonb)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind(&cfg.tenant_name)
    .bind(policy.to_string())
    .execute(pool)
    .await?;

    let admin_count: i32 =
        sqlx::query_scalar("SELECT COUNT(*)::int FROM admin_users WHERE tenant_id = $1::uuid")
            .bind(DEFAULT_TENANT_ID)
            .fetch_one(pool)
            .await?;
    if admin_count == 0 {
        let username = cfg.admin_init_username.trim().to_lowercase();
        let password_hash = hash_password(&cfg.admin_init_password);
        sqlx::query(
            "INSERT INTO admin_users (tenant_id, username, name, password_hash, role, status)
             VALUES ($1::uuid, $2, $3, $4, 'super_admin', 'active')
             ON CONFLICT (username) DO NOTHING",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(username)
        .bind(&cfg.admin_init_name)
        .bind(password_hash)
        .execute(pool)
        .await?;
    }

    for (scene, temperature, max_tokens, timeout_ms) in DEFAULT_SCENES {
        sqlx::query(
            "INSERT INTO ai_scene_routes (tenant_id, site_id, scene, temperature, max_tokens, timeout_ms, enabled)
             VALUES ($1::uuid, NULL, $2, $3, $4, $5, TRUE)
             ON CONFLICT (tenant_id, COALESCE(site_id, '00000000-0000-0000-0000-000000000000'::uuid), scene)
             DO NOTHING",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(*scene)
        .bind(*temperature)
        .bind(*max_tokens)
        .bind(*timeout_ms)
        .execute(pool)
        .await?;
    }

    let prompt_count: i32 =
        sqlx::query_scalar("SELECT COUNT(*)::int FROM agent_prompts WHERE tenant_id = $1::uuid")
            .bind(DEFAULT_TENANT_ID)
            .fetch_one(pool)
            .await?;
    if prompt_count == 0 {
        for seed in prompts::builtin_prompt_seeds() {
            let variables = seed.variables_json();
            let inserted: Option<uuid::Uuid> = sqlx::query_scalar(
                "INSERT INTO agent_prompts (
                   tenant_id, name, slug, category, description, site_ids,
                   is_default, is_builtin, enabled, version,
                   role_prompt, knowledge_prompt, lead_guide_prompt, guardrail_prompt, output_style_prompt,
                   variables_json, updated_by
                 ) VALUES (
                   $1::uuid, $2, $3, $4, $5, '{}'::uuid[],
                   $6, TRUE, TRUE, 1,
                   $7, $8, $9, $10, $11,
                   $12::jsonb, 'system'
                 )
                 ON CONFLICT (tenant_id, slug) DO NOTHING
                 RETURNING id",
            )
            .bind(DEFAULT_TENANT_ID)
            .bind(seed.name)
            .bind(seed.slug)
            .bind(seed.category)
            .bind(seed.description)
            .bind(seed.is_default)
            .bind(seed.role_prompt)
            .bind(seed.knowledge_prompt)
            .bind(seed.lead_guide_prompt)
            .bind(seed.guardrail_prompt)
            .bind(seed.output_style_prompt)
            .bind(variables.to_string())
            .fetch_optional(pool)
            .await?;

            if let Some(prompt_id) = inserted {
                let snapshot = serde_json::json!({
                    "name": seed.name,
                    "category": seed.category,
                    "description": seed.description,
                    "rolePrompt": seed.role_prompt,
                    "knowledgePrompt": seed.knowledge_prompt,
                    "leadGuidePrompt": seed.lead_guide_prompt,
                    "guardrailPrompt": seed.guardrail_prompt,
                    "outputStylePrompt": seed.output_style_prompt,
                    "variables": variables,
                });
                sqlx::query(
                    "INSERT INTO agent_prompt_revisions (
                       tenant_id, prompt_id, version, change_note, snapshot_json, created_by
                     ) VALUES ($1::uuid, $2, 1, '系统初始化内置模板', $3::jsonb, 'system')",
                )
                .bind(DEFAULT_TENANT_ID)
                .bind(prompt_id)
                .bind(snapshot.to_string())
                .execute(pool)
                .await?;
            }
        }
    }

    Ok(())
}
