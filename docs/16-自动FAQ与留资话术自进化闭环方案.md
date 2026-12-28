# 猎看Agent客服系统（AIChat）迭代方案：自动 FAQ 沉淀与留资话术自进化闭环

> 文档版本：v1.0（Rust 单一后端 / 多租户 SaaS 移植版）
> 适用项目：猎看Agent客服系统 / AIChat（`AI客服系统`）
> 关联代码文件（当前 saas 分支 Rust 架构）：
> - 数据库迁移：[016_conversation_evolution_flywheel.sql](../rust/migrations/016_conversation_evolution_flywheel.sql)
> - 进化内核（脱敏、护栏、确定性基线 + 模型精炼）：[evolution_coach.rs](../rust/crates/smart-server/src/evolution_coach.rs)
> - 巡检、提案生命周期、worker 与接口：[evolution.rs](../rust/crates/smart-server/src/evolution.rs)
> - FAQ 与会话 / 线索 / 看板联动：[admin_faq.rs](../rust/crates/smart-server/src/admin_faq.rs)、[admin_conversations.rs](../rust/crates/smart-server/src/admin_conversations.rs)、[admin_dashboard.rs](../rust/crates/smart-server/src/admin_dashboard.rs)、[unconverted.rs](../rust/crates/smart-server/src/unconverted.rs)
> - 管理中台前端联动：[PromptEvolutionTab.tsx](../apps/console/src/components/PromptEvolutionTab.tsx)、[PromptsPage.tsx](../apps/console/src/pages/PromptsPage.tsx)、[FaqsPage.tsx](../apps/console/src/pages/FaqsPage.tsx)、[InboxPage.tsx](../apps/console/src/pages/InboxPage.tsx)、[LeadsPage.tsx](../apps/console/src/pages/LeadsPage.tsx)、[OverviewPage.tsx](../apps/console/src/pages/OverviewPage.tsx)、[Layout.tsx](../apps/console/src/components/Layout.tsx)
> - 本方案从 `origin/main` 提交 `90020c9` 的旧栈实现（NestJS + FastAPI）按 saas 分支「Rust 单一后端 + 多租户 + 订阅计费」架构移植而来，未合并 `origin/main`，也不依赖已退役的 `apps/api` / `apps/ai-engine`。

---

## 1. 核心架构原则（借鉴全球顶级标杆）

1. **事实归 FAQ、策略归话术（Intercom Fin Guidance 范式）**：客户对话中的客观业务问答自动进入 FAQ 待审池（无人值守后台巡检强制落入 `pending_review` / `pending_approval` 经管理员审核后发布，绝不零点击直发公网）并反哺向量知识库；破冰节奏、利益钩子、异议降压安抚则进入结构化提示词与站点营销建议池，避免提示词膨胀与过期事实幻觉。
2. **静默完结自动巡检（Decagon Watchtower 范式）**：不依赖坐席手动点击「已解决」；系统后台每 5 分钟自动扫描已留资（满 10 分钟静默窗）与自然完结（满 30 分钟静默且有效互动 >= 2 轮）的未分析会话，严格遵循租户与站点自动提炼开关（`moduleEnabled` / `autoTriggerOnResolve` / `faqEnabled`），全自动深度脱敏沉淀。
3. **三类留资归因与正反对比防偏差（Cresta + Gong 范式）**：
   - `human_closer_win`（真人坐席实质介入应答并促成留资）：最高优先级教学样本，将真人销冠应答结构反哺给 AI；
   - `agent_persuaded`（AI 答疑/化解顾虑促成留资）：高价值正向样本，纳入同站点「已留资 vs 聊完未留资」正反对比（自动剔除标为 `invalid` 的无效线索）；
   - `spontaneous_high_intent`（访客首轮直留联系方式）：仅沉淀买家 FAQ，不生成话术改写建议，彻底规避幸存者偏差。
4. **管理员拍板、沙盒 A/B 回测与字段级外科手术式回滚（Braintrust + Sierra Guardrail 范式）**：
   - 护栏红线锁定（禁止弱化 `guardrailPrompt`、禁止注入未授权外链或绝对化违规承诺、严格校验各字段长度上限）；
   - 每条建议仅瞄准单个目标字段（`leadGuidePrompt` / `objectionHandling` / `knowledgePrompt` / `outputStylePrompt` / `rolePrompt` / `valueHook` / `highIntentKeywords` / `leadTriggerTiming`），支持真实访客原话双栏 A/B 沙盒回测、全局或多站共享模板一键派生站点专属副本（同站多条建议顺序采纳自动复用派生模板并无损 Rebase 追加）、采纳后 7 日留资率环比追踪与字段级精准撤回回滚。


---

## 5. SaaS 适配说明（与 origin/main 旧栈实现差异）

1. **单一 Rust 后端**：原 FastAPI `evolution_coach.py` 的确定性基线、脱敏、护栏与模型编排移植到 `rust/crates/smart-server/src/evolution_coach.rs`，经 `ProviderGateway::chat_completion` 调用租户场景路由（`auto_analysis` 失败回退 `chat_reply`）；不再新增独立的 Python AI 引擎 HTTP 服务。
2. **接口与权限**：10 个管理接口统一挂在 `/api/v1/evolution/*`（`summary`、`sweep`、`conversations/{id}/extract`、`insights`、`proposals`、`proposals/generate`、`proposals/{id}/ab-test|apply|reject|rollback`）；读取需 `read`，变更需 `ops:write`，与既有提示词 / FAQ 写接口一致。所有查询绑定登录者租户，跨租户资源按不存在处理（404），业务代码不出现 `DEFAULT_TENANT_ID`。
3. **计费 AI 闸门**：手动巡检、单会话提炼、提案生成、A/B 回测以及后台巡检、会话解决异步触发在调用模型前均执行 `billing::assert_ai_features_available`；被拦截租户时手动接口返回 403 `SUBSCRIPTION_REQUIRED`，后台路径整租户跳过且不写数据、不推进游标；查看汇总 / 列表与采纳 / 拒绝 / 回滚不受影响。
4. **后台巡检 worker**：仅在 `smart-server --mode worker` 启动周期巡检（`EVOLUTION_WATCHTOWER_ENABLED` 默认开启、`EVOLUTION_SWEEP_INTERVAL_SEC` 默认 300、`EVOLUTION_SWEEP_INITIAL_DELAY_SEC` 默认 45）；全局单飞与单会话互斥使用 PostgreSQL session advisory lock（`pg_try_advisory_lock(hashtextextended(...))`），并发触发返回 `skippedByLock`；单会话 / 单站点失败隔离。
5. **FAQ 强制待审与买家标记**：`auto_idle_sweep` / `auto_on_lead` 无人值守生成的新 FAQ 强制 `pending_review`、不自动发布；修订 `diff_meta_json.buyerConverted`，FAQ 列表 `buyerSourced` 由来源会话的直接转化判定推导；待审修订按买家优先排序。
6. **管理台角色适配**：提示词页新增第 4 个标签「留资话术建议」（支持 `?tab=insights&siteId=` 深链与待审角标）；不合并 main 的 `Layout.tsx`，仅在对应角色可见的「提示词管理」项显示待审角标；总览卡片与 FAQ 徽标按角色可见；坐席（`tenant_agent`）可查看线索 / 会话洞察并使用「提炼洞察与FAQ」，但不显示跳转提示词审批的入口，访问提示词页仍被重定向到总览。
7. **迁移编号**：原 main 的 `015_conversation_evolution_flywheel.sql` 改编号为 `016_conversation_evolution_flywheel.sql`（saas 分支已使用 `015_saas_multi_tenant.sql`）；`FAQ_SCHEMA_SQL` 同步七值触发类型约束，空库与从 015 升级的库结果一致；纯增量迁移，旧版二进制兼容。
8. **文档编号**：原 `docs/12-自动FAQ与留资话术自进化闭环方案.md` 与现有 `docs/12-外网穿透测试环境搭建指南.md` 冲突，移植为本文档 `docs/16`。
