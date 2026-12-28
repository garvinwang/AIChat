# Proposal

## Why

`origin/main`（提交 `90020c9`，PR #2）新增了「自动 FAQ 巡检 + 留资洞察 + HITL 话术优化提案」闭环能力，但该实现基于已被 saas 分支退役的 NestJS（`apps/api`）与 FastAPI（`apps/ai-engine`）旧栈，且硬编码单租户 `DEFAULT_TENANT_ID`、没有计费 AI 闸门。直接 `git merge origin/main` 会复活旧后端、产生 15 处 modify/delete 冲突、迁移编号 `015` 与 saas 的 `015_saas_multi_tenant.sql` 冲突，且自动合并的 Console 页面会调用 Rust 后端不存在的接口。

因此不合并 `origin/main`，而是按 saas 的「Rust 单一后端 + 多租户 + 订阅计费」架构把该能力完整移植进来，让已有客户与平台租户在合规的租户隔离、计费闸门与权限模型下获得同一套会话自进化闭环。移植设计详见本变更 `design.md`。

## What Changes

- **数据库迁移 `016`**：新增 `rust/migrations/016_conversation_evolution_flywheel.sql` 并登记到 `MIGRATIONS`——扩展 `faq_generation_jobs.trigger_type`（新增 `auto_idle_sweep` / `auto_on_lead`，同时同步 `FAQ_SCHEMA_SQL`）；`conversations` 增加 `evolution_analyzed_at` / `evolution_analyzed_turn` 与部分索引；`leads` 增加直接归属与访客时间窗索引；新建带 `tenant_id` 的 `lead_conversation_insights`（每租户每通会话唯一一条）与 `prompt_optimization_proposals`。仅增量、不回填历史数据；迁移后旧二进制仍可运行。
- **Rust 会话进化内核（新模块）**：新增 `evolution_coach.rs`（脱敏、护栏字段校验、三类留资归因与正反对比确定性基线、提示词补丁确定性生成与 LLM 精炼）与 `evolution.rs`（巡检、洞察提炼、提案生成、A/B 回测、采纳 / 拒绝 / 回滚、站点 7 日转化指标），直接通过 `ProviderGateway` 调用模型场景 `auto_analysis`（不可用时回退 `chat_reply`），不再新增独立 AI 引擎 HTTP 服务或 `/v1/evolution/*` 对 Python 的调用。
- **10 个管理接口 `/api/v1/evolution/*`**：`GET summary`、`POST sweep`、`POST conversations/{id}/extract`、`GET insights`、`GET proposals`、`POST proposals/generate`、`POST proposals/{id}/ab-test`、`POST proposals/{id}/apply`、`POST proposals/{id}/reject`、`POST proposals/{id}/rollback`；读接口需 `read`、写接口需 `ops:write`；全部租户绑定登录者租户、跨租户资源按不存在处理；关键操作写审计日志。
- **租户隔离与计费 AI 闸门**：业务代码不出现 `DEFAULT_TENANT_ID`，查询来自 `tenant_of(actor)` 或 worker 显式遍历的租户；调用模型前在接口入口与 worker/后台触发路径执行 `billing::assert_ai_features_available`，被拒租户返回 403 `SUBSCRIPTION_REQUIRED` 或跳过且不产生模型调用与数据写入。
- **自动巡检 worker 与触发链**：仅在 `smart-server worker` 模式启动周期巡检（默认每 5 分钟，首启延迟 45 秒，可配置关闭）；用 PostgreSQL advisory lock 保证多实例单飞与单会话互斥；`auto_idle_sweep` / `auto_on_lead` 无人值守沉淀的 FAQ 强制进入待审池，绝不自动发布；会话解决时异步触发 `auto_on_resolve` 不阻塞响应；单会话 / 单站点失败隔离且不推进游标以便重试。
- **FAQ / 会话 / 线索 / 看板联动**：扩展 Rust `admin_faq::analyze_conversation` 支持新触发类型与买家会话权重（`diff_meta_json.buyerConverted`，FAQ 列表 `buyerSourced` 由来源会话是否直接转化推导，待审修订按买家优先排序）；会话与线索详情返回 `leadInsight`；总览计数增加 `pendingPromptProposals` / `leadInsightsCount`；线索作废、删除或合并后清理不再满足直接转化条件的留资洞察。
- **Console 手动移植（不合并 main 的 `Layout.tsx`）**：移植 `PromptEvolutionTab.tsx` 作为提示词页第 4 个标签「留资话术建议」（支持 `?tab=insights&siteId=` 深链）、待审角标、总览「留资话术建议 (N)」卡片、会话 / 线索页留资洞察与提炼入口、FAQ 页新触发来源标签与买家徽标、`api.ts` / `faq-types.ts` 类型；在角色导航下保持坐席不可见提示词页与「去审批」跳转。
- **测试与门禁**：新增 `rust/scripts/test_evolution.py`（Mock OpenAI 兼容供应商）覆盖巡检、洞察、FAQ 强制待审、提案生成、A/B、采纳 / 派生 / 合并 / 回滚、并发与失败边界；更新 `test_tenant_isolation.py`、`test_permission_matrix.py`、`test_billing_gate.py`、`test_console_pages.py`；保持 `check-tenant-constant.sh` 通过。
- **文档**：将 main 的 `docs/12-自动FAQ与留资话术自进化闭环方案.md` 以新编号移植为 `docs/16-自动FAQ与留资话术自进化闭环方案.md`（避免与现有 `docs/12-外网穿透测试环境搭建指南.md` 冲突）并补充 SaaS 适配差异；同步 `docs/13-系统运行使用手册.md`、`docs/14-Rust单一后端新架构设计文档.md` 与 README 文档索引。

## Capabilities

### New Capabilities

- `conversation-evolution`: 会话自进化闭环——后台自动巡检静默完结 / 已留资会话并沉淀买家 FAQ（强制待审）、三类留资归因与脱敏制胜洞察、基于正反样本的字段级话术优化提案、护栏锁定、沙盒 A/B 回测、管理员采纳 / 拒绝 / 字段级回滚与 7 日转化追踪，以及管理台交互、租户隔离、计费闸门与后台 worker 运行规则。

### Modified Capabilities

- `subscription-billing`: 「后台 AI 闸门」的适用范围扩展到会话进化自动巡检、留资洞察提炼、话术优化提案生成与沙盒 A/B 回测，明确这些入口与 worker 调用模型前同样按租户实时判定。

## Impact

- **后端（Rust，`rust/crates/smart-server/src/`）**：新增 `evolution.rs`、`evolution_coach.rs`；修改 `main.rs`（路由合并、worker 循环启动）、`migrate/mod.rs`（`MIGRATIONS` 增加 016、`FAQ_SCHEMA_SQL` 同步触发类型约束）、`admin_faq.rs`（新触发类型、买家权重、强制待审、列表 / 修订字段）、`admin_conversations.rs`（解决会话触发、会话与线索详情 `leadInsight`、线索作废 / 删除 / 合并清理）、`admin_dashboard.rs`（总览计数）、`unconverted.rs`（共享「本会话直接转化」SQL 判定）、`prompts.rs`（提供事务内生效提示词解析或等价内部函数）、`realtime.rs` 不新增事件。
- **数据库**：`rust/migrations/016_conversation_evolution_flywheel.sql`（新表 `lead_conversation_insights`、`prompt_optimization_proposals`，`conversations` / `faq_generation_jobs` 列与约束扩展，`leads` 索引）；`buyerSourced` 为查询时推导、`buyerConverted` 复用 `faq_revisions.diff_meta_json`，无额外列。
- **前端（`apps/console/src/`）**：新增 `components/PromptEvolutionTab.tsx`；修改 `pages/PromptsPage.tsx`、`pages/OverviewPage.tsx`、`pages/InboxPage.tsx`、`pages/LeadsPage.tsx`、`pages/FaqsPage.tsx`、`components/Layout.tsx`、`lib/api.ts`、`lib/faq-types.ts`；不改动其他角色导航结构。
- **测试与脚本**：`rust/scripts/test_evolution.py`（新增），`test_tenant_isolation.py`、`test_permission_matrix.py`、`test_billing_gate.py`、`test_console_pages.py`（增补）；`check-tenant-constant.sh` 保持通过。
- **文档**：新增 `docs/16-自动FAQ与留资话术自进化闭环方案.md`；更新 `docs/13-系统运行使用手册.md`、`docs/14-Rust单一后端新架构设计文档.md`、README 文档索引。
- **明确不变**：不合并 `origin/main`；不恢复 `apps/api`（NestJS）或 `apps/ai-engine`（FastAPI）；不新增 Python AI 引擎接口；不改变公开访客接口与既有角色导航规则；不破坏已有 `015` 迁移与现有业务数据。
