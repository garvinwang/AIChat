# Design

## Context

动机见 `proposal.md`。本变更的完整产品设计（数据模型 SQL、流程、接口清单、行为矩阵、权限矩阵、验收标准）以 `docs/superpowers/specs/2026-12-28-saas-multi-tenant-platform-design.md`（评审修订版）为准，本文件只记录实现层面的关键技术决策与取舍。

现状约束（代码核实）：

- 单一 Rust 后端（`rust/crates/smart-server`，axum + tokio + sqlx）；`DEFAULT_TENANT_ID` 在 100+ 处直接绑定；9 个 `admin_*.rs` 约 3.8 万行，其中 `cli_auth.rs` 与 `admin_releases.rs` 承载 CLI 配对 / 设备 / 发布 / 系统热更。
- `auth.rs::require_auth` 同时接受管理员 JWT 与 CLI 设备令牌（`omd_dev_`），返回 `Actor { role, scopes, tenant_id, .. }`；角色 CHECK 为三值；`admin_users.username` 全局唯一。
- 公开入口以 `sites.status = 'paused'` 作为唯一停用开关（7 处检查）；`bootstrap` 对 paused 返回最小配置；`widget_stream.rs` 以请求头中是否带有后台凭据（`has_admin_backstage_auth`）决定"预览"模式。
- `realtime.rs` 的 envelope 无租户字段，19 处 `emit_*` 调用，`handle_socket` 全量转发。
- `ai_gateway.rs::RuntimeResolver::load_tenant(tenant_id)` 已按租户加载供应商与路由并缓存；`log_usage` 以调用方租户写 `ai_usage_logs`。
- 留电卡片已支持 `customFields[{key,label,required}]`；`/api/v1/widget/lead` 的 `capture_channel` 落库受 CHECK 约束。
- 迁移器为编译期嵌入的版本链（`MIGRATIONS` 常量），当前到 014；前端三端静态产物由 `/data/releases/<target>/current` 提供，Nginx 模板含专用部署代理 location。
- 既有测试资产在 `rust/scripts/`（Python E2E）。

## Goals / Non-Goals

**Goals:**

- 让保留的管理端代码的租户化是**纯机械替换**（常量 → 登录者租户），跨租户逻辑收敛到唯一的新模块。
- 账期与流水是账本，订阅计数与站点状态只是投影；服务状态只有**一个判定函数**，每次准入以数据库当前时间重新评估。
- 权限只有两个谓词：`require_platform_ops`（运营资格）与 `require_tenant_owner`；设备凭据不再进入鉴权链。
- 付款确认与开通两类"钱相关"操作都是单事务、幂等、带审计、提交后才发事件。
- CLI 退役先建替代（CI 制品发布、主题目录接口）再拆除，拆除后服务端没有任何部署通道。
- 每一步可独立发布；Step 1 完成后平台业务可用且客户开通默认关闭。

**Non-Goals:**

- 不做在线支付、通知渠道、自助找回密码、客户多站点引导、BYOK、impersonation、RLS。
- 不保留任何形式的 CLI（含平台内部），不提供隐藏管理通道。
- 不重构既有业务页面的组件结构；不改变公开业务域名分流（只去掉部署代理）。

## Decisions

### D-A · 租户来源：管理端取登录者，公开路径取站点行

**决定**：管理端查询的 `tenant_id` 来自 `actor.tenant_id`；公开路径来自随站点行读出的 `sites.tenant_id`；异步任务来自任务行；平台供应商回退用显式 `platform_tenant_id()`。

**理由**：平台角色登录后 `actor.tenant_id` 就是平台租户，既有页面行为不变，替换可脚本化并由残留门禁兜底。

**备选**：`Scope::All | One(tenant)` 让每条查询处理"全部"——3.8 万行逐条判断，漏一处即泄露，否决。

### D-B · 门禁与两套测试作为合并前提

**决定**：`check-tenant-constant.sh`（常量白名单目录）+ `test_tenant_isolation.py`（两租户互测）+ `test_permission_matrix.py`（六种身份 × 运营接口 / 业务接口 / WS 的允许与拒绝）进 CI 必跑；路由枚举从 `build_router` 旁的静态清单维护。

**理由**：机械替换的风险在"漏改"；静态门禁抓源码残留，两套行为测试分别抓跨租户泄露与授权缺口。

### D-C · 鉴权链：一个谓词判定运营资格，设备令牌直接 401，改密限制在鉴权层实施

**决定**：
- `require_auth` 删除 CLI 设备分支：`omd_dev_` 令牌一律 401；`role_to_scopes` 不再输出 `web:deploy`。
- `require_platform_ops(state, headers, ip)`：要求 `actor_type = admin`、账号启用、`must_change_password = false`、租户 `kind = platform`、角色 ∈ {`super_admin`, `ops`}。
- `require_tenant_owner`：客户租户内角色为 `tenant_owner`；平台角色操作平台租户不受限。
- 须改密账号：在鉴权层按路由允许清单放行 `/auth/me`、`/auth/password`、`/auth/logout`，其余 403 `PASSWORD_CHANGE_REQUIRED`；WS 握手同样拒绝。
- 迁移 015 附带数据语句：`cli_devices → revoked`、`cli_pairing_codes(pending) → expired`；表与审计保留。

**理由**：授权在服务端一处判定，前端只负责隐藏入口；设备退役用数据语句而非删表，历史可审计。

### D-D · WebSocket：租户 + 受众谓词 + 连接失效

**决定**：`RealtimeEnvelope` 增加 `tenant_id` 与 `audience ∈ {tenant, platform_ops}`；`ws_handler` 解析 JWT 后查 `admin_users` 得到租户、角色、改密标记，拒绝不满足条件的握手，并把连接登记到按 `admin_user_id` 索引的注册表；投递条件为 `env.tenant_id == 连接租户 && (audience == tenant || 连接具备运营资格)`；账号被禁用 / 重置密码 / 降级时关闭该用户全部连接；客户账单事件只含 `refresh` 提示。`conversation:join` 校验会话归属。

**理由**：服务端过滤，`realtime.ts` 零改动；受众谓词让平台坐席即使连上也收不到运营事件；连接失效避免"已连接的旧权限继续收事件"。

### D-E · 账本：账期 + 不可变流水，投影只读

**决定**：
- `billing_periods`（试用 / 正式，左闭右开，`quota_total` 可空 = 不限，`source_order_id` 唯一且非空于正式期，同租户不重叠，锁订阅行后排期）与 `billing_usage`（`conversation_id` 主键，`(tenant_id, period_id)` 复合外键指向账期）为权威；`subscriptions` 的用量 / 状态字段与 `sites.service_status` 为投影。
- `evaluate_service_status(tx, tenant_id, at = DB NOW())`：租户非 active → `suspended`；无覆盖 `at` 的账期 → `expired`；有限额度且该期流水数 ≥ 额度 → `quota_exhausted`；否则 `ok`。不读投影作判定依据。
- `recompute_service_status(tx, tenant_id)` 只负责把判定结果同步到订阅投影与全部站点；建站、权益变更、跨账期、暂停恢复、每次记账后调用。
- 客户缺订阅行 → 准入拒绝 + `tracing::error!` 告警，不当作免费。

**理由**：投影会漂移且无法表达"提前续费的下一期"，以账期为权益单位可自然处理排期、到点切换与先耗尽再到期；流水不引用可级联删除的站点 / 会话，删站不毁账。

**备选**：只用订阅计数器 + 惰性过期翻转——无法按账期归属与审计，跨期回包归属错误，否决。

### D-F · 准入与记账：准入定时账期，记账在持久化事务内

**决定**：
- `assert_chat_available(pool, site, existing_conversation)` 每次调用都执行 D-E 的判定（含预约账期到点、先耗尽再到期），通过后返回本次请求的 `(tenant_id, period_id)` 随 `ChatSession` 带入流式 / 非流式路径；旧会话续聊规则、`ai_turn_count` 上限、每日上限在此函数内实现。
- `persist_ai_result` 改为接收事务与显式结果分类（`Success | Degraded | Failed | NonModel`）：按"订阅 → 会话"固定顺序加锁，写消息、更新会话；仅 `Success` 执行 `INSERT billing_usage ... ON CONFLICT (conversation_id) DO NOTHING RETURNING period_id`，首次插入时写会话 `billed_at` 并更新该账期用量投影；同事务 `recompute`；提交后才发 WS / `done` / 成功响应。
- 流式 `delta` 片段不是结算信号；模型调用期间不持有数据库锁。

**理由**：失败与降级不应让客户付费；幂等靠主键冲突而非先查后写；跨期回包归准入期避免"上一期的回复吃掉新一期额度"。

### D-G · 沙盒只走已认证的预览入口

**决定**：新增 `/api/v1/sandbox/chat/stream`（与非流式对应接口）：要求 `require_auth` 通过、账号已改密、站点属于登录者租户、服务状态 ok；由服务端写 `is_sandbox = true`。公开接口 `widget_stream` 不再读取后台凭据、拒绝接续 `is_sandbox` 会话；预览接口拒绝把普通会话当作预览目标。`SandboxPage` 切换到新接口；原 `is_admin_preview` 暴露的 `handoffReason / toolCalls / prompt` 字段只在预览接口返回。

**理由**：按请求头"看起来像管理员"来免计费可被伪造或被 Cookie 意外触发；把预览收敛到独立入口后边界清晰，越权套件可断言。

### D-H · 后台 AI 闸门在入口与 worker 两处评估

**决定**：`assert_ai_features_available(tx, tenant_id)` 以 D-E 判定为基础：`suspended`（手动暂停）始终拒绝；`quota_exhausted / expired` 在 `blockBackendAiWhenSuspended` 开启时拒绝；在管理端 AI 入口（拒绝时 403 `SUBSCRIPTION_REQUIRED` 且不入队）与 worker 实际调用模型前（以受控原因失败）各调用一次，不依赖任一站点的投影值。

**理由**：任务可能在排队期间遇到暂停；入口拦截避免无谓入队，worker 拦截避免绕过。

### D-I · AI 供应商回退在解析器层

**决定**：`RuntimeResolver::load_tenant` 在租户无启用供应商时回退加载平台租户供应商与默认路由（缓存键带回退标记），`invalidate` 同时失效；`ai_usage_logs` 记调用方租户。

**理由**：一处改动覆盖对话与全部后台 AI 场景，并为 BYOK 留口子。

### D-J · 申请：动作在请求层，落库仍用既有渠道值

**决定**：`/api/v1/widget/lead` 的请求解析器接受 `captureChannel = 'saas_apply'`，随后校验 `site.tenant_id` 为平台租户且 `site.id == settings.applySiteId` 才创建申请；两种路径的线索都以 `inline_card` 落库，不扩展 `leads.capture_channel` CHECK；申请通过 `saas_applications.lead_id` 关联线索。

**理由**：不动既有 CHECK 约束与历史数据；只有指定官网入口能灌入申请队列。

### D-K · 开通事务复用既有默认值，并创建首个账期

**决定**：`activate_application` / `create_customer_manual` 单事务：租户（`name = 企业名称`）→ 订阅（含年费条款）→ 首个试用账期 → `provision_site`（从 `admin_sites::create_site` 抽取）→ 复制内置提示词 → `tenant_owner`（`must_change_password = true`）→ `recompute`（零额度 → `quota_exhausted`）→ 官网来源回写申请 → 审计；申请行 `FOR UPDATE` 做幂等锁；`SAAS_ACTIVATION_ENABLED`（默认 false）关闭时拒绝开通与 `apply-lead-form`。

**理由**：不复制站点默认值；开通即有账期，投影从一开始就由判定函数生成。

### D-L · 订单确认只改事实，再重算

**决定**：`confirm_order(tx, order, admin)`：锁订阅与订单；状态机只允许 `paid_reported → paid`（重复返回原结果，`cancelled` → 冲突）；`renewal` 用订单快照排期——首次转正式：结束试用账期、建首年账期（额度 = 快照额度 + 当时未用试用次数，不限保持不限）、在途试用消费提交时在订阅锁内按最终试用流水校正赠送；后续：`starts_at = max(到账时刻, 已付正式账期最晚 ends_at)`；`quota_pack / trial_extension` 要求 `target_period_id` 属于同一租户，分别只加该期额度 / 只延长有限期试用；之后 `recompute`，提交后发 `billing:updated`。`uq_open_renewal`（`kind = renewal AND status IN (pending_payment, paid_reported)`）兜底并发下单。

**理由**：钱的语义集中在一个函数；"提前续费不动本期""手动暂停不因到账解除""过期加额度不延长"都由"只改事实 + 统一判定"自然成立。

### D-M · 挂件与独立页按会话恢复

**决定**：`bootstrap.aiEnabled` 只表示可否新开对话；`GET /api/v1/widget/conversations/{id}/messages` 校验站点、会话与 `syncToken` 后返回 `canContinue`（已记账、未达上限、非平台暂停、站点未暂停）；挂件有本地会话时先同步再决定恢复输入或进入留言模式；对话 403 只禁用被拒会话的输入；`chat-page.js` 复用同一语义，SSR 在禁止新建时首屏显示留言提示；`leadCaptureWhenSuspended` 只控制留电卡片，不影响合法续聊。

**理由**：凭 URL 或本地会话 ID 放行会被伪造；由服务端在同步接口给出唯一裁决，两端行为一致。

### D-N · CLI 退役：先建替代，再拆除

**决定**（顺序即任务顺序）：
1. CI 制品发布：流水线构建版本化 Rust 镜像与 Console / widget / FAQ 主题制品，写入 `/data/releases/<target>/staging/<version>/`，校验（SHA-256、冒烟）后原子切换 `current` 软链；镜像内置默认制品，首启若 `current` 不存在则物化，保证空卷首启可服务；提供回滚脚本切回上一相容版本。
2. `GET /api/v1/faq/themes`（已认证、`read`，仅主题元数据）替代 `/releases/faq-portal/themes`，`SiteFaqPortalTab` 与 `FaqsPage` 迁移。
3. 拆除：不注册 `/api/v1/cli/*`、`/api/v1/releases*`、`/api/v1/system/*`；删除 `cli_auth.rs` 与 `admin_releases.rs` 的发布 / 系统处理函数；`require_auth` 拒绝设备令牌；移除 `/cli` 路由与 `CliReleasePage`、设备角标；移除 `apps/cli`、`skills/smart-admin` 与相关 npm 脚本；Nginx 模板删除 `/api/v1/releases/deploy`、`/api/v1/system/deploy` 两个专用 location。
4. 迁移 015 的数据语句撤销设备与待配对记录；`web_releases` / `cli_devices` / `cli_pairing_codes` 表与审计保留。

**理由**：拆除前先让发布与主题选择有替代路径，避免团队失去发布能力；服务端不保留任何部署入口是用户明确的产品边界（D18）。

**备选**：CLI 仅平台保留——与 D18 冲突，否决。

### D-O · 迁移 015 一次完整交付，开通默认关闭

**决定**：015 包含设计文档全部表、索引、约束（含 `billing_periods`、`billing_usage`、`payment_orders.target_period_id`、`uq_open_renewal`、`uq_initial_trial`）与设备撤销数据语句；登记后不再追加。`SAAS_ACTIVATION_ENABLED` 默认 false，待全部 API / WS / worker 实例支持多租户、账期与新授权后再打开。

**理由**：分批 DDL 会让"全新安装"与"原地升级"的结构分叉；开通开关把"代码就绪"与"对外营业"解耦。

## Risks / Trade-offs

- [机械替换漏改导致跨租户泄露] → 残留门禁 + 越权套件 + 权限矩阵套件 + 评审清单；Step 1 单独发布。
- [软限额在并发下少量超额] → 接受；上界为并发首条消息数，可用每日会话上限兜底。
- [旧会话续聊被滥用] → `ai_turn_count` 上限（默认 50，可配）+ 每访客每分钟 35 条限流；平台暂停不豁免。
- [首次转正式时在途试用消费] → 提交时在订阅锁内按最终试用流水校正首年赠送，不重复结转。
- [CLI 退役影响运维习惯] → 先建 CI 制品发布与回滚并演练空卷首启，再拆除；`docs/15` 同步。
- [设备撤销影响仍在运行的旧实例] → 015 在新版本启动时执行，与切流同属一次切换；旧实例按蓝绿摘除。
- [客户缺少订阅被误判免费] → 判定函数显式拒绝并告警，越权 / 计费套件覆盖。
- [`tenant_agent` 拥有 `ops:write` 可经 API 修改知识库] → 仅限本租户数据；租户敏感操作要求 owner；v1 接受。

## Migration Plan

1. **Step 1 · 完整扩表、隔离与 CLI 退役**：完整 015、租户绑定、鉴权链与运营资格、WS 过滤与连接失效、供应商回退、Host 分流、任务租户、CI 制品发布 → 主题目录接口 → 拆除 CLI 与在线发布 → 撤销设备 → 切换网关；摘除旧 API / WS / worker 实例；开通开关保持关闭。
2. **Step 2 · 账期、流水与闸门**：直接使用已登记的 015；判定函数、准入、事务内记账、沙盒预览接口、后台 AI 闸门、`canContinue`、worker 扫描、对账与按账期调整。
3. **Step 3 · 申请与开通 + 平台客户运营**。
4. **Step 4 · 客户视角**。
5. **Step 5 · 按会话恢复、留言模式、契约与全量回归**；确认所有实例支持多租户、账期与新授权后启用生产开通。

**回滚边界**：以租户隔离能力为界，不承诺回滚到任意历史版本；首个客户创建后只允许回滚到满足"多租户 + 账期 + 新授权且不会重新启用 CLI"的相容版本，无相容版本则关闭开通与相关写入、保留账本并前向修复；禁止把流量切回旧单租户服务。

## Open Questions

- 制品发布流水线落在哪个 CI runner / 是否需要独立发布机——接口（staging → verify → switch）已定，承载方式由实现者按现有 CI 决定。
- 客户列表在客户数超过约两千时是否改为预聚合——当前规模不需要。
- 越权套件的路由枚举是否改为从 axum Router 导出——先以静态清单实现。
- `platform_settings` 是否做进程内缓存——接口不变，实现者按读频率决定。
