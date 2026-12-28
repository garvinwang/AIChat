# Design

## Context

动机见 `proposal.md`。本变更的完整产品设计（数据模型 SQL、六个流程、接口清单、行为矩阵、文案）已在 `docs/superpowers/specs/2026-12-28-saas-multi-tenant-platform-design.md` 定稿并经评审，本文件只记录实现层面的关键技术决策与取舍，细节以该文档为准。

现状约束（代码核实）：

- 单一 Rust 后端（`rust/crates/smart-server`，axum + tokio + sqlx），9 个 `admin_*.rs` 控制器约 3.8 万行、82 条管理路由；`DEFAULT_TENANT_ID` 在 100+ 处直接绑定。
- `auth.rs::require_auth` 返回 `Actor { role, scopes, tenant_id, .. }`，角色 CHECK 为三值；`admin_users.username` 全局唯一。
- 公开入口以 `sites.status = 'paused'` 作为唯一停用开关（7 处检查）；`bootstrap` 对 paused 返回最小配置，挂件不挂载。
- `realtime.rs` 的 envelope 无租户字段，19 处 `emit_*` 调用，`handle_socket` 全量转发。
- `ai_gateway.rs::RuntimeResolver::load_tenant(tenant_id)` 已按租户加载供应商与路由并缓存；`log_usage` 以调用方租户写 `ai_usage_logs`。
- 留电卡片已支持 `customFields[{key,label,required}]` 与 `submitText`；`/api/v1/widget/lead` 返回 `confirmText`。
- 迁移器为编译期嵌入的版本链（`MIGRATIONS` 常量），当前到 014。
- 既有测试资产在 `rust/scripts/`（Python E2E：`test_admin_e2e.py`、`test_realtime_ws.py`、`test_public_contract_snapshot.py`、`test_console_pages.py` 等）。

## Goals / Non-Goals

**Goals:**

- 让 3.8 万行管理端代码的租户化是**纯机械替换**（常量 → 登录者租户），不引入"平台管理员看全部"的分支，把跨租户逻辑收敛到唯一的新模块。
- 计费闸门只有**一个写入函数**（状态重算）与**一个检查函数**，所有公开入口复用，避免状态漂移。
- 付款与开通两类"钱相关"操作都是单事务、幂等、带审计。
- 每一步可独立发布；Step 1 是零界面变化的重构。

**Non-Goals:**

- 不做在线支付、通知渠道、自助找回密码、客户多站点引导、BYOK、impersonation、RLS、CLI `customers` 子命令。
- 不重构既有页面的组件结构；新页面复用现有组件与设计令牌。
- 不改变 Nginx 配置。

## Decisions

### D-A · 租户来源：管理端取登录者，公开路径取站点行

**决定**：所有管理端 / CLI 查询的 `tenant_id` 来自 `actor.tenant_id`；公开路径（挂件、独立页、FAQ、资产）来自随站点行一起读出的 `sites.tenant_id`；异步任务来自任务行的 `tenant_id`；平台租户的 AI 供应商回退用显式的 `platform_tenant_id()`。

**理由**：平台角色登录后 `actor.tenant_id` 就是平台租户，既有页面行为与今天完全一致，因此替换是无条件的，可以脚本化完成并用残留门禁兜底。

**备选**：在 `Actor` 上引入 `Scope::All | One(tenant)` 并让每条查询处理"全部"——需要在 3.8 万行里逐条判断，漏一处即泄露，否决。

### D-B · 残留门禁与越权套件作为合并前提

**决定**：新增 `rust/scripts/check-tenant-constant.sh`（允许出现的位置：`migrate/`、`tenant.rs`、`demo.rs` 与对应测试）与 `rust/scripts/test_tenant_isolation.py`（种两个客户租户的全套资源，枚举带 ID 的管理接口互测、列表互查、创建引用互指、WS 互听、自定义域名互抢），两者进 CI 必跑。

**理由**：机械替换的风险不在"改错"而在"漏改"；静态门禁抓源码残留，越权套件抓行为残留，二者互补。路由枚举从 `main.rs::build_router` 的静态表导出，避免手工清单过期。

### D-C · WebSocket 以 envelope 携带租户并在连接侧过滤

**决定**：`RealtimeEnvelope` 增加 `tenant_id`；19 处 `emit_*` 调用显式传入（会话 / 线索 → 站点租户，任务 → 任务租户，新增 `billing` / `platform` 事件显式指定）；`ws_handler` 解析 JWT 后查 `admin_users` 得到租户与角色随连接传递，`handle_socket` 只转发同租户 envelope；`conversation:join` 校验会话归属。

**理由**：过滤放在服务端一处，客户端 `realtime.ts` 零改动；平台事件（申请 / 报告付款 / 暂停）打到平台租户频道，天然只到平台管理员。

**备选**：按站点订阅（客户端只订阅自己的站点）——改动面波及两个页面且仍需服务端校验，收益不大，否决。

### D-D · 服务状态反规范化到 `sites.service_status`，单一写入函数

**决定**：新增 `sites.service_status ∈ {ok, quota_exhausted, expired, suspended}`；所有变更经 `recompute_service_status(tx, tenant_id)`：`tenants.status ≠ active → suspended`，否则按 `subscriptions.status` 映射；对租户全部站点批量更新。公开入口只读站点行，不 join 订阅表。

**理由**：`load_site_by_key` 已经是所有公开入口的唯一入口且一次取行，反规范化后闸门零额外查询；惰性到期评估只在需要翻转时才写。

**备选**：每次入口实时计算（join tenants + subscriptions）——热路径多两次查询且多实例下并发翻转要加锁，否决。

### D-E · 软限额：检查在会话准备，扣减在首次成功回复

**决定**：`assert_chat_available(pool, &site, existing_conversation)` 在 `prepare_chat_session` 执行（读已有会话时一并取 `billed_at, ai_turn_count`）；`try_bill_conversation` 在 `persist_ai_result` 成功路径执行，用 `UPDATE ... WHERE billed_at IS NULL` 保证幂等，单事务内更新计数器、按阈值翻转、重算状态、发事件。已计费旧会话在非 ok 状态下放行但受 `ai_turn_count` 上限约束；平台暂停一律拒绝。

**理由**：失败的模型调用不该让客户付费；已开始的会话按"按会话计费"的承诺不应被切断；`ai_turn_count` 是既有列，上限检查零成本。

**备选**：创建会话时即扣减（硬限额）——实现最简单，但模型失败要回滚计数且会把失败成本转嫁给客户，否决。

### D-F · 后台 AI 闸门放在管理端入口而非网关

**决定**：`assert_ai_features_available(pool, tenant_id)` 在各管理端 AI 入口（知识上传 / 重建、FAQ 生成 / 挖掘 / 候选发布、线索清洗、副驾、质检、提示词联调）调用，非 ok 时 403 `SUBSCRIPTION_REQUIRED` 且不入队；对话场景仍由 D-E 的会话闸门负责。

**理由**：网关不知道会话是否已计费，无法区分"应放行的旧会话"与"应拦截的新会话"；放在入口处语义清晰，验收标准明确："非 ok 租户调用网关 0 次"。

### D-G · AI 供应商回退在解析器层

**决定**：`RuntimeResolver::load_tenant(tenant_id)` 若该租户无启用供应商，则加载平台租户的供应商与默认路由，缓存键带回退标记；`invalidate(tenant_id)` 同时失效回退缓存；`ai_usage_logs` 仍记调用方租户（`build_ai_payload.tenantId` 改为站点租户）。

**理由**：一处改动覆盖对话与全部后台 AI 场景；为客户未来自带密钥（BYOK）留好口子——租户一旦有自己的供应商即优先使用。

### D-H · 申请复用留电卡片，以渠道区分

**决定**：平台站点的 `leadFormConfig` 增加 `channel = 'saas_apply'`、`requirePhone`、`title`；`/api/v1/widget/lead` 在 `captureChannel = 'saas_apply'` 且站点属平台租户时，先走既有线索落库与确认消息，再 upsert `saas_applications`（开放状态手机号部分唯一索引保证去重）。

**理由**：挂件已有自定义字段渲染与提交逻辑，前端改动只有三个字段；申请同时出现在平台官网的会话与线索池，销售在不打开新页面的情况下也能看到。

**备选**：独立公开申请页 `/apply`——与用户"在聊天窗里填"的要求不符，且多一套页面与防刷，否决。

### D-I · 开通为单事务，复用既有默认值逻辑

**决定**：`activate_application` / `create_customer_manual` 在一个事务内：建租户 → 建订阅（含谈定年费条款）→ `provision_site`（从 `admin_sites::create_site` 抽出的默认值与 INSERT）→ 复制内置提示词（复用 `builtin_prompt_seeds()` 结构体）→ 建 `tenant_owner`（`must_change_password = true`）→ 回写申请；以申请行 `FOR UPDATE` 做幂等锁；初始密码 10 位随机只在响应里返回一次。

**理由**：不复制站点默认值逻辑，避免两份默认值漂移；回滚语义靠数据库事务而非补偿。

### D-J · 订单确认的生效规则集中在 `confirm_order`

**决定**：`confirm_order(tx, order, admin)` 按 `kind` 分支：`renewal` 以 `max(NOW(), period_end)` 起算 12 个月并把本期额度设为每年包含会话量，若旧 `period_start IS NULL`（首次转正式）则加上剩余免费次数；`quota_pack` 只加本期额度；`trial_extension` 推迟试用到期；之后统一 `recompute_service_status`、发 `billing:updated`、写审计。

**理由**：钱的语义只在一个函数里表达，测试矩阵明确（三种 kind × 试用 / 正式 × 首次 / 非首次）。

### D-K · 客户列表聚合用单条 SQL + 15 秒轮询，WS 只做提醒

**决定**：`GET /api/v1/platform/customers` 用 CTE 一次性聚合订阅、会话计数（今日 / 7 日 / 累计）、今日 Token、站点遥测、成员数与最近订单；前端 15 秒轮询（页面不可见时暂停）；新申请、报告付款、暂停等以 WS 平台事件驱动角标。

**理由**：客户数量级为百到千，单条聚合查询足够；WS 触发全表刷新会让每次访客对话都变成一次重查，不划算。

### D-L · 挂件留言模式由服务端驱动

**决定**：`bootstrap` 在非 ok 时返回**完整配置**加 `aiEnabled: false`、`serviceStatus`、`noticeText`、`leadCaptureEnabled`；新版挂件据此进入留言模式（挂载、显示提示、禁用输入、提供留电入口）；旧版缓存 SDK 忽略新字段照常挂载，发送时收到 403 文案。

**理由**：SDK 有 5 分钟缓存且客户站点不会同步升级，服务端驱动保证升级窗口内的行为可接受；`leadCaptureWhenSuspended = false` 时退回现有 paused 行为。

### D-M · 迁移 015 纯增量，现有数据自动成为平台租户

**决定**：`015_saas_multi_tenant.sql` 只做加列、放宽 CHECK、建新表与新索引；现有默认租户 `kind = 'platform'`，现有管理员即平台角色；无数据回填。

**理由**：迁移器在服务启动时幂等执行，增量变更可在生产库副本上先验证；平台管理员体验零变化。

## Risks / Trade-offs

- [机械替换漏改导致跨租户泄露] → 残留门禁 + 越权套件 + 代码评审清单三重兜底；Step 1 单独发布并观察。
- [软限额在并发下少量超额] → 接受；超额上界为并发首条消息数，平台可用每日会话上限兜底。
- [旧会话续聊被滥用成长会话] → `ai_turn_count` 上限（默认 50，可配）+ 既有每访客每分钟 35 条限流。
- [静态收款码需人工核对，客户半夜付款要等确认] → 订单页提供订单号、金额、付款备注；报告付款实时角标；这是用户明确选择的 v1 方案。
- [客户点"已付款"但未付] → 报告不改变服务状态，只有平台确认才生效；无风险只有打扰。
- [反规范化状态漂移] → 单一写入函数 + `reconcile` 按明细重算 + 惰性到期评估兜底。
- [客户自助绑定自定义域名触发证书签发] → 既有功能；域名全局唯一、禁止管理台域名、归属校验进越权套件。
- [`tenant_agent` 拥有 `ops:write` 可经 API 修改知识库] → 仅限本租户数据，界面不暴露；租户敏感操作额外要求 owner；v1 接受，后续可引入细粒度权限域。
- [WS 解析 JWT 后需查库得到租户] → 仅在握手时一次查询，可随连接缓存；连接断开即释放。

## Migration Plan

1. **Step 1（重构，零界面变化）**：角色 CHECK 放宽、`tenant.rs`、全部租户绑定替换、WS 过滤、供应商回退、Host 分流、任务租户、残留门禁、越权套件。发布后平台管理员所有页面行为不变。
2. **Step 2（计费基座）**：迁移 015 其余部分、`billing.rs` 状态机 / 闸门 / 扣减 / 对账、后台 AI 闸门、惰性到期、worker sweep、公开接口新字段与新 403 码。此时平台租户不受闸门影响（无订阅行即跳过）。
3. **Step 3（申请与客户运营）**：`saas.rs`、`admin_platform.rs`、挂件申请表单字段、平台设置与收款码、客户列表 / 详情 / 申请三页、WS 平台事件。
4. **Step 4（客户视角）**：角色导航、路由守卫、强制改密、`/billing`、`/team`、横幅、单站点默认选中、三步上线、登录页品牌。
5. **Step 5（留言模式与收尾）**：挂件与独立页留言模式、契约快照更新、全量回归、文档。

**回滚**：每步独立可回退；Step 1–2 不改变任何客户可见行为；Step 3–5 的新页面受角色保护，回退只需回退对应发布；迁移 015 为纯增量，回退代码无需回退 schema（新列有默认值，新表无人读）。

## Open Questions

- 客户列表是否在客户数超过约两千时改为物化 / 定时预聚合——当前规模不需要，规模变化时再定。
- 越权套件的路由枚举是否改为从 axum Router 导出（需给 axum 打补丁或自建路由表）——先以 `build_router` 旁的静态清单实现，等 Rust 侧有稳定导出方式再切换。
- `platform_settings` 是否做进程内缓存——实现者按读频率决定，接口不变。
