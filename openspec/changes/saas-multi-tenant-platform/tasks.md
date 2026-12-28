# Tasks

## 1. 准备与门禁脚手架

- [ ] 1.1 从 `feat/rust-backend-migration-2` 新建分支 `feat/saas-platform`，确认工作区干净，记录基线：`cargo test`、`npm run typecheck && npm run build`、`bash rust/scripts/run_p1_e2e_all.sh` 全部通过
- [ ] 1.2 新增 `rust/scripts/check-tenant-constant.sh`（`DEFAULT_TENANT_ID` 仅允许出现在 `migrate/`、`tenant.rs`、`demo.rs` 及其测试），接入 `.github/workflows/ci.yml`；验证：临时在某 `admin_*.rs` 加一处引用时脚本失败并打印文件与行号，还原后通过
- [ ] 1.3 新增 `rust/scripts/test_tenant_isolation.py` 骨架：种两个客户租户 A/B（站点、知识源、FAQ、关键词、提示词、流程、连接器、会话、线索、任务、用户、自定义域名各一）、维护带 ID 的管理路由清单、提供"以 X 身份请求并断言"的辅助函数；验证：脚本对空库运行通过全部"自租户可见"正向用例
- [ ] 1.4 新增 `rust/migrations/015_saas_multi_tenant.sql`（`tenants` 加 kind/status/联系方式/备注/来源申请等列；`admin_users` 放宽 role CHECK 为五值并加 `must_change_password`；`sites.service_status`；`conversations.billed_at / subscription_id / is_sandbox`；新表 `subscriptions`、`payment_orders`、`saas_applications`、`platform_settings` 及索引与部分唯一索引）并注册到 `MIGRATIONS`；验证：对空库与现网 schema 快照各执行一次，`schema_migrations` 含 015，二次执行幂等，现有租户 `kind = 'platform'`

## 2. Step 1 — 租户绑定与隔离（重构，零界面变化）

- [ ] 2.1 `auth.rs`：`role_to_scopes` 增加 `tenant_owner = read, ops:write, auth:admin, billing` 与 `tenant_agent = read, ops:write`；新增 `is_platform_staff(actor)`（平台角色且租户 kind=platform，或平台租户的 cli_device）、`require_platform`、`require_tenant_owner`；验证：单元测试覆盖五种角色的权限域与平台判定（含平台租户 CLI 设备放行、客户角色拒绝）
- [ ] 2.2 新增 `tenant.rs`：`platform_tenant_id()`、`tenant_of(actor)`、`recompute_service_status(tx, tenant_id)`（本步先实现 `tenants.status ≠ active → suspended`，其余映射在 3.1 补齐）；验证：单元测试 suspended 映射并对租户全部站点生效
- [ ] 2.3 管理端租户绑定替换（一）：`admin_core.rs`、`admin_dashboard.rs`、`admin_conversations.rs` 中所有 `DEFAULT_TENANT_ID` 绑定改为 `actor.tenant_id`（含 INSERT 的 tenant_id 与入队任务的 tenant_id）；验证：残留门禁对这三个文件通过，`test_admin_e2e.py` 相关用例通过
- [ ] 2.4 管理端租户绑定替换（二）：`admin_sites.rs`、`admin_misc.rs`、`admin_knowledge.rs`、`admin_faq.rs`、`admin_aiops.rs` 同上；验证：残留门禁通过，`test_console_pages.py`、`test_knowledge_search.py` 通过
- [ ] 2.5 管理端租户绑定替换（三）：`admin_releases.rs`、`cli_auth.rs` 同上；在路由层为 CLI 配对/设备、`/releases*`、`/system/*`、`/ai/providers*`、`/ai/routes*`、`/ai/policy`、`/cli/skill-*`、`/sites/demo*` 加 `require_platform`；验证：客户角色访问上述接口 403 的用例进入越权套件并通过，`test_cli_full.py` 通过
- [ ] 2.6 公开路径改取站点租户：`widget.rs`（`prepare_chat_session` 及 `model_policy_json` 读取）、`widget_stream.rs::build_ai_payload`、`widget_lead.rs`、`widget_sync.rs`、`chat_page*.rs`、`faq_public.rs`、`faq_portal.rs`（`resolve_site_by_host` 改为全平台按域名查 `site_faq_domains` 再取站点）、`site_assets.rs`、`leads.rs`；验证：残留门禁通过；`test_widget_lead.py`、`test_faq_portal.py`、`test_chat_page.py`、`test_handoff_sync.py` 通过；新增用例——两租户各自域名 Host 访问只返回本站点内容
- [ ] 2.7 `realtime.rs`：`RealtimeEnvelope` 增加 `tenant_id`，19 处 `emit_*` 调用传入租户（会话/线索→站点租户，任务→任务租户）；`ws_handler` 解析 JWT 后查 `admin_users` 取租户与角色随连接传递；`handle_socket` 只转发同租户 envelope；`conversation:join` 校验会话归属；新增 `emit_billing_updated(tenant_id, payload)` 与 `emit_platform_event(payload)`；验证：`test_realtime_ws.py` 通过，越权套件"WS 互听"用例通过
- [ ] 2.8 `ai_gateway.rs`：`RuntimeResolver::load_tenant` 在租户无启用供应商时回退加载平台租户供应商与默认路由（缓存键带回退标记），`invalidate(tenant_id)` 同时失效回退缓存；验证：集成测试——客户租户站点对话成功，`ai_usage_logs` 该记录 tenant_id 为客户租户
- [ ] 2.9 异步任务携带租户：三处 `INSERT INTO async_jobs`（`admin_core` / `admin_faq` / `admin_knowledge`）写入登录者租户并把 `tenantId` 放入 payload；`jobs_queue.rs` 分发与各 `dispatch_*` 从任务行取租户用于供应商解析、日志与审计；验证：客户租户触发知识重建，任务完成后用量日志归属客户租户
- [ ] 2.10 `admin_core.rs` users_*：按登录者租户过滤；角色授予规则（平台角色只能授平台角色、客户角色只能授客户角色）；不能停用/降级自己与最后一个 owner；`must_change_password` 透出；验证：越权套件"用户互查"用例与角色授予拒绝用例通过
- [ ] 2.11 越权套件补全并接入 CI：列表互查（总览、会话、线索、知识、FAQ、关键词、提示词、流程、连接器、任务、用户、审计）、创建时引用对方 ID、`tenant_agent` 访问 owner 限定接口 403、自定义域名互抢 400、客户角色访问平台接口 403、WS 互听；验证：套件全绿；手工临时去掉任一处租户过滤后套件变红（验证一次后还原）
- [ ] 2.12 Step 1 回归：`cargo test`、全部 `rust/scripts/test_*.py`、`npm run typecheck && npm run build`；验证：平台管理员逐页手工冒烟（总览/会话/线索/站点/沙盒/知识/FAQ/关键词/提示词/流程/模型/质检/用户/CLI 发布）行为与基线一致

## 3. Step 2 — 订阅计次与闸门

- [ ] 3.1 `billing.rs`：`recompute_service_status` 完整映射（`tenants.status`、`subscriptions.status/suspension_reason` → ok / quota_exhausted / expired / suspended，批量更新租户全部站点）；验证：单元测试覆盖状态机全部迁移边
- [ ] 3.2 `assert_chat_available(pool, site, existing_conversation)`：站点自暂停 → `SITE_PAUSED`；惰性到期翻转；平台暂停 → `TENANT_SUSPENDED`（新旧会话一律）；额度用尽/到期 → 新建或未计费会话 `QUOTA_EXHAUSTED`/`SUBSCRIPTION_EXPIRED`，已计费旧会话放行但 `ai_turn_count ≥ maxAiTurnsWhenSuspended` 后拒绝；每日上限 → `DAILY_LIMIT_REACHED`；接入 `prepare_chat_session`（读已有会话时一并取 `billed_at, ai_turn_count`）与 `admin_misc.rs::chat`；验证：新增 `rust/scripts/test_billing_gate.py` 覆盖四种 403 码、旧会话放行、上限拦截、平台暂停熔断、客户自暂停仍为 `SITE_PAUSED`，且拒绝时不产生模型调用
- [ ] 3.3 `try_bill_conversation` 接入 `persist_ai_result` 成功路径：`UPDATE ... WHERE billed_at IS NULL` 幂等、计数器加一、达阈值翻转、重算状态、发 `billing:updated`；沙盒判定（请求带后台鉴权且解析出的 Actor 属站点租户）写入 `is_sandbox`；验证：首条成功回复扣 1、重复持久化不重复扣、沙盒与平台租户不扣
- [ ] 3.4 `assert_ai_features_available(pool, tenant_id)` 接入后台 AI 入口（知识源上传后的向量化与重建、FAQ 单篇/批量/挖掘生成、候选发布入库、线索单条/批量/提交时清洗、坐席副驾、会话即时与批量质检、提示词联调），非 ok 时 403 `SUBSCRIPTION_REQUIRED` 且不入队；读取设置 `blockBackendAiWhenSuspended`（设置行为空时取默认值）；验证：非 ok 租户逐一调用各入口均 403 且 `ai_usage_logs` 无新增；开关关闭时放行
- [ ] 3.5 到期扫描：`run_worker_loop` 的 sweep 增加每日一次 `billing_expiry_sweep`（翻转无流量租户并发平台事件）；验证：把某租户试用到期时间设为过去且不发请求，扫描后状态为 expired
- [ ] 3.6 公开接口新字段：`bootstrap` 在非 ok 时返回完整配置 + `aiEnabled:false / serviceStatus / noticeText / leadCaptureEnabled`（`leadCaptureWhenSuspended=false` 时退回 paused 最小配置）、`ping` 返回 `serviceStatus`、`chat_page_render` 非 ok 时渲染留言模式页数据；`/api/v1/auth/me` 扩展 `tenant{id,kind,name} / mustChangePassword / billingStatus / billingWarning`；验证：`test_public_contract_snapshot.py` 更新快照并通过，`test_chat_page.py` 新增留言模式用例
- [ ] 3.7 `billing_summary(tenant_id)`（状态、额度、到期、预警级别、Token、近 30 日趋势）、`quota_adjust`（必填原因、审计、调整后恢复）、`reconcile_subscription`（按 `conversations.billed_at` 重算）、`suspend/resume` 及接口 `GET /api/v1/billing/summary`、`POST /api/v1/platform/customers/{tenantId}/quota-adjust|reconcile|suspend|resume`；验证：集成测试——调整后恢复、对账修正计数器、暂停恢复映射正确、缺原因被拒
- [ ] 3.8 Step 2 文档：`docs/14-Rust单一后端新架构设计文档.md` 增补"租户与服务状态"小节（状态机图、闸门位置、四个 403 码、后台 AI 闸门）；验证：文档中的状态值与原因码与代码一致

## 4. Step 3 — 申请、开通与平台客户运营

- [ ] 4.1 `saas.rs::handle_saas_apply` 接入 `widget_lead.rs`（仅平台租户站点生效、手机号规范化、同手机号 10 分钟限流、开放状态手机号去重 upsert 并累加提交次数、已开通手机号提示直接登录、关联 lead/conversation、确认文案取设置、发 `application:created`）；验证：新增 `rust/scripts/test_saas_application.py`——首次申请入队、重复提交合并、已开通手机号提示、客户站点不产生申请、限流生效
- [ ] 4.2 挂件 `smart.js`：`leadFormConfig` 支持 `channel / requirePhone / title`（`saas_apply` 隐藏微信号、手机号必填、卡片标题与按钮文案取配置、提交成功替换为确认文案）；验证：`apps/widget/src/preview.html` 本地预览四项必填校验与提交成功态正确，`npm run build` 产物含新逻辑
- [ ] 4.3 平台设置：`platform_settings` 读写与默认值合并；`GET/PATCH /api/v1/platform/settings`；`POST /api/v1/platform/settings/alipay-qr`（PNG/JPEG Magic Bytes 校验，存 `data/storage/platform/alipay-qr.{ext}`）；`GET /api/v1/billing/alipay-qr`（仅 tenant_owner）；`GET /api/v1/public/platform-profile`（仅 serviceName/servicePhone）；`POST /api/v1/platform/settings/apply-lead-form`（写入官网站点 leadFormConfig 与快捷按钮）；验证：上传 SVG 被拒；公开接口不含敏感字段；应用推荐配置后官网站点卡片变为申请表单（用 4.1 的脚本复验）
- [ ] 4.4 开通事务与申请接口：从 `admin_sites::create_site` 抽取 `provision_site(tx, tenant_id, input)`；`copy_builtin_prompts(tx, tenant_id)`（复用 `builtin_prompt_seeds()`，`is_builtin=false`）并绑定默认模板；`activate_application`（申请行 `FOR UPDATE` 幂等锁，单事务建租户/订阅含年费条款/站点/管理员 `must_change_password=true`/回写申请/审计）、`create_customer_manual`（手机号已是 owner 则阻止）、`reject_application`、`update_application`、申请列表/详情；初始密码 10 位去易混字符只返回一次；开通话术拼装（登录地址取 `PUBLIC_WEB_URL`）；验证：集成测试——开通产出全部对象且站点绑定默认模板；重复激活幂等返回已开通信息；构造登录名冲突时整体回滚无残留；手动开通手机号占用被阻止；拒绝后可再次申请
- [ ] 4.5 平台客户接口：`GET /api/v1/platform/customers`（单条 CTE 聚合订阅、会话今日/7 日/累计、今日 Token、站点遥测最佳状态、成员数、最近订单，支持 status/warning/q 筛选）、`GET .../{tenantId}`（含近 30 日趋势、成员、相关审计）、`PATCH .../{tenantId}`（备注、暂停文案、续费条款、每日上限）、`POST .../{tenantId}/users/{userId}/reset-password`；验证：聚合数字与手工 SQL 核对一致；`agent` 角色访问 403；重置密码返回一次性密码且该成员旧 JWT 失效
- [ ] 4.6 订单与支付：`create_order`（客户只允许 renewal，金额与每年包含会话量取订阅条款快照，已有 pending/paid_reported 则返回之）、`report_paid`（记录备注与时间、发 `order:paid_reported`、不改服务状态）、`confirm_order`（renewal：`period_start = max(NOW(), period_end)`、本期额度 = 每年包含会话量、首次转正式加剩余免费次数；quota_pack：加本期额度；trial_extension：推迟试用到期；随后重算、发 `billing:updated`、审计）、`cancel_order`、代客下单；客户接口 `GET/POST /api/v1/billing/orders`、`POST /api/v1/billing/orders/{id}/report-paid`，平台接口 `POST /api/v1/platform/orders/{id}/confirm|cancel`、`POST /api/v1/platform/customers/{tenantId}/orders`；验证：新增 `rust/scripts/test_renewal_payments.py`——续费期起算含 `max(NOW, period_end)`、首次结转仅一次、加购不改条款、延长试用、取消不改状态、报告付款不改服务状态、坐席下单 403、重复下单返回既有订单
- [ ] 4.7 Console 平台页面：`api.ts` 新增类型与请求函数、`ActorInfo` 扩展；新增 `CustomersPage.tsx`（状态/预警筛选、搜索、15 秒轮询且页面不可见时暂停）、`CustomerDetailPage.tsx`（订阅与额度、订单与确认到账、近 30 日趋势复用 `OverviewCharts`、接入遥测、成员与重置密码、审计、操作）、`ApplicationsPage.tsx`（队列、详情抽屉、开通表单预填默认值、开通结果弹窗含复制话术）、`PlatformSettingsPage.tsx`（设置表单、收款码上传、官网站点选择与一键配置）；`App.tsx` 注册 `/customers`、`/customers/:tenantId`、`/applications`、`/platform-settings` 并实现 `RequireRole` 守卫；`Layout.tsx` 平台视角新增「客户运营」分组与 WS 驱动角标（新申请 / 待确认到账）；验证：`npm run typecheck && npm run build`；`test_console_pages.py` 新增四页渲染、客户角色访问被重定向、WS 事件到达后角标变化
- [ ] 4.8 Step 3 文档：`docs/13-系统运行使用手册.md` 增补"客户开通（申请审核、手动开通、拒绝）""确认到账与代客下单""平台设置"章节；验证：按文档步骤在测试环境完成一次申请→开通→确认到账

## 5. Step 4 — 客户视角后台

- [ ] 5.1 `Layout.tsx` 按 `tenant.kind + role` 渲染两套导航（客户视角：总览/质检、会话协同、线索、站点接入/沙盒、知识中心、提示词、流程护栏、团队成员、用量与续费；坐席：总览、会话协同、线索；平台：原有 + 客户运营）、侧边栏品牌取 `serviceName`、全局横幅三级（即将用尽 / 即将到期 / 已暂停 + 去续费）、监听 `billing:updated` 实时刷新横幅；验证：`test_console_pages.py`——三种角色登录的导航项断言、三级横幅文案断言、收到 `billing:updated` 后横幅消失
- [ ] 5.2 强制改密：`mustChangePassword` 为真时在 `Layout` 内全屏拦截并复用 `PATCH /api/v1/auth/password`，成功后刷新 `/auth/me`；验证：未改密时访问任意路由均被拦截，改密后放行且旧 JWT 失效
- [ ] 5.3 `BillingPage.tsx` 与路由 `/billing`：服务状态与原因、额度进度、今日/7 日/累计会话与 Token、续费条款与申请续费、待付订单（订单号、金额、收款账户名、收款码、付款备注、我已完成付款）、订单历史；验证：页面用例——暂停态展示收款码与按钮，点击后订单状态变为已报告付款
- [ ] 5.4 `TeamPage.tsx` 与路由 `/team`（从 `UsersPage` 抽取可复用的成员表格与表单：新增 owner/agent、停用、重置密码一次性展示、最后 owner 保护提示）；验证：页面用例——新增坐席后以坐席登录只见三项导航，停用最后一个 owner 被拒并有提示
- [ ] 5.5 `SiteContext.tsx` 单站点客户默认选中该站点；`OverviewPage.tsx` 客户视角「三步上线」清单卡（接入状态 ≠ connected 或知识源为 0 时显示，按钮直达站点接入 / 知识管理）；`LoginPage.tsx` 显示 `serviceName` 与"忘记密码请联系平台客服 {servicePhone}"（读 `/api/v1/public/platform-profile`）；`App.tsx` 对坐席越权路由重定向到总览；验证：`test_console_pages.py` 对应用例，`npm run build`
- [ ] 5.6 Step 4 文档：`docs/13-系统运行使用手册.md` 增补"客户使用指南（首次登录、上线三步、团队成员、用量与续费）"；验证：按文档以客户管理员身份走通一次完整流程

## 6. Step 5 — 留言模式、契约与全量回归

- [ ] 6.1 挂件留言模式：`aiEnabled=false` 时照常挂载并显示 `noticeText`、隐藏快捷提问与主动迎宾、禁用输入框并显示占位、主按钮打开留电卡片；对话请求返回 403 且 code 为 `QUOTA_EXHAUSTED / SUBSCRIPTION_EXPIRED / TENANT_SUSPENDED / DAILY_LIMIT_REACHED` 时切换到留言模式；提升 SDK 版本标识；验证：`preview.html` 对额度用尽 / 到期 / 平台暂停三种站点的表现符合设计第 13 节；用改造前的 `smart.js` 加载非 ok 站点仍可挂载且发送时收到暂停文案
- [ ] 6.2 `chat-page.js` 留言模式：读取 SSR 注入的 `aiEnabled:false`，隐藏输入框与快捷提问、突出常驻留电条；验证：`test_chat_page.py` 新增用例通过
- [ ] 6.3 更新公开契约快照（`bootstrap` 新字段、流式与非流式对话新 403 码、`/auth/me` 新字段、`/widget/ping` 新字段）；验证：`test_public_contract_snapshot.py` 通过
- [ ] 6.4 全量自动化回归：`cargo test`、`bash rust/scripts/check-tenant-constant.sh`、全部 `rust/scripts/test_*.py`（含 `test_tenant_isolation.py`、`test_billing_gate.py`、`test_saas_application.py`、`test_renewal_payments.py`）、`test_scale_multi_instance.py`（多实例下 WS 租户过滤与服务状态同步）、`npm run typecheck && npm run build`；验证：全部通过并记录到 PR 描述
- [ ] 6.5 手工端到端八条：①官网申请→自动回复→申请角标；②开通→结果弹窗与话术；③客户登录→强制改密→三步上线→复制脚本→本地预览页对话成功；④聊到额度用尽→新会话被拒→留言模式→线索进客户线索池→红色横幅；⑤客户续费下单→收款码→我已完成付款→平台角标→确认到账→横幅消失→对话恢复；⑥平台暂停→文案为平台暂停→恢复；⑦平台管理员全页面回归；⑧旧版缓存 SDK 在非 ok 站点的降级；验证：逐条记录通过结果与截图
- [ ] 6.6 文档收尾：README 文档索引加入设计文档与本变更说明；`docs/15-本地开发与运行指南.md` 补充新测试脚本、门禁与平台设置的本地运行方式；验证：文档内链接可达、命令可运行

## 7. 集成验收

- [ ] 7.1 在生产库副本上执行迁移 015 并启动新版服务，抽检平台管理员 10 个页面的计数与改造前一致；验证：差异为零
- [ ] 7.2 CI 全绿：残留门禁、越权套件、四个新测试脚本、`cargo test`、前端构建；验证：CI 运行记录链接

## Workflow follow-up

- 按项目评审要求归档本变更；归档后确认主规格库出现六个新能力（`tenant-isolation`、`saas-application`、`subscription-billing`、`renewal-payments`、`customer-ops`、`customer-console`）。
- 与仍在进行中的 `rust-backend-migration` 变更协调归档顺序，避免两者对 `visitor-chat` / `admin-console` 的描述冲突。
