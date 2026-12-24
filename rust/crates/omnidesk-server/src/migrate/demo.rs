//! Demo data seeds, ported 1:1 from:
//! - apps/api/src/db/seed.ts            (runSeed)
//! - apps/api/src/db/faq-migrations.ts  (seedFaqDefaults + DEFAULT_FAQ_AUTOMATION_POLICY)
//!
//! Gated by SEED_DEMO_DATA=true (same as apps/api main.ts).
//! The FAQ answer markdown + rendered HTML for the 3 starter FAQs come from
//! `faq_seed_html.json`, generated from the existing TypeScript renderer.

use super::DEFAULT_TENANT_ID;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

fn id(s: &str) -> Uuid {
    Uuid::parse_str(s).expect("valid uuid")
}

const SITE_CORP: &str = "22222222-2222-4222-8222-222222222201";
const SITE_SAAS: &str = "22222222-2222-4222-8222-222222222202";
const SITE_DOCS: &str = "22222222-2222-4222-8222-222222222203";
const SITE_SHOP: &str = "22222222-2222-4222-8222-222222222204";

const VISITOR_1: &str = "33333333-3333-4333-8333-333333333301";
const VISITOR_2: &str = "33333333-3333-4333-8333-333333333302";
const VISITOR_3: &str = "33333333-3333-4333-8333-333333333303";
const VISITOR_4: &str = "33333333-3333-4333-8333-333333333304";
const VISITOR_5: &str = "33333333-3333-4333-8333-333333333305";

const CONV_1: &str = "44444444-4444-4444-8444-444444444401";
const CONV_2: &str = "44444444-4444-4444-8444-444444444402";
const CONV_3: &str = "44444444-4444-4444-8444-444444444403";
const CONV_4: &str = "44444444-4444-4444-8444-444444444404";
const CONV_5: &str = "44444444-4444-4444-8444-444444444405";

const CONNECTOR_1: &str = "55555555-5555-4555-8555-555555555501";
const CONNECTOR_2: &str = "55555555-5555-4555-8555-555555555502";
const CONNECTOR_3: &str = "55555555-5555-4555-8555-555555555503";
const CONNECTOR_4: &str = "55555555-5555-4555-8555-555555555504";
const CONNECTOR_5: &str = "55555555-5555-4555-8555-555555555505";

const PROC_1: &str = "66666666-6666-4666-8666-666666666601";
const PROC_2: &str = "66666666-6666-4666-8666-666666666602";
const PROC_3: &str = "66666666-6666-4666-8666-666666666603";
const PROC_4: &str = "66666666-6666-4666-8666-666666666604";

const KB_1: &str = "77777777-7777-4777-8777-777777777701";
const KB_2: &str = "77777777-7777-4777-8777-777777777702";
const KB_3: &str = "77777777-7777-4777-8777-777777777703";
const KB_4: &str = "77777777-7777-4777-8777-777777777704";
const KB_5: &str = "77777777-7777-4777-8777-777777777705";

#[derive(Debug)]
pub struct DemoSeedReport {
    pub demo_seeded: bool,
    pub faq_seeded: bool,
}

/// Called when SEED_DEMO_DATA=true. Order: run_seed (skips if tenant exists) -> seed_faq_defaults.
/// In the Rust bootstrap, this is invoked *before* default admin/routes so that the demo
/// tenant/dataset actually lands on a fresh database (see migrate::run_migrate).
pub async fn run_demo_seed(pool: &PgPool) -> Result<DemoSeedReport, sqlx::Error> {
    let demo_seeded = run_seed(pool).await?;
    let faq_seeded = seed_faq_defaults(pool).await?;
    Ok(DemoSeedReport {
        demo_seeded,
        faq_seeded,
    })
}

async fn run_seed(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let cnt: i32 = sqlx::query_scalar("SELECT COUNT(*)::int FROM tenants WHERE id = $1::uuid")
        .bind(DEFAULT_TENANT_ID)
        .fetch_one(pool)
        .await?;
    if cnt > 0 {
        tracing::info!("Default tenant already exists, skipped seed.");
        return Ok(false);
    }

    let tenant_policy = json!({
        "routerModel": "gemini-2.5-flash / qwen-turbo (Router <300ms)",
        "reasonerModel": "claude-3.7-sonnet / gpt-4.1 (Reasoner)",
        "confidenceThreshold": 72,
        "refundCapCny": 500,
        "supervisorEnabled": true,
    });
    sqlx::query(
        "INSERT INTO tenants (id, name, plan, model_policy_json)
         VALUES ($1::uuid, $2, $3, $4::jsonb)",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind("客服系统 · AIChat 旗舰工作空间")
    .bind("enterprise")
    .bind(tenant_policy.to_string())
    .execute(pool)
    .await?;

    // ---- 4 sites ----
    let sites: Vec<(&str, &str, &str, Vec<&str>, &str, serde_json::Value, serde_json::Value)> = vec![
        (
            SITE_CORP,
            "sk_live_corp_9f2a",
            "企业官网",
            vec!["www.liekan.ai", "liekan.ai", "*.liekan.ai", "127.0.0.1:8788"],
            "whsec_corp_7a91e4f02b8d3c",
            json!({
                "shortName": "官网",
                "themeColor": "#0F62FE",
                "position": "right",
                "brandTitle": "智能顾问",
                "welcome": "您好，我是AI 顾问。可以直接询问产品能力、版本报价或预约演示。",
                "quickPrompts": ["企业版与专业版区别？", "支持私有化部署吗？", "预约产品演示"],
                "spaTracking": true,
                "hmacEnabled": false,
                "kbScope": "公开产品与报价库",
                "hostStyle": "corp",
                "routes": [
                    { "path": "/", "title": "首页 · GEO 智能增长平台" },
                    { "path": "/pricing", "title": "版本与报价 · " },
                    { "path": "/cases", "title": "客户案例 · " }
                ]
            }),
            json!([
                { "id": "pr1", "path": "/pricing", "dwellSec": 25, "message": "对比版本有疑问？我可以按您的团队规模帮您测算方案。", "enabled": true },
                { "id": "pr2", "path": "/cases", "dwellSec": 40, "message": "需要同行业的完整落地案例资料包吗？", "enabled": true }
            ]),
        ),
        (
            SITE_SAAS,
            "sk_live_saas_4c8b",
            "SaaS 客户工作台",
            vec!["app.liekan.ai", "staging-app.liekan.ai", "127.0.0.1:8788"],
            "whsec_saas_3d88c219a0fe71",
            json!({
                "shortName": "控制台",
                "themeColor": "#0F62FE",
                "position": "right",
                "brandTitle": "工作台专属助手",
                "welcome": "已识别您的工作空间身份，支持排查任务状态、查询账单额度或直接提交工单。",
                "quickPrompts": ["为什么12月账单多扣了1280元？", "查看本月 Token 消耗", "申请增值税专票"],
                "spaTracking": true,
                "hmacEnabled": true,
                "kbScope": "全量产品手册 + 账务 SOP",
                "hostStyle": "saas",
                "routes": [
                    { "path": "/dashboard", "title": "数据总览 · SaaS 控制台" },
                    { "path": "/billing", "title": "套餐与账单 · SaaS 控制台" },
                    { "path": "/tasks/4092", "title": "采集任务详情 #4092" }
                ]
            }),
            json!([
                { "id": "pr3", "path": "/billing", "dwellSec": 15, "message": "查看账单或开票遇到问题？我可以直接帮您核对明细。", "enabled": true }
            ]),
        ),
        (
            SITE_DOCS,
            "sk_live_docs_7e1d",
            "开发者文档中心",
            vec!["docs.liekan.ai", "localhost:3000", "127.0.0.1:8788"],
            "whsec_docs_991a0be4c512f8",
            json!({
                "shortName": "文档站",
                "themeColor": "#0E9F6E",
                "position": "right",
                "brandTitle": "API 技术助手",
                "welcome": "欢迎查阅开发者文档，支持粘贴报错码、查询 Webhook 验签或生成 SDK 调用代码。",
                "quickPrompts": ["HMAC 验签如何计算？", "错误码 429 限流说明", "React 接入 SPA 路由监听"],
                "spaTracking": true,
                "hmacEnabled": false,
                "kbScope": "API 文档 + SDK 指南",
                "hostStyle": "docs",
                "routes": [
                    { "path": "/sdk/quickstart", "title": "Widget SDK 快速接入" },
                    { "path": "/api/hmac", "title": "HMAC-SHA256 身份验签" },
                    { "path": "/api/errors", "title": "错误码与限流规范" }
                ]
            }),
            json!([
                { "id": "pr4", "path": "/api/errors", "dwellSec": 20, "message": "遇到接口报错？直接粘贴 Request ID 或错误码即可定位原因。", "enabled": true }
            ]),
        ),
        (
            SITE_SHOP,
            "sk_live_shop_2b5f",
            "严选课程商城",
            vec!["shop.haoke.cn", "m.haoke.cn", "127.0.0.1:8788"],
            "whsec_shop_5c11f9a82e0b44",
            json!({
                "shortName": "商城",
                "themeColor": "#EA580C",
                "position": "right",
                "brandTitle": "课程顾问小助手",
                "welcome": "您好！我可以帮您查询订单物流、课程有效期、退换政策或转接专属班主任。",
                "quickPrompts": ["查询订单 ORD-20261204", "七天无理由退款规则", "转人工班主任"],
                "spaTracking": true,
                "hmacEnabled": true,
                "kbScope": "课程商品库 + 订单售后 SOP",
                "hostStyle": "shop",
                "routes": [
                    { "path": "/course/geo-pro", "title": "GEO 实战训练营 · 商品页" },
                    { "path": "/orders", "title": "我的订单 · 严选商城" },
                    { "path": "/checkout", "title": "确认订单 · 收银台" }
                ]
            }),
            json!([
                { "id": "pr5", "path": "/checkout", "dwellSec": 30, "message": "结算遇到优惠券或支付疑问？随时告诉我。", "enabled": true }
            ]),
        ),
    ];

    for (site_id, site_key, name, domains, hmac_secret, theme, proactive) in sites {
        let domains: Vec<String> = domains.into_iter().map(|s| s.to_string()).collect();
        sqlx::query(
            "INSERT INTO sites (id, tenant_id, site_key, name, allowed_domains, hmac_secret_enc, theme_json, proactive_rules_json, status)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, $8::jsonb, 'active')",
        )
        .bind(id(site_id))
        .bind(DEFAULT_TENANT_ID)
        .bind(site_key)
        .bind(name)
        .bind(&domains)
        .bind(hmac_secret)
        .bind(theme.to_string())
        .bind(proactive.to_string())
        .execute(pool)
        .await?;
    }

    // ---- 5 visitors ----
    let visitors: Vec<(&str, &str, Option<&str>, bool, &str, &str, serde_json::Value, &str)> = vec![
        (VISITOR_1, SITE_SAAS, Some("usr_xinglan_01"), true, "林致远", "lin.zy@xinglan.io", json!({"plan":"企业版 · 32 席位","dwellTime":"04分18秒"}), "https://app.liekan.ai/billing"),
        (VISITOR_2, SITE_SHOP, Some("stu_zhou_882"), true, "周婉清", "zhou.wq@haoke-demo.example", json!({"plan":"VIP 学员","dwellTime":"02分05秒"}), "https://shop.haoke.cn/orders"),
        (VISITOR_3, SITE_DOCS, None, false, "访客 #8492 (上海)", "未登录访客", json!({"plan":"匿名开发者","dwellTime":"06分41秒"}), "https://docs.liekan.ai/api/hmac"),
        (VISITOR_4, SITE_CORP, None, false, "沈明哲", "shen@hengshida.example", json!({"plan":"潜客 · 官网留资","dwellTime":"05分12秒"}), "https://www.liekan.ai/pricing"),
        (VISITOR_5, SITE_SAAS, Some("usr_yuntu_09"), true, "赵子涵", "zhao@yuntu.ai", json!({"plan":"专业版 · 8 席位","dwellTime":"01分30秒"}), "https://app.liekan.ai/tasks/4092"),
    ];
    for (vid, site_id, ext, hmac, name, email, attrs, url) in visitors {
        sqlx::query(
            "INSERT INTO visitors (id, tenant_id, site_id, external_user_id, hmac_verified, name, email, attributes_json, last_page_url)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5, $6, $7, $8::jsonb, $9)",
        )
        .bind(id(vid))
        .bind(DEFAULT_TENANT_ID)
        .bind(id(site_id))
        .bind(ext)
        .bind(hmac)
        .bind(name)
        .bind(email)
        .bind(attrs.to_string())
        .bind(url)
        .execute(pool)
        .await?;
    }

    // ---- 5 conversations + messages ----
    struct SeedMsg {
        sender: &'static str,
        content: &'static str,
        citations: serde_json::Value,
        tools: serde_json::Value,
        conf: Option<f64>,
    }
    struct SeedConv {
        id: &'static str,
        site_id: &'static str,
        visitor_id: &'static str,
        status: &'static str,
        assignee: Option<&'static str>,
        conf: f64,
        sentiment: &'static str,
        summary: &'static str,
        resolved_by: Option<&'static str>,
        messages: Vec<SeedMsg>,
    }

    let msg = |sender: &'static str, content: &'static str| SeedMsg {
        sender,
        content,
        citations: json!([]),
        tools: json!([]),
        conf: None,
    };

    let convs: Vec<SeedConv> = vec![
        SeedConv {
            id: CONV_1,
            site_id: SITE_SAAS,
            visitor_id: VISITOR_1,
            status: "handoff_pending",
            assignee: None,
            conf: 0.58,
            sentiment: "焦虑",
            summary: "客户核对 12 月账单发现多出 1,280 元超额调用费，要求核查 API Key 明细并申请部分减免（超出 AI 500 元自动审批上限，触发强制转人工）。",
            resolved_by: None,
            messages: vec![
                msg("visitor", "为什么我们 12 月账单突然多扣了 1,280 元？平时套餐都够用的。"),
                SeedMsg {
                    sender: "ai",
                    content: "已为您查询工作空间「星澜科技」12 月账单明细：超出部分为 1,280 元，主要集中在 12 月 2 日 14:00-16:00，由密钥 sk_test_88a1 发起 42,600 次接口请求触发按量超额计费。",
                    citations: json!([{"title": "《SaaS 账单计费与超额核算 SOP》", "score": 0.93}]),
                    tools: json!([{
                        "name": "billing_get_overage_detail",
                        "args": "workspace_id='ws_xinglan_01', month='2026-12'",
                        "result": "overage_cny=1280, peak_date='2026-12-02', key='sk_test_88a1', calls=42600",
                        "status": "ok"
                    }]),
                    conf: Some(0.91),
                },
                msg("visitor", "那是新同事写循环测试忘记加限流了，能不能帮我们把这笔超额费用减免或者退回账户余额？"),
                msg("system", "命中护栏规则「账单减免金额 > 500 元需人工审批」· 已携带上下文转入人工待接管队列"),
            ],
        },
        SeedConv {
            id: CONV_2,
            site_id: SITE_SHOP,
            visitor_id: VISITOR_2,
            status: "ai_active",
            assignee: None,
            conf: 0.95,
            sentiment: "平和",
            summary: "VIP 学员查询订单 ORD-20261204 配套纸质教材物流进度，AI 已调用订单连接器返回顺丰单号并解答电子版领取路径。",
            resolved_by: Some("ai"),
            messages: vec![
                msg("visitor", "帮我查一下订单 ORD-20261204 的纸质教材发货了吗？"),
                SeedMsg {
                    sender: "ai",
                    content: "订单 ORD-20261204 配套教材已发出，目前状态为「运输中」：\n• 承运商：顺丰速运\n• 运单号：SF1029485712\n• 预计送达：明日 14:00 前\n\n同时您现在就可以在「我的课程 -> 资料下载」中先行查阅电子版讲义。",
                    citations: json!([{"title": "《严选课程发货、签收与七天退款规则》", "score": 0.92}]),
                    tools: json!([{
                        "name": "order_query_logistics",
                        "args": "order_id='ORD-20261204'",
                        "result": "status='运输中', carrier='顺丰速运', tracking='SF1029485712', eta='明日 14:00前'",
                        "status": "ok"
                    }]),
                    conf: Some(0.95),
                },
            ],
        },
        SeedConv {
            id: CONV_3,
            site_id: SITE_DOCS,
            visitor_id: VISITOR_3,
            status: "ai_active",
            assignee: None,
            conf: 0.93,
            sentiment: "正向",
            summary: "开发者咨询 React / Next.js 单页应用接入客服 Widget 时如何同步路由变化与计算 HMAC 签名。",
            resolved_by: Some("ai"),
            messages: vec![
                msg("visitor", "我们前端是 Next.js App Router，接入你们的 Widget 后切路由时上下文会自动更新吗？"),
                SeedMsg {
                    sender: "ai",
                    content: "支持自动更新。在站点配置开启「SPA 路由自动监听」后，loader.js 会自动监听 History pushState 与 popstate 事件并同步最新 URL 与标题。\n\n若需额外传递业务属性（如当前项目 ID），可在路由切换后调用：\nwindow.OmniDesk?.setContext({ pageType: 'project', projectId: 'pj_01' });",
                    citations: json!([{"title": "《Widget SDK 跨域白名单与 SPA 路由指南》", "score": 0.96}]),
                    tools: json!([]),
                    conf: Some(0.93),
                },
            ],
        },
        SeedConv {
            id: CONV_4,
            site_id: SITE_CORP,
            visitor_id: VISITOR_4,
            status: "handoff_pending",
            assignee: None,
            conf: 0.82,
            sentiment: "高意向",
            summary: "来自官网报价页的企业客户（约 120 人团队），询问私有化部署及多品牌独立域名白标报价，已留下手机号请求商务对接。",
            resolved_by: None,
            messages: vec![
                msg("visitor", "我们集团旗下有 6 个不同品牌的独立官网，需要统一用一个后台管理 AI 客服，同时要求私有化部署，怎么收费？"),
                SeedMsg {
                    sender: "ai",
                    content: "客服系统（AIChat）原生支持单后台管理多品牌多站点：6 个品牌官网可分别配置独立白标外观、独立域名白名单与隔离知识库，同时汇总到统一坐席工作台。\n\n私有化部署按节点授权与年度维保计费，支持 Docker / Kubernetes 交付并对接贵司内部模型网关。方便留一下您的称呼与联系方式吗？我立即为您转接企业方案顾问。",
                    citations: json!([{"title": "《产品版本与企业私有化报价白皮书》", "score": 0.94}]),
                    tools: json!([]),
                    conf: Some(0.89),
                },
                msg("visitor", "我姓沈，手机号 138-0013-8820，今天上午方便电话。"),
                msg("system", "识别到高意向商机线索 · 已自动同步 CRM 并推送至商务坐席队列"),
            ],
        },
        SeedConv {
            id: CONV_5,
            site_id: SITE_SAAS,
            visitor_id: VISITOR_5,
            status: "human_active",
            assignee: Some("陈默 · 客服主管"),
            conf: 0.74,
            sentiment: "平和",
            summary: "客户咨询批量导入 200 篇 PDF 文档的最佳目录组织方式，当前由值班坐席陈默跟进。",
            resolved_by: None,
            messages: vec![
                msg("visitor", "我们有 200 份产品 PDF，想分给不同子网站使用，建议怎么上传？"),
                msg("agent", "赵老师您好，我是值班顾问陈默。建议按品牌站点建立对应知识源标签，在导入时勾选「生效站点范围」，检索层会自动按 site_id 做前置权限过滤，互不串库。"),
            ],
        },
    ];

    for c in &convs {
        sqlx::query(
            "INSERT INTO conversations (id, tenant_id, site_id, visitor_id, status, assignee_agent_id, ai_confidence_avg, sentiment, summary, resolved_by)
             VALUES ($1::uuid, $2::uuid, $3::uuid, $4::uuid, $5, $6, $7::numeric, $8, $9, $10)",
        )
        .bind(id(c.id))
        .bind(DEFAULT_TENANT_ID)
        .bind(id(c.site_id))
        .bind(id(c.visitor_id))
        .bind(c.status)
        .bind(c.assignee)
        .bind(c.conf)
        .bind(c.sentiment)
        .bind(c.summary)
        .bind(c.resolved_by)
        .execute(pool)
        .await?;

        for (i, m) in c.messages.iter().enumerate() {
            let offset = ((c.messages.len() - i) * 2) as i32;
            sqlx::query(
                "INSERT INTO messages (conversation_id, sender_type, content, citations_json, tool_calls_json, confidence, created_at)
                 VALUES ($1::uuid, $2, $3, $4::jsonb, $5::jsonb, $6, NOW() - ($7::int * INTERVAL '2 minutes'))",
            )
            .bind(id(c.id))
            .bind(m.sender)
            .bind(m.content)
            .bind(m.citations.to_string())
            .bind(m.tools.to_string())
            .bind(m.conf)
            .bind(offset)
            .execute(pool)
            .await?;
        }
    }

    // ---- 5 connectors ----
    let connectors: Vec<(&str, &str, &str, &str, &str, serde_json::Value)> = vec![
        (CONNECTOR_1, "rest", "billing_get_overage_detail", "https://internal.liekan.ai/v2/billing/overage", "Bearer + mTLS", json!({"latencyMs":84,"callsToday":128,"health":"healthy","description":"查询工作空间月度超额计费明细与峰值 API Key"})),
        (CONNECTOR_2, "mcp", "order_query_logistics", "mcp://orders.haoke.internal/logistics", "MCP Token", json!({"latencyMs":112,"callsToday":264,"health":"healthy","description":"查询课程教材订单物流承运商、单号与预计送达时间"})),
        (CONNECTOR_3, "rest", "crm_push_lead", "https://crm.liekan.ai/api/leads/intake", "HMAC-SHA256", json!({"latencyMs":95,"callsToday":47,"health":"healthy","description":"官网高意向留资商机自动同步 CRM 客户库"})),
        (CONNECTOR_4, "mcp", "feishu_notify_sales", "mcp://feishu.internal/card-bot", "App Token", json!({"latencyMs":140,"callsToday":31,"health":"healthy","description":"推送交互卡片至飞书销售/值班支持群"})),
        (CONNECTOR_5, "rest", "gateway_trace_lookup", "https://obs.liekan.ai/v1/traces/safe", "API Key", json!({"latencyMs":210,"callsToday":89,"health":"degraded","description":"根据 Request-ID 查询脱敏后的网关报错链路日志"})),
    ];
    for (cid, typ, name, endpoint, auth, schema) in connectors {
        sqlx::query(
            "INSERT INTO connectors (id, tenant_id, type, name, endpoint, auth_config_enc, schema_json, timeout_ms, enabled)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7::jsonb, 10000, TRUE)",
        )
        .bind(id(cid))
        .bind(DEFAULT_TENANT_ID)
        .bind(typ)
        .bind(name)
        .bind(endpoint)
        .bind(auth)
        .bind(schema.to_string())
        .execute(pool)
        .await?;
    }

    // ---- 4 procedures ----
    let procedures: Vec<(&str, &str, Vec<&str>, bool, &str, &str, Vec<&str>, serde_json::Value)> = vec![
        (
            PROC_1,
            "账单异常核查与额度减免",
            vec![SITE_SAAS],
            true,
            "当已认证客户询问账单扣费异常、超额调用或申请减免退款时触发",
            "1. 校验用户 HMAC 认证状态；未认证时引导刷新登录态。\n2. 调用 billing_get_overage_detail 获取超额峰值日期与对应 API Key。\n3. 向用户清晰展示日期、调用次数与计费规则出处。\n4. 若用户申请减免且金额 > 500 元，立即输出转人工摘要并切换至待接管队列。",
            vec![CONNECTOR_1],
            json!({"summary":"减免金额 <= 500 元可自动受理；超出 500 元强制挂起并转人工审批","hitCount":84,"toolNames":["billing_get_overage_detail","ticket_create_finance"]}),
        ),
        (
            PROC_2,
            "订单物流查询与售后引导",
            vec![SITE_SHOP],
            true,
            "当学员查询订单状态、物流单号、纸质教材进度或退换政策时触发",
            "1. 从上下文或对话中提取订单号（ORD- 开头）。\n2. 调用 order_query_logistics 获取实时物流节点与预计送达时间。\n3. 同步提示电子讲义获取路径；若物流异常停滞超 48 小时，自动创建售后工单。",
            vec![CONNECTOR_2],
            json!({"summary":"禁止口头承诺超出 7 天无理由期限的退款，需核对开课观看进度","hitCount":162,"toolNames":["order_query_logistics"]}),
        ),
        (
            PROC_3,
            "官网高意向留资与预约演示",
            vec![SITE_CORP],
            false,
            "当访客询问私有化部署、定制报价、多站点企业版或明确要求联系销售时触发",
            "1. 结合《企业版与私有化方案》直接回答核心架构与计费维度。\n2. 友好询问客户称呼、手机号及预计接入站点数量。\n3. 获取信息后调用 crm_push_lead 建档，并触发人工商务接管。",
            vec![CONNECTOR_3, CONNECTOR_4],
            json!({"summary":"收集联系方式后必须同步飞书商机群，并在 15 分钟内分配人工商务","hitCount":97,"toolNames":["crm_push_lead","feishu_notify_sales"]}),
        ),
        (
            PROC_4,
            "API 报错码诊断与排障",
            vec![SITE_DOCS, SITE_SAAS],
            false,
            "当开发者粘贴 HTTP 状态码（401/403/429/500）、HMAC 验签失败或 SDK 跨域报错时触发",
            "1. 识别错误码类型，检索《API 错误码规范》给出直接排查步骤。\n2. 若包含 Request-ID，调用 gateway_trace_lookup 查询脱敏网关日志。\n3. 提供对应语言（Node.js / Python）的可运行最小代码示例。",
            vec![CONNECTOR_5],
            json!({"summary":"严禁在回复中输出完整密钥或未脱敏的内部服务地址","hitCount":215,"toolNames":["gateway_trace_lookup"]}),
        ),
    ];
    for (pid, name, site_ids, require_auth, trigger, steps, tool_ids, guardrails) in procedures {
        let site_uuids: Vec<Uuid> = site_ids.iter().map(|s| id(s)).collect();
        let tool_uuids: Vec<Uuid> = tool_ids.iter().map(|s| id(s)).collect();
        sqlx::query(
            "INSERT INTO procedures (id, tenant_id, name, site_ids, require_auth, trigger_desc, steps_md, tool_ids, guardrails_json, enabled)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8, $9::jsonb, TRUE)",
        )
        .bind(id(pid))
        .bind(DEFAULT_TENANT_ID)
        .bind(name)
        .bind(&site_uuids)
        .bind(require_auth)
        .bind(trigger)
        .bind(steps)
        .bind(&tool_uuids)
        .bind(guardrails.to_string())
        .execute(pool)
        .await?;
    }

    // ---- 5 knowledge sources + chunks ----
    struct SeedKb {
        id: &'static str,
        typ: &'static str,
        title: &'static str,
        url: &'static str,
        site_ids: Vec<&'static str>,
        audience: &'static str,
        chunks: Vec<&'static str>,
    }
    let kbs: Vec<SeedKb> = vec![
        SeedKb {
            id: KB_1, typ: "file", title: "产品版本与企业私有化报价白皮书", url: "local://docs/enterprise-pricing-whitepaper.pdf",
            site_ids: vec![SITE_CORP, SITE_SAAS], audience: "public",
            chunks: vec![
                "客服系统（AIChat）企业版与专业版核心区别：专业版面向单品牌最多 3 个站点、支持标准 Hybrid RAG 与人工接管；企业版支持无限多品牌多站点白标管理、独立域名白名单、HMAC-SHA256 身份防伪造、AOP 业务流程与 MCP 外部工具连接器。",
                "私有化部署方案支持 Docker Compose 与 Kubernetes 集群交付，支持对接客户内网大模型网关（OpenAI 兼容 / DeepSeek / Qwen / vLLM / Ollama），按节点授权与年度维保计费，数据 100% 留存企业自有基础设施。",
                "单租户支持绑定任意数量独立域名站点。各站点通过独立 siteKey 拉取品牌主色、气泡位置、主动触发规则与域名白名单，并在检索层按 site_id 执行强隔离过滤。",
            ],
        },
        SeedKb {
            id: KB_2, typ: "sitemap", title: "https://docs.liekan.ai/sitemap.xml", url: "https://docs.liekan.ai/sitemap.xml",
            site_ids: vec![SITE_DOCS, SITE_SAAS], audience: "public",
            chunks: vec![
                "HMAC-SHA256 身份验签规范：宿主服务端使用站点密钥 hmac_secret 计算 HMAC-SHA256(user.id + \":\" + timestamp) 的十六进制摘要，并在前端通过 window.OmniDeskSettings.user 传入。服务端强制校验 5 分钟防重放窗口。",
                "HTTP 429 限流错误码说明：系统基于 Redis 对 site_id + visitor_id + IP 执行滑动窗口频控，默认单访客每分钟上限 30 次对话请求。遇到 429 时请指数退避重试或联系管理员调高站点配额。",
            ],
        },
        SeedKb {
            id: KB_3, typ: "api", title: "SaaS 账单计费、超额核算与开票 SOP", url: "feishu://wiki/billing-sop-2026",
            site_ids: vec![SITE_SAAS], audience: "authenticated",
            chunks: vec![
                "企业版套餐包含月度基础额度；单月超额调用按阶梯单价自动计费。如因测试脚本误循环导致首次超额，金额在 500 元以内由 AI 受理登记，超出 500 元需转人工财务审核并出具减免审批单。",
                "增值税专用发票申请路径：在 SaaS 控制台进入「套餐与账单 -> 发票管理」，填写抬头、税号与开户行信息，系统 T+1 个工作日内开具电子专票并推送至预留邮箱。",
            ],
        },
        SeedKb {
            id: KB_4, typ: "faq", title: "严选课程发货、签收与七天退款规则", url: "faq://haoke/orders-refund",
            site_ids: vec![SITE_SHOP], audience: "public",
            chunks: vec![
                "严选训练营纸质教材在下单后 24 小时内由顺丰速运发出，学员可通过订单号（ORD- 开头）在右下角智能客服中实时查询运单进度与预计送达时间，电子讲义可在「我的课程 -> 资料下载」同步领取。",
                "七天无理由退款规则：购课后 7 日内且视频课程观看进度低于 15%、配套纸质教材未拆封的情况下，支持全额极速退款；超过 7 天或已深度解锁实战源码包的订单需转接专属班主任核实处理。",
            ],
        },
        SeedKb {
            id: KB_5, typ: "file", title: "Widget SDK 跨域白名单与 SPA 路由指南", url: "local://docs/widget-sdk-spa-guide.md",
            site_ids: vec![SITE_DOCS], audience: "public",
            chunks: vec![
                "loader.js 默认开启 History API 劫持监听，自动追踪 React / Vue / Next.js 的 pushState、replaceState 与 popstate 路由变更，并将最新 URL、页面标题及停留时长通过 postMessage 同步至对话引擎。",
                "跨域白名单配置指南：在「多站点接入」为站点配置 allowed_domains（支持 *.domain.com 泛域名与 localhost 调试地址），网关会自动返回对应的 CORS 与 Content-Security-Policy frame-ancestors 响应头。",
            ],
        },
    ];
    for kb in &kbs {
        let site_uuids: Vec<Uuid> = kb.site_ids.iter().map(|s| id(s)).collect();
        sqlx::query(
            "INSERT INTO knowledge_sources (id, tenant_id, type, title, source_url, site_ids, audience, sync_status, chunk_count)
             VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, 'synced', $8)",
        )
        .bind(id(kb.id))
        .bind(DEFAULT_TENANT_ID)
        .bind(kb.typ)
        .bind(kb.title)
        .bind(kb.url)
        .bind(&site_uuids)
        .bind(kb.audience)
        .bind(kb.chunks.len() as i32)
        .execute(pool)
        .await?;

        for (i, chunk) in kb.chunks.iter().enumerate() {
            let metadata = json!({ "chunkIndex": (i + 1) as i32, "sourceTitle": kb.title });
            sqlx::query(
                "INSERT INTO knowledge_chunks (tenant_id, source_id, site_ids, audience, content, metadata_json)
                 VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6::jsonb)",
            )
            .bind(DEFAULT_TENANT_ID)
            .bind(id(kb.id))
            .bind(&site_uuids)
            .bind(kb.audience)
            .bind(*chunk)
            .bind(metadata.to_string())
            .execute(pool)
            .await?;
        }
    }

    // ---- 3 qa evaluations ----
    sqlx::query(
        "INSERT INTO qa_evaluations (tenant_id, conversation_id, accuracy_score, tone_score, resolved, knowledge_gap_topic)
         VALUES
         ($1::uuid, $2::uuid, 95.0, 96.5, TRUE, NULL),
         ($1::uuid, $3::uuid, 93.0, 94.0, TRUE, NULL),
         ($1::uuid, $4::uuid, 88.5, 91.0, FALSE, '大额超额账单自助减免审批流')",
    )
    .bind(DEFAULT_TENANT_ID)
    .bind(id(CONV_2))
    .bind(id(CONV_3))
    .bind(id(CONV_1))
    .execute(pool)
    .await?;

    tracing::info!("Seeded AIChat (客服系统) default dataset successfully.");
    Ok(true)
}

#[derive(Debug, Deserialize)]
struct SeedFaqAnswer {
    slug: String,
    #[serde(rename = "answerMd")]
    answer_md: String,
    #[serde(rename = "answerHtml")]
    answer_html: String,
}

const FAQ_ANSWERS_JSON: &str = include_str!("faq_seed_html.json");

fn seed_faq_answers() -> HashMap<String, (String, String)> {
    let parsed: Vec<SeedFaqAnswer> =
        serde_json::from_str(FAQ_ANSWERS_JSON).expect("valid faq_seed_html.json");
    parsed
        .into_iter()
        .map(|a| (a.slug, (a.answer_md, a.answer_html)))
        .collect()
}

async fn seed_faq_defaults(pool: &PgPool) -> Result<bool, sqlx::Error> {
    let cnt: i32 = sqlx::query_scalar(
        "SELECT COUNT(*)::int FROM business_keywords WHERE tenant_id = $1::uuid",
    )
    .bind(DEFAULT_TENANT_ID)
    .fetch_one(pool)
    .await?;
    if cnt > 0 {
        tracing::info!("FAQ & business keywords already initialized.");
        return Ok(false);
    }

    let faq_policy = json!({
        "autoTriggerOnResolve": true,
        "autoPublishEnabled": true,
        "autoPublishConfidence": 0.85,
        "requireReviewForUpdates": false,
        "duplicateSimilarityThreshold": 0.56,
        "syncToKnowledgeBase": true,
    });
    sqlx::query(
        "UPDATE tenants
         SET model_policy_json = jsonb_set(
           COALESCE(model_policy_json, '{}'::jsonb),
           '{faqAutomation}',
           COALESCE(model_policy_json->'faqAutomation', $1::jsonb),
           true
         )
         WHERE id = $2::uuid",
    )
    .bind(faq_policy.to_string())
    .bind(DEFAULT_TENANT_ID)
    .execute(pool)
    .await?;

    // Resolve existing sites so foreign keys never fail even on customized DBs.
    let site_rows: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM sites WHERE tenant_id = $1::uuid")
        .bind(DEFAULT_TENANT_ID)
        .fetch_all(pool)
        .await?;
    let valid_sites: HashSet<Uuid> = site_rows.into_iter().collect();
    let safe_site = |raw: Option<&str>| -> Option<Uuid> {
        raw.map(id).filter(|u| valid_sites.contains(u))
    };

    // ---- 16 business keywords ----
    struct SeedKeyword {
        site_id: Option<&'static str>,
        keyword: &'static str,
        category: &'static str,
        synonyms: Vec<&'static str>,
        priority: &'static str,
        intent_hint: &'static str,
        hit_count: i32,
    }
    let keywords: Vec<SeedKeyword> = vec![
        SeedKeyword { site_id: Some(SITE_CORP), keyword: "私有化部署", category: "转化核心词", synonyms: vec!["本地部署","独立部署","内网部署","Kubernetes部署","Docker交付"], priority: "high", intent_hint: "强调支持 Docker Compose / Kubernetes 交付、对接内网大模型网关、数据 100% 留存客户自有环境，按节点授权与年度维保计费。", hit_count: 18 },
        SeedKeyword { site_id: Some(SITE_CORP), keyword: "多站点白标管理", category: "产品能力", synonyms: vec!["多品牌官网","独立域名白标","单后台管理多网站","品牌主题定制"], priority: "high", intent_hint: "说明单租户可管理无限多品牌站点，各自拥有独立 siteKey、外观、域名白名单与隔离知识库，统一汇入坐席工作台。", hit_count: 14 },
        SeedKeyword { site_id: Some(SITE_CORP), keyword: "企业版与专业版区别", category: "价格方案", synonyms: vec!["版本对比","报价方案","怎么收费","套餐区别"], priority: "high", intent_hint: "清晰对比专业版（最多3站点/标准RAG）与企业版（无限站点/白标/HMAC/AOP/MCP连接器）差异。", hit_count: 11 },
        SeedKeyword { site_id: Some(SITE_CORP), keyword: "预约产品演示", category: "转化核心词", synonyms: vec!["联系销售","架构师对接","试用申请","定制方案"], priority: "medium", intent_hint: "引导说明支持 15 分钟内方案架构师响应，可按团队规模与站点数定制落地评估。", hit_count: 7 },
        SeedKeyword { site_id: Some(SITE_SAAS), keyword: "账单超额计费", category: "售后政策", synonyms: vec!["多扣费","超额调用","额度减免","账单异常","按量超额"], priority: "high", intent_hint: "说明超额按阶梯单价计费；首次脚本误触发 <=500 元可自助登记核销，>500 元转人工财务审批。", hit_count: 16 },
        SeedKeyword { site_id: Some(SITE_SAAS), keyword: "增值税专用发票", category: "售后政策", synonyms: vec!["开专票","申请发票","电子发票","发票管理"], priority: "medium", intent_hint: "明确操作路径：套餐与账单 -> 发票管理，T+1 个工作日开具电子专票发送至预留邮箱。", hit_count: 9 },
        SeedKeyword { site_id: Some(SITE_SAAS), keyword: "知识库多站点隔离", category: "产品能力", synonyms: vec!["批量导入PDF","站点权限过滤","知识源分组","不串库"], priority: "high", intent_hint: "强调按站点标签配置生效站点范围，检索层基于 site_id 执行前置过滤，确保多品牌知识库互不串库。", hit_count: 12 },
        SeedKeyword { site_id: Some(SITE_SAAS), keyword: "人工接管与交回AI", category: "产品能力", synonyms: vec!["转人工","人机协同","Copilot建议","护栏转接"], priority: "medium", intent_hint: "说明低置信度或触发金额/情绪护栏时无损携带上下文转人工，坐席随时可一键接管或交回 AI 托管。", hit_count: 8 },
        SeedKeyword { site_id: Some(SITE_DOCS), keyword: "SPA 路由上下文同步", category: "技术接入", synonyms: vec!["Next.js接入","React单页应用","Vue路由监听","pushState","setContext"], priority: "high", intent_hint: "说明开启 SPA 路由自动监听后自动追踪 pushState/popstate，并给出 window.OmniDesk.setContext 示例。", hit_count: 15 },
        SeedKeyword { site_id: Some(SITE_DOCS), keyword: "HMAC-SHA256 身份验签", category: "技术接入", synonyms: vec!["身份防伪造","签名计算","hmac_secret","已认证访客"], priority: "high", intent_hint: "强调须由宿主服务端使用 hmac_secret 对 user.id + \":\" + timestamp 计算十六进制摘要，严格校验 5 分钟防重放窗口。", hit_count: 13 },
        SeedKeyword { site_id: Some(SITE_DOCS), keyword: "HTTP 429 限流", category: "技术接入", synonyms: vec!["429报错","请求过于频繁","滑动窗口频控","接口限流"], priority: "medium", intent_hint: "解释默认按 site_id + visitor_id + IP 每分钟 30 次滑动窗口限流，建议客户端指数退避或联系管理员提额。", hit_count: 10 },
        SeedKeyword { site_id: Some(SITE_DOCS), keyword: "跨域白名单配置", category: "技术接入", synonyms: vec!["CORS配置","allowed_domains","frame-ancestors","泛域名"], priority: "medium", intent_hint: "说明在多站点接入中配置 allowed_domains（支持 *.domain.com 与 localhost），网关自动下发 CORS 与 CSP 头。", hit_count: 6 },
        SeedKeyword { site_id: Some(SITE_SHOP), keyword: "订单物流与教材发货", category: "售后政策", synonyms: vec!["纸质教材","顺丰单号","物流查询","发货进度","电子讲义"], priority: "high", intent_hint: "说明下单后 24 小时内顺丰发出，可通过订单号自助查运单，同时提示「我的课程 -> 资料下载」领取电子讲义。", hit_count: 19 },
        SeedKeyword { site_id: Some(SITE_SHOP), keyword: "七天无理由退款", category: "售后政策", synonyms: vec!["课程退款","退换政策","退费条件","退款规则"], priority: "high", intent_hint: "明确 7 日内、视频观看进度 < 15% 且纸质教材未拆封支持全额极速退款；超期或解锁源码包转班主任核实。", hit_count: 14 },
        SeedKeyword { site_id: None, keyword: "Hybrid RAG 混合检索", category: "产品能力", synonyms: vec!["知识库溯源","防幻觉护栏","置信度阈值","引用来源"], priority: "medium", intent_hint: "结合关键词 BM25 与语义检索，低于置信度阈值自动触发防幻觉护栏并转接人工。", hit_count: 9 },
        SeedKeyword { site_id: None, keyword: "MCP 与外部工具连接器", category: "技术接入", synonyms: vec!["AOP业务流程","REST连接器","工具调用","CRM同步"], priority: "low", intent_hint: "支持对接内部订单、账单、CRM 与飞书通知工具，以自然语言流程（AOP）编排安全执行。", hit_count: 5 },
    ];

    let mut inserted_kw_map: HashMap<String, Uuid> = HashMap::new();
    for kw in &keywords {
        let site_uuid = safe_site(kw.site_id);
        let syn: Vec<String> = kw.synonyms.iter().map(|s| s.to_string()).collect();
        let res: Option<(Uuid, String)> = sqlx::query_as(
            "INSERT INTO business_keywords (tenant_id, site_id, keyword, category, synonyms, priority, intent_hint, hit_count, enabled)
             VALUES ($1::uuid, $2, $3, $4, $5, $6, $7, $8, TRUE)
             ON CONFLICT DO NOTHING
             RETURNING id, keyword",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(site_uuid)
        .bind(kw.keyword)
        .bind(kw.category)
        .bind(&syn)
        .bind(kw.priority)
        .bind(kw.intent_hint)
        .bind(kw.hit_count)
        .fetch_optional(pool)
        .await?;
        if let Some((kw_id, keyword)) = res {
            inserted_kw_map.insert(keyword, kw_id);
        }
    }

    // Valid conversations / knowledge sources (for nullable FK references).
    let conv_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM conversations WHERE tenant_id = $1::uuid")
            .bind(DEFAULT_TENANT_ID)
            .fetch_all(pool)
            .await?;
    let valid_convs: HashSet<Uuid> = conv_rows.into_iter().collect();
    let kb_rows: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM knowledge_sources WHERE tenant_id = $1::uuid")
            .bind(DEFAULT_TENANT_ID)
            .fetch_all(pool)
            .await?;
    let valid_kbs: HashSet<Uuid> = kb_rows.into_iter().collect();
    let valid_conv = |raw: &str| -> Option<Uuid> {
        let u = id(raw);
        valid_convs.contains(&u).then_some(u)
    };
    let valid_kb = |raw: &str| -> Option<Uuid> {
        let u = id(raw);
        valid_kbs.contains(&u).then_some(u)
    };

    let answers = seed_faq_answers();

    struct StarterFaq {
        site_id: &'static str,
        slug: &'static str,
        question: &'static str,
        summary: &'static str,
        category: &'static str,
        keywords: Vec<&'static str>,
        keyword_lookup: Vec<&'static str>,
        source_conv: &'static str,
        source_kb: &'static str,
        confidence: f64,
        question_hit_count: i32,
        page_views: i32,
        helpful_yes: i32,
        helpful_no: i32,
    }
    let starter_faqs: Vec<StarterFaq> = vec![
        StarterFaq {
            site_id: SITE_DOCS,
            slug: "nextjs-spa-route-context-tracking",
            question: "React / Next.js 单页应用接入客服 Widget 后，切换路由时上下文会自动同步吗？",
            summary: "支持自动同步。开启「SPA 路由自动监听」后，Widget SDK 自动监听 History pushState 与 popstate 事件更新页面上下文，也支持通过 window.OmniDesk.setContext 传入自定义业务属性。",
            category: "技术接入",
            keywords: vec!["SPA 路由上下文同步", "Next.js接入", "React单页应用", "跨域白名单配置"],
            keyword_lookup: vec!["SPA 路由上下文同步", "跨域白名单配置"],
            source_conv: CONV_3,
            source_kb: KB_5,
            confidence: 0.95,
            question_hit_count: 6,
            page_views: 142,
            helpful_yes: 24,
            helpful_no: 1,
        },
        StarterFaq {
            site_id: SITE_SHOP,
            slug: "order-logistics-textbook-delivery-guide",
            question: "严选课程订单的纸质教材多久发货？如何查询顺丰物流与领取电子讲义？",
            summary: "纸质教材在下单后 24 小时内由顺丰速运发出，凭订单号（ORD- 开头）可在页面智能客服实时查询运单进度与预计送达时间，同时支持在「我的课程 -> 资料下载」同步领取电子讲义。",
            category: "售后政策",
            keywords: vec!["订单物流与教材发货", "顺丰单号", "纸质教材", "电子讲义"],
            keyword_lookup: vec!["订单物流与教材发货"],
            source_conv: CONV_2,
            source_kb: KB_4,
            confidence: 0.94,
            question_hit_count: 11,
            page_views: 268,
            helpful_yes: 41,
            helpful_no: 2,
        },
        StarterFaq {
            site_id: SITE_CORP,
            slug: "multi-brand-private-deployment-pricing",
            question: "集团有多个独立品牌官网，能否统一后台管理 AI 客服并支持私有化部署？",
            summary: "支持。客服系统（AIChat）企业版原生支持单后台管理无限多品牌多站点白标与隔离知识库，同时提供 Docker / Kubernetes 私有化部署交付，按节点授权与年度维保计费。",
            category: "价格方案",
            keywords: vec!["私有化部署", "多站点白标管理", "企业版与专业版区别", "预约产品演示"],
            keyword_lookup: vec!["私有化部署", "多站点白标管理", "企业版与专业版区别"],
            source_conv: CONV_4,
            source_kb: KB_1,
            confidence: 0.92,
            question_hit_count: 8,
            page_views: 195,
            helpful_yes: 29,
            helpful_no: 1,
        },
    ];

    for faq in &starter_faqs {
        let (answer_md, answer_html) = answers
            .get(faq.slug)
            .expect("faq_seed_html.json has entry for slug")
            .clone();
        let keyword_ids: Vec<Uuid> = faq
            .keyword_lookup
            .iter()
            .filter_map(|k| inserted_kw_map.get(*k).copied())
            .collect();
        let source_conv_ids: Vec<Uuid> = valid_conv(faq.source_conv).into_iter().collect();
        let source_kb_ids: Vec<Uuid> = valid_kb(faq.source_kb).into_iter().collect();
        let keywords: Vec<String> = faq.keywords.iter().map(|s| s.to_string()).collect();
        let site_uuid = safe_site(Some(faq.site_id));

        let inserted: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO faq_documents (
               tenant_id, site_id, slug, question, summary, answer_md, answer_html,
               category, keywords, keyword_ids, audience, status, version, confidence,
               source_conversation_ids, source_kb_ids, question_hit_count, page_views,
               helpful_yes, helpful_no, published_at
             )
             VALUES (
               $1::uuid, $2, $3, $4, $5, $6, $7,
               $8, $9, $10, $11, $12, 1, $13,
               $14, $15, $16, $17,
               $18, $19, NOW()
             )
             ON CONFLICT (tenant_id, slug) DO NOTHING
             RETURNING id",
        )
        .bind(DEFAULT_TENANT_ID)
        .bind(site_uuid)
        .bind(faq.slug)
        .bind(faq.question)
        .bind(faq.summary)
        .bind(&answer_md)
        .bind(&answer_html)
        .bind(faq.category)
        .bind(&keywords)
        .bind(&keyword_ids)
        .bind("public")
        .bind("published")
        .bind(faq.confidence)
        .bind(&source_conv_ids)
        .bind(&source_kb_ids)
        .bind(faq.question_hit_count)
        .bind(faq.page_views)
        .bind(faq.helpful_yes)
        .bind(faq.helpful_no)
        .fetch_optional(pool)
        .await?;

        if let Some(faq_id) = inserted {
            let first_conv = source_conv_ids.first().copied();
            let revision_id: Option<Uuid> = sqlx::query_scalar(
                "INSERT INTO faq_revisions (
                   tenant_id, faq_id, version, action, trigger_source, trigger_conversation_id,
                   change_summary, new_question, new_answer_md, status, created_by
                 )
                 VALUES ($1::uuid, $2, 1, 'create', 'conversation', $3, $4, $5, $6, 'applied', 'ai-faq-agent')
                 RETURNING id",
            )
            .bind(DEFAULT_TENANT_ID)
            .bind(faq_id)
            .bind(first_conv)
            .bind("初始版本：基于历史高价值对话、核心业务关键词与知识库切片自动生成并发布")
            .bind(faq.question)
            .bind(&answer_md)
            .fetch_optional(pool)
            .await?;

            sqlx::query(
                "INSERT INTO faq_generation_jobs (
                   tenant_id, trigger_type, conversation_id, site_id, analyzed_message_count,
                   input_text, extracted_question, matched_keywords, candidate_faqs_json,
                   decision, decision_reason, target_faq_id, revision_id, confidence, engine_mode, status
                 )
                 VALUES ($1::uuid, 'batch_scan', $2, $3, 2, $4, $5, $6, '[]'::jsonb, 'create', $7, $8, $9, $10, 'hybrid-rag-deterministic', 'completed')",
            )
            .bind(DEFAULT_TENANT_ID)
            .bind(first_conv)
            .bind(site_uuid)
            .bind(faq.question)
            .bind(faq.question)
            .bind(&keywords)
            .bind("检索现有 FAQ 库未命中相似文档，结合业务核心关键词与权威知识切片自动新增 FAQ 文档与独立页面")
            .bind(faq_id)
            .bind(revision_id)
            .bind(faq.confidence)
            .execute(pool)
            .await?;
        }
    }

    tracing::info!("Seeded 16 business keywords and 3 starter published FAQs.");
    Ok(true)
}
