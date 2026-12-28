# Tasks

## 1. 准备与迁移 016

- [x] 1.1 在 `feat/saas-platform` 确认工作区干净并记录基线；以 `git show 90020c9:...` 阅读 main 的 `evolution.service.ts`、`evolution.controller.ts`、`evolution_coach.py`、迁移 SQL 与 Console 改动作为移植参照（不执行 `git merge origin/main`，不恢复 `apps/api` / `apps/ai-engine`）；验证：`cargo test --manifest-path rust/Cargo.toml`、`npm run typecheck && npm run build` 通过，`git status` 中无旧后端目录
- [x] 1.2 新增 `rust/migrations/016_conversation_evolution_flywheel.sql` 并登记到 `migrate/mod.rs::MIGRATIONS`（位于 015 之后）：受 `to_regclass` 保护的 `faq_generation_jobs.trigger_type` 七值约束、`conversations` 增加 `evolution_analyzed_at` / `evolution_analyzed_turn` 与 `idx_conversations_evolution_sweep`、`leads` 增加 `idx_leads_tenant_conv` / `idx_leads_tenant_visitor_window`、新建 `lead_conversation_insights` 与 `prompt_optimization_proposals` 及其唯一 / 普通索引；同步更新 `migrate/mod.rs::FAQ_SCHEMA_SQL` 的触发类型 CHECK；验证：在空库与已应用 015 的库上执行 `smart-server migrate`，`schema_migrations` 包含 016，二次执行无副作用，`information_schema` 核对表 / 列 / 约束 / 索引一致，已有表数据行数不变
- [x] 1.3 将 main 的方案文档移植为 `docs/16-自动FAQ与留资话术自进化闭环方案.md`（避免与 `docs/12-外网穿透测试环境搭建指南.md` 冲突），更新代码路径为 Rust 文件与迁移 016，补充「SaaS 适配说明」（租户隔离、计费闸门、worker 巡检、角色可见性、与 main 版本差异），并在 README 文档索引登记；验证：`docs/12` 原文件仍存在，docs/16 内相对链接全部可达，文档中不含指向 `apps/api` / `apps/ai-engine` 作为现行实现的表述

## 2. Rust 进化内核（`evolution_coach.rs` 与共享判定）

- [x] 2.1 在 `unconverted.rs` 新增「本会话直接转化」SQL 片段辅助函数（按别名生成，包含有效线索直接关联、同站点同访客时间窗 ±2 小时且 `conversation_id IS NULL`、`lead_captured = TRUE` 无关联线索的兜底，并排除 `invalid`）；验证：`cargo test` 新增单元测试覆盖四类判定与 SQL 别名替换，`admin_dashboard` 既有统计行为不变
- [x] 2.2 新建 `evolution_coach.rs`：目标字段白名单与标签、字段长度上限、补丁模式与归因常量、禁止绝对化承诺词 / 真实手机号 / 外部链接校验、`sanitize_preview_text` 与 `sanitize_evolution_text`（使用 `fancy_regex` 支持后行断言）；验证：单元测试覆盖手机号、微信号、邮箱、身份证、订单号、运单号、卡号、密钥、联系方式片段脱敏，以及各字段合法值 / 超长 / 违规词 / 未授权外链 / 非法枚举 / 关键词数量与长度 / 禁止修改 `guardrailPrompt` 的校验
- [x] 2.3 在 `evolution_coach.rs` 实现留资洞察确定性基线与模型精炼：按人工坐席实质回复 / 首轮直留 / 其余三类归因，排除留资回执与内部备注，构造脱敏转录调用 `ProviderGateway::chat_completion`（场景先 `auto_analysis`，失败回退 `chat_reply`，`json_mode=true`），校验 / 裁剪模型输出失败时回退基线；验证：单元测试覆盖三类归因、首轮快捷通道、模型返回非法 JSON / 超长字段 / 触发脱敏时的回退与 `engine_mode` 取值
- [x] 2.4 在 `evolution_coach.rs` 实现话术提案确定性基线与模型生成：正反样本清洗、允许字段与补丁模式过滤、指纹生成与已存在指纹去重、样本 `scrub`（去除隐私与姓名样式）、最多 2–3 条、模型不可用返回 `None` / `aiUnavailable`；验证：单元测试覆盖确定性提案字段合法性、重复指纹过滤、模型返回越界字段 / 触碰护栏 / 空列表时的行为、回放测试问题与历史清洗
- [x] 2.5 在 `evolution_coach.rs` 实现 Watchtower 候选谓词与队列辅助（`include_active_converted` 开关、已留资静默 10 分钟 / 自然完结静默 30 分钟且有效互动、游标与未生成洞察条件），并补充 `docs/14-Rust单一后端新架构设计文档.md` 的「会话进化」小节（内核、归因、护栏、直接转化判定）；验证：SQL 片段在 `cargo test` 或集成脚本中对种子会话返回预期候选，文档术语与代码常量一致

## 3. Rust 服务、接口、worker 与业务联动

- [x] 3.1 新建 `evolution.rs` 并注册路由：实现 `GET /api/v1/evolution/summary`、`GET /insights`、`GET /proposals`（租户绑定、`siteId` 归属校验、筛选与条数限制、行格式化、站点名 / 提示词版本 / 共享标记 / 7 日转化指标补全、`canRollback`）；验证：`cargo build` 通过，代码中无 `DEFAULT_TENANT_ID`（`check-tenant-constant.sh` 通过），单元测试覆盖汇总计数与提案输出字段映射
- [x] 3.2 在 `evolution.rs` 实现巡检编排与 worker 循环：遍历平台租户与 active 客户租户并逐租户执行 `billing::assert_ai_features_available`、按租户构造候选查询、限制条数并优先已留资、单会话 / 站点异常隔离、`auto_idle_sweep` / `auto_on_lead` 触发、自动提案阈值（未用教学洞察 ≥ 3）/ 每日站点上限（3）/ Redis 退避（30 分钟，无 Redis 时本轮跳过）；使用 PostgreSQL session advisory lock 实现全局单飞与单会话互斥（含 RAII 释放与 `skippedByLock`）；在 `main.rs::run_worker` 接入 `evolution::watchtower_loop`（`EVOLUTION_WATCHTOWER_ENABLED`、`EVOLUTION_SWEEP_INTERVAL_SEC` 默认 300、`EVOLUTION_SWEEP_INITIAL_DELAY_SEC` 默认 45），`run_serve` 不启动；验证：单元测试覆盖互斥返回与配置解析，手工启动 worker 观察日志确认巡检按配置运行、重复 worker 只有一个执行
- [x] 3.3 在 `evolution.rs` 实现单会话双轨提炼 `process_conversation_evolution` 与 `POST /api/v1/evolution/conversations/{id}/extract`：加会话锁；调用 FAQ 轨道并统计变更；已留资时调用洞察分析并 `ON CONFLICT (tenant_id, conversation_id)` upsert，仅无瞬时失败时推进 `evolution_analyzed_at / evolution_analyzed_turn`；手动支持 `force` 与 `generateProposalImmediate`（焦点会话立即生成并写审计）；验证：集成脚本或单元测试覆盖重复会话只一行、失败保留旧游标、锁占用返回 `skippedByLock`、无权限与跨租户返回对应状态码
- [x] 3.4 扩展 `admin_faq.rs`：抽取支持选项的分析函数，接受 `trigger_type ∈ {auto_on_resolve, auto_idle_sweep, auto_on_lead, manual_conversation, batch_scan, manual_question, keyword_gap}` 与 `buyer_converted`；自动触发严格遵循平台 / 站点 FAQ 与 `autoTriggerOnResolve` 开关；`auto_idle_sweep` / `auto_on_lead` 无人值守产生的 FAQ 强制待审、绝不自动发布；修订写 `diff_meta_json.buyerConverted`；FAQ 列表返回 `buyerSourced`（批量直接转化判定），待审修订按 `buyerConverted` 降序并返回该标记；更新既有调用方与 `evolution.rs` 调用；验证：`cargo test` 与既有 FAQ 相关脚本通过，集成断言新触发类型、强制待审、买家排序与开关关闭跳过不写任务 / FAQ
- [x] 3.5 在 `evolution.rs` 实现 `POST /api/v1/evolution/proposals/generate`：校验站点属登录者租户、解析生效提示词与站点营销配置、取教学正样本 / 未留资负样本 / 已存在指纹、排 focus 会话、调用 `evolution_coach` 生成、落库 `prompt_optimization_proposals`、写证据与回放、限制 1–3 条默认 2、无样本 / 无提示词 / 模型不可用（手动 503、自动 `aiUnavailable`）语义、评估完成（含零提案与指纹全去重）后标记来源教学洞察 `used_in_proposal`、写审计；验证：集成脚本覆盖正反样本生成、`spontaneous_high_intent` 不进入正样本、焦点例外、重复指纹不创建、洞察消耗与无模型报错不落库
- [x] 3.6 在 `evolution.rs` 实现 `POST /api/v1/evolution/proposals/{id}/ab-test`：租户校验、定位站点当前生效提示词与营销配置、按未编辑 / 编辑值构造草稿（`append_snippet` 在线上字段变化时无损合并、`highIntentKeywords` 与 `first_turn` 首轮回放）、复用 `ai_chat::run_prompt_test` 执行改前 / 改后两次调用并返回 `testMessage / siteName / before / after`，不落库不审计，入口先过计费闸门；验证：集成脚本断言改前基线使用当前生效提示词、改后使用建议值、无状态变更、被拦截租户 403 且零模型调用
- [x] 3.7 在 `evolution.rs` 实现 `POST /api/v1/evolution/proposals/{id}/apply`：单事务按提案 → 站点 → 提示词顺序 `FOR UPDATE`；仅 `pending`；字段校验复用内核；`append_snippet` 按线上最新值 Merge，其他模式字段已变返回 409；支持 `forkSiteExclusive` 在共享模板时派生站点专属模板（新 slug、修订、重绑站点、同站点其他待审 `agent_prompt` 提案改指向副本）或更新原模板版本 + 1 并写 `agent_prompt_revisions`；`site_marketing` 更新站点 `marketing_config_json` 并规范化关键词；写 `prev_snapshot_json`、`applied_value`、`applied_prompt_revision_id`、`reviewed_by / at`、状态 `applied`、采纳前 7 日 `baseline_metrics_json`；提交后写审计并返回补全提案；为 `prompts.rs` 增加事务内生效提示词解析辅助；验证：集成脚本覆盖新版本与修订、共享派生、连续采纳复用派生模板、append Rebase、非法内容拦截且无写入、并发双采纳仅一次成功、跨租户 404、审计记录存在
- [x] 3.8 在 `evolution.rs` 实现 `POST /api/v1/evolution/proposals/{id}/reject` 与 `/rollback`：拒绝仅 `pending`、记录原因 / 审阅人 / 时间并写审计；回滚仅 `applied` 且带快照，事务内对 `agent_prompt` 做字段级恢复（当前值等于采纳值时直接恢复；否则仅允许安全移除 `append_snippet` 片段，其余 409）、对 `agent_prompt_fork` 在派生模板 v1 且未被他站绑定且站点仍绑定时解绑恢复并停用派生模板、否则对派生模板做字段级回滚；`site_marketing` 仅当字段未被后续修改时精确恢复（含关键词数组）；版本 + 1 与修订记录保留 `guardrail_prompt`；状态条件更新防并发并写审计；验证：集成脚本覆盖采纳后回滚、字段被后续修改时 409、派生模板回滚清理、站点营销字段回滚、拒绝后再处理失败、审计记录存在
- [x] 3.9 接入联动与触发：`admin_conversations.rs::resolve_conversation` 后台任务改为调用 `evolution::process_conversation_evolution(..., AutoOnResolve, force=false)`（含计费闸门检查）并保持响应不阻塞；会话详情与线索详情查询并返回 `leadInsight`；线索标记无效、删除、合并后清理不再满足直接转化的洞察；`admin_dashboard.rs` 总览计数增加租户 / 站点过滤的 `pendingPromptProposals` 与 `leadInsightsCount`；`main.rs` 合并 `evolution::router()`，所有 AI 入口与后台路径接入 `billing::assert_ai_features_available`；验证：`cargo build`、`check-tenant-constant.sh` 通过，集成脚本断言 resolve 返回后后台产出洞察、详情字段存在、无效 / 删除 / 合并线索清理洞察、总览计数随提案与洞察变化
- [x] 3.10 更新 `docs/13-系统运行使用手册.md`（进化的管理员使用与审阅流程、开关与 worker 环境变量、权限与计费影响）与 `docs/14-Rust单一后端新架构设计文档.md`（接口清单、worker、锁、闸门、FAQ 联动）；验证：文档中的接口路径、环境变量名、迁移编号与代码一致

## 4. Console 手动移植与角色适配

- [x] 4.1 更新 `apps/console/src/lib/api.ts`：新增 `LeadAttributionType`、`LeadConversationInsight`、`ProposalConversionMetrics`、`PromptOptimizationProposal`、`EvolutionSummaryResponse`、`ProposalAbTestResponse`，扩展 `OverviewCounts`（`pendingPromptProposals`、`leadInsightsCount`）与会话 / 线索详情类型（`leadInsight`）；`lib/faq-types.ts` 增加 `buyerSourced` 与 `buyerConverted`；验证：`npm run typecheck` 通过且字段名与 Rust 返回 JSON 一致
- [x] 4.2 移植 `components/PromptEvolutionTab.tsx` 并适配当前 `apiFetch` / 样式：提示词页 `PromptsPage.tsx` 增加第 4 个标签「留资话术建议」（`editor | playground | revisions | insights`）、URL `?tab=insights&siteId=` 深链与站点同步、待审数量角标、巡检 / 生成 / 双栏 A/B 回测 / 可编辑采纳 / 派生勾选 / 拒绝 / 回滚 / 洞察列表与转化指标全部保留；采纳或回滚后失效提示词、版本与进化相关查询；验证：`npm run typecheck && npm run build` 通过，手测标签切换、深链定位与一次完整回测 / 采纳 / 回滚流程
- [x] 4.3 适配 `components/Layout.tsx` 与 `pages/OverviewPage.tsx`：不合并 main 的 Layout 改动，在当前角色导航中仅对可见提示词页的角色在「提示词管理」项显示 `counts.pendingPromptProposals` 待审角标（`badgeWarn`）；总览页对可访问提示词管理的角色新增「留资话术建议 (N)」卡片并链接 `/prompts?tab=insights`（坐席不展示）；验证：`npm run typecheck && npm run build` 通过，三类角色视图检查角标与卡片可见性
- [x] 4.4 适配 `pages/InboxPage.tsx`、`pages/LeadsPage.tsx` 与 `pages/FaqsPage.tsx`：会话 / 线索详情展示留资洞察卡（归因徽标、转化轮次、策略标签、复盘文案）与「提炼洞察与FAQ」「生成话术建议去审批」按钮，坐席隐藏跳转审批按钮，成功后失效 `evolution-*` / `faqs-*` / `overview-counts` 等查询；FAQ 页增加 `auto_idle_sweep` / `auto_on_lead` 触发标签与「留资买家提问」「留资客户高优提问」徽标；验证：`npm run typecheck && npm run build` 通过，手测管理员与坐席两种视角按钮可见性、FAQ 标签与徽标渲染
- [x] 4.5 更新 `rust/scripts/test_console_pages.py` 中提示词页 / 总览 / FAQ / 角色导航相关断言（若该脚本为静态或 HTTP 检查，补充新标签、卡片、标签文案与坐席不可见提示词入口的检查），并在 `docs/13-系统运行使用手册.md` 补充管理台操作说明（如 3.10 未覆盖）；验证：更新后的测试脚本对本地启动的 Console 与服务通过，`npm run build` 通过

## 5. 自动化测试与门禁补强

- [x] 5.1 新增 `rust/scripts/test_evolution.py`（独立测试库 + Mock OpenAI 兼容供应商 + 启动 `smart-server`，种子两个租户、站点、提示词、营销配置、会话、线索与用户）：第一阶段覆盖自动巡检（`auto_on_lead` 已留资静默、`auto_idle_sweep` 自然完结、开关关闭跳过、强制待审不自动发布、买家 `buyerSourced` / `buyerConverted` 标记与排序）、洞察归因三类、单会话唯一 upsert、游标失败不推进与增量复盘、手动 `extract`（force / immediate）、会话锁 `skippedByLock`、以及 worker 多实例单飞与计费拦截整租户跳过；验证：脚本对测试库运行全部断言通过
- [x] 5.2 扩展 `test_evolution.py` 第二阶段：提案生成（正反样本、焦点会话、自发直留排除、指纹去重、零提案消化洞察、模型不可用手动 503 / 自动退避、自动阈值与每日上限）、A/B 回测（基线 / 草稿、编辑值、append rebase、首轮回放）、采纳（版本与修订、共享派生、连续采纳复用派生模板、兄弟提案改指、非法护栏 / 电话 / 外链 / 长度拒绝、并发 409）、拒绝与回滚（字段级恢复、后续修改冲突、派生模板 v1 清理、站点营销恢复、7 日指标字段）、审计日志断言；验证：脚本全部断言通过且 Mock 供应商调用次数符合闸门与退避预期
- [x] 5.3 更新 `rust/scripts/test_tenant_isolation.py`（带 ID 路由清单加入 10 个 `/api/v1/evolution/*` 路由；双租户互查列表 / 汇总 / 洞察 / 提案 / 生成 / 回测 / 采纳 / 拒绝 / 回滚 / 单会话提炼，跨租户 `siteId` 与资源 ID 均不可读 / 不可改，worker 仅处理自身租户）与 `rust/scripts/test_permission_matrix.py`（`read` 与 `ops:write` 区分、未认证 401、无权限 403、须改密账号拒绝、坐席接口权限与角色导航约束）；验证：两套脚本全部通过，临时移除一处租户过滤或权限检查能使对应断言变红（验证后还原）
- [x] 5.4 更新 `rust/scripts/test_billing_gate.py`：暂停 / 额度用尽 / 到期且拦截开启的租户调用手动巡检、单会话提炼、提案生成、A/B 回测返回 403 `SUBSCRIPTION_REQUIRED` 且模型调用次数为零、无数据写入；后台巡检跳过被拦截租户且恢复 ok 后可继续；汇总 / 列表 / 采纳 / 拒绝 / 回滚等非 AI 操作照常；平台租户免计费放行；验证：脚本全部通过
- [x] 5.5 运行 `cargo test --manifest-path rust/Cargo.toml`、`bash rust/scripts/check-tenant-constant.sh`、`python3 rust/scripts/test_evolution.py`、`python3 rust/scripts/test_tenant_isolation.py`、`python3 rust/scripts/test_permission_matrix.py`、`python3 rust/scripts/test_billing_gate.py` 与既有 FAQ / 对话相关脚本；验证：全部通过并记录结果

## 6. 集成验收

- [x] 6.1 升级演练：构造已应用 `015` 且含种子业务数据的数据库，升级到 `016` 并与全新安装数据库做结构差异比对；在升级后的库上启动旧版二进制做冒烟（既有页面 / 对话 / 计费正常），再切换新版验证迁移幂等；验证：结构差异为零、已有数据行数与内容不变、旧二进制冒烟通过
- [x] 6.2 全量自动化回归：`cargo test --manifest-path rust/Cargo.toml`、`bash rust/scripts/check-tenant-constant.sh`、适用于 saas 分支的 `rust/scripts/test_*.py`（`test_evolution.py`、`test_tenant_isolation.py`、`test_permission_matrix.py`、`test_billing_gate.py`、`test_console_pages.py`、`test_public_contract_snapshot.py`；排除依赖已退役旧栈的遗留脚本：`test_admin_e2e.py` 需 `smart-ai-engine` 容器、`test_faq_portal.py` 需已删除的 `apps/api/tsconfig.json`）、`npm run typecheck && npm run build`；验证：全部通过并保存记录
- [x] 6.3 手工端到端走查并记录：① 管理员在提示词页看到待审角标与「留资话术建议」标签，走通 A/B 回测 → 采纳 → 回滚；② 共享模板派生站点专属并连续采纳两条提案；③ 会话页 / 线索页提炼洞察并跳转审批，坐席视角不显示跳转且访问提示词页被重定向；④ FAQ 页新触发标签与买家徽标、待审修订买家优先；⑤ 暂停租户被计费闸门拒绝、恢复后续费可继续；⑥ 两租户互不可见；验证：逐项记录结果与截图

## Workflow follow-up

- 实现完成并验证后归档本变更，将 `conversation-evolution` 同步为主规格，并合并 `subscription-billing`「后台 AI 闸门」的修改需求；归档前确认 `rust-backend-migration` 等仍在进行的变更不受影响。
- 如后续需要实时推送进化提案变化，可另开变更把进化事件纳入 `realtime.rs` 的租户与受众投递模型。


## Verification record (2026-12-28)

- `bash rust/scripts/check-tenant-constant.sh` — OK (no forbidden `DEFAULT_TENANT_ID` references)
- `cargo test --manifest-path rust/Cargo.toml` — 53 passed, 0 failed（含 evolution_coach 脱敏、护栏、确定性归因与提案单元测试）
- `cargo build --manifest-path rust/Cargo.toml` — OK
- `python3 rust/scripts/test_evolution.py` — ALL EVOLUTION CHECKS PASSED（迁移 016 冒烟、Watchtower 巡检、FAQ 强制待审与买家标记、三类归因洞察、手动提炼 / advisory lock、提案生成 / 指纹去重 / 拒绝、A/B 回测、护栏拦截、共享模板派生、字段级手术回滚与冲突、站点营销回滚、跨租户隔离、计费 AI 闸门、审计、worker 定时巡检）
- `python3 rust/scripts/test_tenant_isolation.py` — ALL TENANT ISOLATION CHECKS PASSED（含新增 10 个 `/api/v1/evolution/*` 路由与跨租户 siteId / 资源 ID 断言）
- `python3 rust/scripts/test_permission_matrix.py` — ALL PERMISSION MATRIX CHECKS PASSED（含 evolution 读写权限、匿名 / 设备令牌 / 待改密账号断言）
- `python3 rust/scripts/test_billing_gate.py` — ALL BILLING GATE CHECKS PASSED（quota_exhausted 下 evolution summary 可读、sweep / proposal generate 返回 403 `SUBSCRIPTION_REQUIRED` 且零模型调用）
- `python3 rust/scripts/test_public_contract_snapshot.py` — PUBLIC CONTRACT SNAPSHOT: ALL PASS (14 contract groups)
- `python3 rust/scripts/test_console_pages.py` — CONSOLE FULL-PAGE REGRESSION: ALL PASS（含总览「AI 自进化闭环」卡片与提示词页「留资话术建议」标签渲染；已移除已退役 `/cli` 路由断言）
- `npm run typecheck && npm run build` — OK
- 迁移幂等：在含数据的测试库上重复执行 `016_conversation_evolution_flywheel.sql` 两次均成功，`schema_migrations` 含 `016`，无重复表 / 索引错误
- 备注：`test_admin_e2e.py`（需已退役 `smart-ai-engine` 容器）与 `test_faq_portal.py`（需已删除 `apps/api/tsconfig.json` 旧栈对拍）在 saas 分支上为既有不可运行遗留脚本，非本次变更引入。
