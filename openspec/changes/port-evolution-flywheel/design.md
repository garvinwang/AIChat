# Design

## Context

动机与范围见 `proposal.md`。本设计面向 saas 分支的现状（均为代码核实）：

- **单一 Rust 后端**：`rust/crates/smart-server`（axum + tokio + sqlx）；迁移器为编译期嵌入的 `MIGRATIONS` 链，当前到 `015_saas_multi_tenant.sql`，版本 `016` 尚未占用；`FAQ_SCHEMA_SQL` 在版本化迁移之后执行幂等建表，当前 `faq_generation_jobs.trigger_type` CHECK 只有 5 个值。
- **多租户与计费已落地**：管理端用 `require_auth` 得到 `Actor`，`tenant::tenant_of(actor)` 取登录者租户；`billing::assert_ai_features_available(pool, tenant_id)` 已用于知识、FAQ、线索清洗、质检、提示词联调等 AI 入口与 worker 路径，平台租户直接放行；`check-tenant-constant.sh` 禁止业务代码出现 `DEFAULT_TENANT_ID`。
- **AI 调用在本进程内**：`ProviderGateway::chat_completion(tenant_id, scene, messages, site_id, json_mode, temperature_override, max_tokens_override)` 按租户场景路由调用模型；`ai_faq::analyze_for_faq`、`ai_lead_cleaner`、`ai_chat::run_prompt_test` 都是 Rust 内实现，不再存在独立 Python AI 引擎。
- **FAQ / 提示词 / 会话基础**：`admin_faq::analyze_conversation(state, tenant_id, conversation_id, trigger_type, force)` 已承担 FAQ 分析、候选与修订落库；`prompts::resolve_effective_prompt_for_site(pool, tenant_id, site_id, explicit_prompt_id)` 解析站点生效提示词；`agent_prompt_revisions` 保存版本快照；`marketing_defaults::normalize_marketing_config` 负责站点营销配置；`AdminConversations::resolve_conversation` 已在 `tokio::spawn` 中异步调用 QA 与 `auto_analyze_conversation_on_resolve`。
- **worker 模式**：`main.rs::run_worker` 建立独立进程，运行 `jobs_queue::run_worker_loop(&state)`；API 进程（`run_serve`）不跑任务循环。
- **Console**：已按「平台 / 客户管理员 / 客户坐席」重写 `Layout.tsx` 导航；提示词、FAQ、会话、线索、总览页面均已存在；路由守卫与角色可见性已由前一变更实现。
- **待移植来源**：`origin/main` 提交 `90020c9`（NestJS `evolution.service.ts` 2401 行、`evolution.controller.ts` 277 行、FastAPI `evolution_coach.py` 837 行、迁移 `015_conversation_evolution_flywheel.sql`、Console 9 个文件 1595 行新增）。其中 `evolution.service.ts` 有 122 处 `DEFAULT_TENANT_ID`、没有任何计费闸门判断，且依赖已删除的 `apps/api` / `apps/ai-engine`。

直接 `git merge origin/main` 会复活旧后端并产生 15 处 modify/delete 冲突、`Layout.tsx` 内容冲突、迁移编号冲突与 console 调用不存在接口的问题，故采用「不合并、按 Rust 架构手工移植」。

## Goals / Non-Goals

**Goals:**

- 行为与 `origin/main` 功能对齐：自动 FAQ 巡检、三类留资归因洞察、正反样本字段级话术提案、护栏锁定、沙盒 A/B 回测、采纳（含派生站点专属与无损 Rebase）、拒绝、字段级回滚与 7 日转化追踪。
- 完全符合 saas 约束：每个查询绑定明确租户、无 `DEFAULT_TENANT_ID` 残留、AI 调用前经计费闸门、关键操作有审计、多实例安全、前端适配角色导航。
- 全部逻辑运行在 Rust `smart-server` 内，不恢复 `apps/api` / `apps/ai-engine`，不新增独立 AI 引擎 HTTP 服务。
- 迁移 `016` 纯增量、幂等、可回退二进制、不阻塞或破坏已有业务。

**Non-Goals:**

- 不合并 `origin/main`，不挑选恢复 NestJS / FastAPI 文件。
- 不引入新表 job 队列或新消息队列；复用 worker 循环、`ProviderGateway`、PostgreSQL advisory lock 与现有 Redis 可选能力。
- 不新增 WebSocket 事件或实时推送；管理台沿用现有 React Query 失效与手动刷新语义。
- 不改变公开访客接口、角色模型、计费判定规则，也不提供平台运营跨客户查看会话进化明细的新页面。
- 不做历史会话一次性回填脚本；已有历史会话由启用后的巡检按上限逐步消化。

## Decisions

### D-A · 移植形态：Rust 双模块 + ProviderGateway，不复活旧 AI 引擎

**决定**：
- 新增 `evolution_coach.rs`：纯函数与模型编排层——脱敏清洗（`sanitize_preview_text` / `sanitize_evolution_text`）、护栏词与字段校验（长度上限、禁止绝对化承诺词、手机号、外部链接白名单基准、枚举与关键词限制、目标字段标签）、`build_direct_conv_converted_sql` 判定辅助、三处确定性基线（留资洞察、话术提案）、指纹与样本脱敏、调用 `ProviderGateway::chat_completion` 的洞察精炼与提案生成（场景先 `auto_analysis`，不可用时回退 `chat_reply`，`json_mode=true`，提案 `max_tokens_override=2800`）。
- 新增 `evolution.rs`：HTTP 路由（10 个接口）与业务服务——汇总、巡检、单会话双轨提炼、洞察 / 提案查询与补全、提案生成、A/B 回测、采纳 / 拒绝 / 回滚、7 日转化窗口、worker 巡检循环、后台触发与审计。
- `origin/main` 中 FastAPI 的 `/v1/evolution/lead-insight` 与 `/v1/evolution/propose-patches` 是 NestJS 到 AI 引擎的内部 RPC；在 Rust 单体中直接调用函数，不暴露为 HTTP，也不加 `/v1/evolution/*` 公共路由。
- 确定性基线始终可运行：模型不可用时洞察仍落库（`engine_mode = api-local-fallback` / `hybrid-deterministic`），提案手动生成返回 503、自动生成退避；模型可用时校验/裁剪后采用其结果，超长、格式错误或触发护栏时回退基线。

**理由**：saas 分支 AI 能力已全部在 `smart-server` 内实现（`ai_faq.rs`、`ai_lead_cleaner.rs`、`ai_chat.rs`），沿用同模式可复用租户场景路由、供应商继承、用量日志与失败降级，不增加额外进程与网络跳数。

**备选**：新增一个独立 `ai-engine` sidecar 承载 `evolution_coach.py`——与 saas「单一后端」目标冲突，且多一个租户上下文传递与部署面，否决。

### D-B · 迁移 `016`：复用 main SQL，保留幂等护栏，双处维护触发类型约束

**决定**：
- 新增 `rust/migrations/016_conversation_evolution_flywheel.sql` 并登记到 `migrate/mod.rs::MIGRATIONS`（位于 `015_saas_multi_tenant.sql` 之后）。内容按 `origin/main` 的 `015_conversation_evolution_flywheel.sql` 移植：
  - 用 `DO $$ ... IF to_regclass('public.faq_generation_jobs') IS NOT NULL ...` 动态删除 `trigger_type` 约束并重建为七值 CHECK（`auto_on_resolve`、`auto_idle_sweep`、`auto_on_lead`、`manual_conversation`、`batch_scan`、`manual_question`、`keyword_gap`）。这样「空库迁移时 FAQ 表尚未建立」与「已有库升级」两种情况都安全。
  - `conversations` 增加 `evolution_analyzed_at TIMESTAMPTZ`、`evolution_analyzed_turn INTEGER NOT NULL DEFAULT 0` 及部分索引 `idx_conversations_evolution_sweep(tenant_id, updated_at DESC) WHERE visitor_turn_count >= 1 OR lead_captured = TRUE`。
  - `leads` 增加 `idx_leads_tenant_conv` 与 `idx_leads_tenant_visitor_window` 两个部分索引。
  - 新建 `lead_conversation_insights`（`tenant_id` / `site_id` / `conversation_id` / `lead_id`、归因 CHECK、字段、`used_in_proposal`、`analyzed_turn_count`、`UNIQUE(tenant_id, conversation_id)` 与站点索引）与 `prompt_optimization_proposals`（`tenant_id` / `site_id` / `prompt_id` / 目标范围与字段 / 补丁模式 / 内容与证据 / 来源 ID 数组 / 指纹 / 状态 CHECK / 采纳与回滚快照 / 审阅信息 / 三组索引）。所有外键与 015 的 `tenants` / `sites` / `conversations` / `leads` / `agent_prompts` / `agent_prompt_revisions` 对齐。
- 同步更新 `migrate/mod.rs::FAQ_SCHEMA_SQL` 中 `faq_generation_jobs.trigger_type` 的 CHECK（供空库直接建表时即为七值），否则空库会先按旧约束建表且 016 已被登记跳过。
- 不新增 `buyer_sourced` / `buyer_converted` 列：`buyerSourced` 在 FAQ 列表查询时用来源会话 ID + 直接转化判定推导；`buyerConverted` 写入既有 `faq_revisions.diff_meta_json` JSONB 键，控制台读取兼容。
- 不做数据回填；不修改 `015`。

**理由**：main SQL 已考虑空库与既有一致；保持迁移编号 `016` 避免与 saas `015` 记账冲突；`buyer` 标记沿用既有 JSONB 与推导，减少表结构扩散。旧二进制忽略新表与新增列，升级后可安全回滚二进制。

### D-C · 租户隔离：全部显式租户参数，复用直接转化判定

**决定**：
- 所有管理端查询绑定 `tenant_of(&actor)`（平台角色即平台租户）；worker 按 `tenants` 遍历显式租户，逐租户构造查询参数；并发 / 异步函数签名必须带 `tenant_id`，不读全局常量。
- 任何来自请求的 `siteId`、`conversationId`、`proposalId`、`promptId`、`focusConversationId` 都先按租户范围校验；跨租户一律按不存在处理（404 或空结果）。列表 / 汇总的 `siteId` 过滤必须同时校验站点属于登录者租户。
- 将 main 新增的 `buildDirectConvConvertedSql` 移植为 `unconverted.rs` 内部函数（带 `c` 别名参数，产出 SQL 片段），供进化队列、洞察有效条件、FAQ 买家来源推导与线索清理共用；判定为「线索直接关联本会话，或同站点同访客在时间窗（会话创建前 2 小时至更新后 2 小时）内且 `conversation_id IS NULL` 的有效线索，或 `lead_captured = TRUE` 且不存在任何指向该会话的线索行」，且排除 `status = 'invalid'`。
- 所有新代码通过 `check-tenant-constant.sh`；不把 `DEFAULT_TENANT_ID` 用于业务查询。

**理由**：与 saas 已建立的隔离模型一致；把直接转化判定收敛为一个共享函数，避免 Watchtower、统计、FAQ 徽标、线索清理口径漂移。

### D-D · 授权与审计：遵循现有权限域，写操作留痕

**决定**：
- 路由注册在 `evolution::router()` 并在 `main.rs::build_router` 合并，全部走 `require_auth`（含首次改密限制）：
  - `GET /api/v1/evolution/summary`、`GET .../insights`、`GET .../proposals`：`read`。
  - `POST /api/v1/evolution/sweep`、`POST .../conversations/{id}/extract`、`POST .../proposals/generate`、`POST .../proposals/{id}/ab-test`、`POST .../proposals/{id}/apply`、`POST .../proposals/{id}/reject`、`POST .../proposals/{id}/rollback`：`ops:write`，与既有提示词、FAQ 写接口和 `resolve_conversation` 的权限域一致（`tenant_agent` 拥有 `ops:write`；其控制台不展示提示词页，直接访问被路由守卫重定向）。
- 审计动作名与 main 一致：`evolution.sweep`、`evolution.conversation.extract`、`evolution.proposals.generate`、`evolution.proposal.apply`、`evolution.proposal.reject`、`evolution.proposal.rollback`；资源类型分别为 `evolution_sweep`、`conversation`、`prompt_optimization_proposal`；`AuditActor::from_actor(&actor)` 记录真实租户与操作者。纯读取与 `ab-test`（无状态变更）不写业务审计。
- 返回 409 `Conflict` 用于状态 / 并发 / 字段已变更冲突，400 用于校验失败，404 用于跨租户或不存在，503 用于手动 AI 不可用（与错误枚举/`ApiError` 现有映射一致）。

**理由**：写接口权限与既有提示词、FAQ 端保持一致避免出现新的权限语义；审计覆盖所有改变配置或触发昂贵 AI 的动作。

### D-E · 计费 AI 闸门：入口与后台路径两处执行

**决定**：
- AI 触发操作集合：手动 `sweep`、单会话 `extract`、`proposals/generate`、`proposals/{id}/ab-test`（两次提示词测试调用），以及后台 `auto_on_resolve` 异步触发与 worker 巡检（含自动提案）。在这些路径调用 `ProviderGateway` / `ai_chat::run_prompt_test` / `admin_faq::analyze_conversation` 前调用 `billing::assert_ai_features_available(&state.db, tenant_id)`。
  - 管理接口：校验失败直接返回 403 `SUBSCRIPTION_REQUIRED`，不写数据、不推进游标、不消耗洞察。
  - worker 巡检：遍历租户前先评估，被拦截租户记录日志并整租户跳过（不逐会话反复报错）；恢复 ok 后下一轮自然继续。
  - `auto_on_resolve` / 解决会话后台任务：入口先做闸门检查，不通过直接返回，不阻塞解决接口。
- 非 AI 操作（`summary`、`insights`、`proposals` 读取，`apply` / `reject` / `rollback`）不调用闸门。
- 平台租户由 `assert_ai_features_available` 直接放行，保持平台自有站点可用。

**理由**：满足 `subscription-billing` 的后台 AI 闸门要求，避免暂停租户通过自动巡检继续消耗模型；复用既有统一函数，不自行判断账期。

### D-F · 后台巡检与并发锁：worker 独占、PostgreSQL advisory lock 单飞

**决定**：
- 仅在 `main.rs::run_worker` 启动进化巡检循环：环境变量 `EVOLUTION_WATCHTOWER_ENABLED`（默认开启，`false/0/no/off` 关闭）、`EVOLUTION_SWEEP_INTERVAL_SEC`（默认 300）、`EVOLUTION_SWEEP_INITIAL_DELAY_SEC`（默认 45）。`run_worker` 将 `evolution::watchtower_loop(&state)` 与 `jobs_queue::run_worker_loop(&state)` 及 `ctrl_c` 并列 select；`run_serve` 不启动。
- 单飞锁与单会话互斥使用 PostgreSQL session advisory lock（从连接池取专用连接后 `SELECT pg_try_advisory_lock(hashtext($key))`，释放时 `pg_advisory_unlock`，连接归还；使用 RAII guard 防止提前归还）。全局键 `evolution:sweep`；会话键 `evolution:conv:{conversation_id}`；无法获锁时分别返回 `skippedByLock: true` 或跳过本轮。选择 PostgreSQL 而非 Redis 是因为本服务 Redis 为可选组件（既有 `admin_faq` 锁在无 Redis 时直接放行），advisory lock 在所有部署形态与多实例下都可靠。
- 巡检处理顺序：先遍历租户（平台租户 + `status = 'active'` 的客户租户，逐个做计费闸门），再查询候选会话（已留资满足静默 / 或自动转化窗口优先，其次静默完结自然会话；受 `limit` 限制，默认 10 / 手动默认 12、上限 30），逐会话调用 `process_conversation_evolution`（`force=false`）。每个租户 / 站点 / 会话错误独立捕获记录，不中断其他项。
- 自动提案：在同一轮处理完会话后，对每个满足条件站点（未使用教学洞察数 ≥ 3，且当日该站点提案数 < 3）尝试生成（`maxProposals=2`）。退避沿用 main 的 Redis 键 `evolution:propose-backoff:{site}`（30 分钟）并在 Redis 不可用时降级为「本轮跳过、下轮重试」，每日上限与阈值继续生效。
- 解决会话触发：`resolve_conversation` 的后台任务由直接调用 `auto_analyze_conversation_on_resolve` 改为调用 `evolution::process_conversation_evolution(..., AutoOnResolve, force=false)`，内部先过计费闸门，再走 FAQ 轨道与留资洞察轨道；FAQ 开关关闭时该轨道跳过，洞察轨道仅在已留资时执行。

**理由**：worker 独占避免 API 多副本重复定时；PG advisory lock 不依赖可选 Redis；把 resolve 入口统一到进化流程，避免 FAQ 分析被两处重复调用。

### D-G · 留资洞察：确定性基线 + 可选模型精炼，单行 upsert 与游标语义

**决定**：
- `process_conversation_evolution`（带去重锁）读取会话、有效线索（按 `conversation_id` 优先，或同租户/站点/访客在会话时间窗 ±2 小时内且未关联会话的线索，排除 `invalid`）与消息（`internal_note=false`、`sender_type in ('visitor','ai','agent')`）。
- FAQ 轨道：消息非空时调用扩展后的 `admin_faq::analyze_conversation_with_options`（新触发类型、`buyer_converted`、force），得到 `faqMutatedCount` 与结果。失败记为瞬时失败。
- 洞察轨道（仅已留资会话）：构造消息载荷（含 `leadCardShown`、留资回执识别）与 `leadMeta`，调用 `evolution_coach::analyze_lead_insight`；基准规则移植 Python 确定性逻辑——有人工坐席实质回复（排除留资回执）→ `human_closer_win`；首轮即联系信息/首轮留资或快捷通道 → `spontaneous_high_intent`；否则 `agent_persuaded`。模型结果经脱敏与字段裁剪后采用，失败回退基线（`api-local-fallback`）。整段写入 `lead_conversation_insights`，`ON CONFLICT (tenant_id, conversation_id) DO UPDATE`，`extracted_faq_count = GREATEST(existing, new)`。
- 游标：仅当相关轨道无瞬时失败时更新 `conversations.evolution_analyzed_at = NOW()`、`evolution_analyzed_turn = GREATEST(visitor_turn_count, 1)`；失败时保持旧游标以便下轮重试。
- 手动 `extract` 支持 `force`（默认 true）与 `generateProposalImmediate`（默认 false）：强制时跳过「已分析消息数」短路，立即生成走站点提案生成（`focusConversationId`=当前会话，`maxProposals=2`，手动路径不写自动审计以外的额外内容）。
- 会话详情 / 线索详情响应新增 `leadInsight`（联合查询 `lead_conversation_insights` 按租户 + 会话；不存在返回 null）；线索标记无效、删除、合并后执行清理 SQL（删除不再满足直接转化条件的关联洞察）；`GET /evolution/insights` 支持 `siteId`、`attributionType`、`limit`（截断合理范围）。
- 所有入库文本先经脱敏（手机号、微信号、邮箱、身份证、订单号、运单号、卡号、密钥样式、联系方式片段）；证据回放样本再次清洗，防止模型把隐私带入提案或提示词。

**理由**：确定性基线保证模型故障时的可用性与可测试性；单行唯一约束与游标逻辑与 main 一致，避免重复分析风暴。

### D-H · FAQ 轨道改造：新触发类型、无人值守强制待审与买家权重

**决定**：
- `admin_faq::analyze_conversation` 抽取内部选项版本，接受 `trigger_type`（新增 `auto_idle_sweep`、`auto_on_lead`）与 `buyer_converted: bool`；`auto_on_resolve` / `auto_idle_sweep` / `auto_on_lead` 均受 `moduleEnabled`、站点 `faqEnabled` 与 `autoTriggerOnResolve` 开关约束（自动巡检关闭时返回跳过原因且不写任务 / FAQ、不推进游标）；`auto_idle_sweep` 与 `auto_on_lead` 为无人值守触发，创建 FAQ 时强制待审（`pending_review` 路径，绝不走 `autoPublishEnabled` 自动发布）；更新类候选 / 修订按现有待审策略处理，不自动覆盖已发布 FAQ。
- `faq_generation_jobs.trigger_type` 写入新值；候选 / 修订的 `diff_meta_json` 写入 `buyerConverted: bool`；FAQ 文档列表返回 `buyerSourced`（对 `source_conversation_ids` 批量按直接转化判定计算）；待审修订列表按 `COALESCE((diff_meta_json->>'buyerConverted')::boolean, false) DESC, created_at DESC` 排序并返回 `buyerConverted`。
- 控制台 `FaqsPage` 增加两个触发标签与两类买家徽标；`faq-types.ts` 增加可选字段。

**理由**：与 main 的「自动巡检只沉淀待审、不零点击直发」原则一致；`buyerSourced` 不落新列可避免回填与同步维护问题。

### D-I · 提案生成：样本选择、去重、自动阈值与消耗语义

**决定**：
- 在 `generate_proposals_for_site` 中按租户 + 站点取：有效教学正样本（已直接转化、线索有效或为空、按焦点会话优先、未使用优先、`human_closer_win` > `agent_persuaded` > 其他、线索分高优先，最多 10 条，排除 `spontaneous_high_intent`——除非被 `focusConversationId` 指定）、未留资负样本（既有未留资判定，最多 6 条，带原因元数据）、同站点 / 全局已有指纹集合。无样本返回空与提示；站点无生效提示词时手动返回 400、自动巡检返回空。
- 调 `evolution_coach::propose_prompt_optimizations`：确定性基线与模型结果都必须落在允许的目标字段与补丁模式内，指纹由 `site_id + target_scope + target_field + topic_key` 生成（或沿用模型返回的稳定指纹），与已有指纹（`pending / rejected / applied / rolled_back`）冲突则丢弃；单次最多 `maxProposals`（1–3，默认 2）。
- 将正反样本脱敏后组成 `evidence_json`（正样本前 4、负样本前 3 与计数），`replay_history_json` 取焦点会话 / 首条样本会话最多 4 条脱敏对话并确保以 AI/人工回复结尾，`source_conversation_ids` 取正样本与前 2 条负样本去重，`source_insight_ids` 为正样本洞察 ID。
- 若模型成功评估返回 0 条（或全部因指纹被去重），将本次参与评估的教学洞察标记 `used_in_proposal = TRUE`；若新建提案，同样标记来源教学洞察已使用；模型不可用：手动返回 503 且不标记；自动巡检返回 `aiUnavailable` 并写退避键。
- 自动提案门槛在 worker 中检查：每站点未使用教学洞察数 ≥ 3、站点当日（数据库 `CURRENT_DATE`）提案数 < 3；`maxProposals=2`。
- `enrichProposals` 输出与 Console 类型对齐的字段：站点名 / 全名、提示词名与版本、`promptSharedAcrossSites`（模板无站点限制、默认模板或仍被其他站点绑定）、`targetFieldLabel`、`evidence`、`sourceConversationIds`、`baselineMetrics`、`postMetrics`（已采纳 / 已回滚时计算 `reviewed_at` 后 7 日转化窗口与基线差，未审阅为 null）、`canRollback`（已采纳且具备回滚快照）。

**理由**：保持与 main 相同的样本口径、去重与防循环消耗逻辑；自动阈值与日上限避免模型成本和提案噪声。

### D-J · 提案命中生命周期：A/B、采纳（派生 / Rebase）、拒绝与字段级回滚

**决定**：
- **A/B 回测**：读取提案并校验租户归属；定位站点与当前生效提示词（站点绑定提示词 → 既有解析逻辑，回退提案关联模板），以站点当前营销配置为基线构造草稿提示词与草稿营销配置；若未编辑且为 `append_snippet` 且线上字段已变化，则把 `snippet_only` 追加到最新线上值（不重复追加）；按目标字段构造草稿值；复用 `ai_chat::run_prompt_test` 分别以基线与草稿运行两次（不落库、不审计，计费闸门在入口已过）；返回 `testMessage`、`siteName`、`before`、`after`。`highIntentKeywords` 与 `first_turn` 触发时机强制首轮回放。
- **采纳事务**：顺序 `SELECT ... FOR UPDATE` 锁定提案 → 站点（如有）→ 目标提示词（如适用），避免死锁；仅 `status = 'pending'` 可采纳，否则 409 / 400。
  - 目标为 `agent_prompt`：解析站点当前生效提示词并在事务内加锁（为 `prompts` 增加接受 `&mut Transaction` 的解析辅助函数）；未编辑且 `append_snippet` 时在最新字段上合并片段，其他模式若最新字段 ≠ `before_value` 返回 409；调用字段校验（长度上限按 `agent_prompt:*` / `site_marketing:*`，禁止 `GUARDRAIL_FORBIDDEN_RE` 词、禁止真实手机号 / 中文数字手机号、外部 URL 必须出现在当前字段基线中，`leadTriggerTiming` 枚举与 `highIntentKeywords` 1–40 个 / 每个 ≤40 字符）；若请求 `forkSiteExclusive` 且当前模板为共享（`site_ids` 为空或 `is_default` 或仍被多个站点绑定），在事务内创建站点专属提示词副本（新 slug、名称、复制字段与变量、版本 1、`is_builtin=false`）、插入修订、把站点绑定改到副本、把同站点其他待审 `agent_prompt` 提案 `prompt_id` 改指向副本；否则更新目标提示词版本 + 1 并插入 `agent_prompt_revisions` 快照。`guardrailPrompt` 永不修改。
  - 目标为 `site_marketing`：校验字段后更新 `sites.marketing_config_json` 对应字段（关键词规范化去重并回写展示值）。
  - 计算采纳前 7 日站点转化窗口写入 `baseline_metrics_json`；写入 `prev_snapshot_json`（含 scope、字段名、补丁模式、snippet、采纳前值、采纳值与派生信息）、`applied_value`、`applied_prompt_revision_id`、`reviewed_by`、`reviewed_at`、状态 `applied`；提交后写审计并返回补全后的提案。并发状态更新使用 `WHERE status = 'pending'` 兜底返回 409。
- **拒绝**：仅 `pending`，写 `rejected`、原因（trim 截断 240）、审阅人与时间；失败返回 400 / 404；提交后写审计。
- **回滚**：仅 `applied` 且存在 `prev_snapshot_json` 的事务：
  - `agent_prompt`：锁提示词，按快照字段读取当前值；若等于 `appliedFieldValue` 则恢复 `prevFieldValue`；否则若 `patch_mode = append_snippet` 且当前值包含 `snippet_only`，移除该片段并规范空行后恢复；否则返回 409 提示前往版本历史手动处理。版本 + 1、写修订、保留 `guardrail_prompt`；提案状态改为 `rolled_back`。
  - `agent_prompt_fork`：若派生模板仍为 v1、无其他站点绑定且站点仍绑定该派生模板，则站点恢复绑回原模板（或空）、派生模板置 `enabled=false`、把指向派生模板的待审提案改回原模板（或空）；否则若派生模板被后续版本修改，按上条对派生模板做字段级手术回滚；结构异常返回 409。
  - `site_marketing`：锁站点，若对应字段当前值等于 `appliedFieldValue` 则精确恢复该字段（关键词还原 `prevKeywords`），否则返回 409。
  - 状态更新 `WHERE status = 'applied'` 兜底并发，提交后写审计。
- **7 日转化指标**：`compute_site_conversion_window(site_id, since, params)` 统计窗口内已转化 / 未留资会话数、样本数、转化率与弹卡转化率；基线取采纳前近 7 日，`postMetrics` 取 `reviewed_at` 起 7 日窗口并结合当前时间计算 `elapsedHours`、`deltaPct`。

**理由**：与 main 的事务、幂等与字段级回滚语义一致，同时用 Rust 单一进程内的测试可精确断言冲突分支；现有 `prompts::resolve_effective_prompt_for_site` 需要支持事务执行器。

### D-K · Console 手动移植与角色适配

**决定**：
- 从 `origin/main` 手动移植 `PromptEvolutionTab.tsx`（1053 行）并适配当前 `apiFetch`、类型与样式：作为 `PromptsPage` 第 4 个标签「留资话术建议」，`tab` 状态扩展为 `editor | playground | revisions | insights`；支持 URL `?tab=insights&siteId=` 深链并同步所选站点；标签显示待审提案数；已采纳 / 待审 / 留资洞察 / 已归档视图、站点筛选、巡检、按站点生成、A/B 双栏对比与可编辑采纳值、共享模板派生勾选、拒绝预设原因、回滚与转化指标进度条全部保留。
- 不合并 main 的 `Layout.tsx`：在当前按角色构建的导航中，仅对能看到提示词管理的角色（平台角色与 `tenant_owner`）在「提示词管理」项上显示 `counts.pendingPromptProposals` 待审角标（`badgeWarn`）；`tenant_agent` 导航中本来就没有提示词项，不新增入口。
- `OverviewPage`：新增「留资话术建议 (N)」卡片，链接 `/prompts?tab=insights`，仅对可访问提示词管理的角色展示；数据来自 `/api/v1/dashboard/overview` 新增计数。
- `InboxPage` / `LeadsPage`：展示留资洞察卡（归因徽标、转化轮次、策略标签、一句话复盘）与「提炼洞察与FAQ」「生成话术建议去审批」按钮；对 `tenant_agent` 隐藏第二个按钮及跳转审批逻辑（因其访问提示词页会被重定向），第一个按钮在 `ops:write` 下可用；成功后失效 `evolution-*`、`faqs-*`、`overview-counts` 等查询。
- `FaqsPage`：`DECISION_META` 增加 `auto_idle_sweep: 静默完结自动巡检`、`auto_on_lead: 留资买家优先沉淀`；FAQ 列表按 `buyerSourced` 显示「留资买家提问」，待审修订按 `buyerConverted` 显示「留资客户高优提问」。
- `api.ts`：新增 `LeadAttributionType`、`LeadConversationInsight`、`ProposalConversionMetrics`、`PromptOptimizationProposal`、`EvolutionSummaryResponse`、`ProposalAbTestResponse`，在 `OverviewCounts` 增加 `pendingPromptProposals` / `leadInsightsCount`，在会话与线索详情类型增加 `leadInsight`；`faq-types.ts` 增加 `buyerSourced` / `buyerConverted`。
- 不新增 WS 事件；沿用 React Query 失效与手动刷新（与 main 相同）。
- 后端 `admin_dashboard::get_overview` 在既有额外计数查询中增加租户 / 站点过滤的 `pending_prompt_proposals` 与 `lead_insights_cnt`。

**理由**：保持 saas 已重写的角色导航与守卫，不引入 main 与当前导航体系的冲突；界面能力对齐 main 且对坐席不暴露不可达路径。

### D-L · 文档、迁移顺序与回滚

**决定**：
- main 文档改名为 `docs/16-自动FAQ与留资话术自进化闭环方案.md`，保留原方案内容并将关联代码路径更新为 Rust 文件与新迁移号，补充「SaaS 适配说明」小节（租户隔离、计费闸门、worker、角色可见性、与 main 差异）；同步 `docs/13-系统运行使用手册.md`（站长 / 管理员如何使用巡检、洞察、提案审批、A/B、回滚）、`docs/14-Rust单一后端新架构设计文档.md`（会话进化模块、worker、锁与闸门）与 README 文档索引。
- 部署顺序：先执行 `smart-server migrate` 应用 `016`（纯增量、幂等），再滚动更新 API / worker 二进制与 Console 静态制品。回滚策略：由于 `016` 只新增表 / 可空列 / 索引 / 放宽约束，回退到旧版二进制仍可正常运行；如需回退迁移，可保留新表（停止使用）而不执行破坏性 DROP。

**理由**：避免 `docs/12` 重名冲突；前向兼容让发布与回滚风险可控。

## Risks / Trade-offs

- **[AI 调用耗时与请求超时]** 手动巡检 / 提案生成在请求内串行调用模型可能较慢。→ 巡检每轮限制数量（默认 10、上限 30）且优先已留资；模型调用沿用 `ProviderGateway` 超时与场景路由；提案生成限制最多 3 条（默认 2）；失败降级确定性基线或返回 503，不阻塞其他会话。
- **[多实例与 advisory lock 连接占用]** session advisory lock 需占用专用连接直到 AI 调用完成。→ 巡检本身顺序执行且上限受控；单连接只服务一个锁；使用 RAII guard 确保异常路径释放；连接池容量不足时手动提炼退化为 `skippedByLock` 而非破坏数据。
- **[Redis 可选导致自动提案退避失效]** Redis 不可用时无法跨轮记忆 30 分钟退避。→ 每日站点上限（3 条）与最小未用洞察阈值仍在数据库层生效；仅在同进程下一轮巡检重试，成本可控；部署文档说明 Redis 推荐开启。
- **[JS / Python 正则语义差异]** 脱敏与护栏正则含后行断言（手机号等）。→ Rust 使用项目已有 `fancy_regex` 实现后行断言，并以便携代表性用例做单元测试（手机号、微信、邮箱、密钥、绝对化承诺词、外部链接）。
- **[提示词派生与回滚分支复杂]** 共享模板、顺序采纳、后续手动修改与回滚冲突容易出现数据不一致。→ 全部在单事务内按固定锁顺序完成；状态更新均带 `WHERE status = ...` 条件；E2E 覆盖派生、Rebase、回滚未改 / 已改 / 派生模板 v1 清理 / 并发冲突。
- **[历史会话一次性入场造成模型成本尖峰]** 升级前已有大量静默会话满足条件。→ 首启延迟 45 秒、每轮条数上限、计费闸门与自动提案阈值 / 日上限共同限流；必要时通过 `EVOLUTION_WATCHTOWER_ENABLED=false` 暂停 worker 仅保留手动接口。
- **[租户过滤遗漏]** 新模块跨租户读取 / 写入风险。→ 新路由全部加入 `test_tenant_isolation.py` 与权限矩阵套件；`check-tenant-constant.sh` 门禁；代码审查要求所有进入查询的租户均来自 `tenant_of` 或显式 worker 租户参数。
- **[前端手工移植遗漏]** 原 `main` 的自动合并改动可能与 role 导航不一致。→ 以 `PromptEvolutionTab.tsx` 为基线逐项核对 6 个页面的交互与失效查询；不直接合并 `Layout.tsx`；`npm run typecheck && npm run build` 与 `test_console_pages.py` 验证各角色可见性。

## Migration Plan

1. 应用迁移 `016`：`cargo run --manifest-path rust/Cargo.toml --bin smart-server -- migrate`（或部署环境迁移入口）；在空库与从 `015` 升级的数据库各验证一次，检查 `schema_migrations` 含 `016`、新表约束 / 索引完整、已有数据行数不变。
2. 发布新版 Rust 二进制（含 `evolution.rs` / `evolution_coach.rs`、路由、worker 循环、FAQ 与会话 / 线索 / 看板联动）；先以 `EVOLUTION_WATCHTOWER_ENABLED=false` 灰度启动，用管理员账号验证手动接口、权限、计费闸门与审计，再开启 worker 巡检。
3. 发布新版 Console 静态制品（`PromptEvolutionTab` 与 6 个页面适配、`api.ts` 类型）；验证三类角色导航与页面功能。
4. 全量回归：`cargo test`、全部 `rust/scripts/test_*.py`（含新增 `test_evolution.py` 与更新后的隔离 / 权限 / 计费脚本）、`bash rust/scripts/check-tenant-constant.sh`、`npm run typecheck && npm run build`。
5. 回滚：如需回退版本，直接切回旧 Rust 二进制与 Console 制品即可（`016` 为纯增量结构，旧代码忽略新表 / 列）；新表可保留不删，避免抹除已沉淀的洞察与提案。

## Open Questions

（无——需要决定的行为均已在规格与上述决策中明确；实现细节按任务清单验证。）
