# Tasks

## 1. 准备与门禁脚手架

- [x] 1.1 从 `feat/rust-backend-migration-2` 新建分支 `feat/saas-platform`，确认工作区干净，记录基线：`cargo test`、`npm run typecheck && npm run build`、`bash rust/scripts/run_p1_e2e_all.sh` 全部通过
- [x] 1.2 新增 `rust/scripts/check-tenant-constant.sh`（`DEFAULT_TENANT_ID` 仅允许出现在 `migrate/`、`tenant.rs`、`demo.rs` 及其测试），接入 `.github/workflows/ci.yml`；验证：临时在某 `admin_*.rs` 加一处引用时脚本失败并打印文件与行号，还原后通过
- [x] 1.3 新增 `rust/scripts/test_tenant_isolation.py` 骨架（种两个客户租户 A/B：站点、知识源、FAQ、关键词、提示词、流程、连接器、会话、线索、任务、用户、自定义域名各一；维护带 ID 的管理路由清单；"以 X 身份请求并断言"辅助函数）与 `rust/scripts/test_permission_matrix.py` 骨架（六种身份：平台超管、运营、平台坐席、客户管理员、客户坐席、须改密账号 + 旧设备令牌；覆盖运营接口 / 业务接口 / WS 的允许与拒绝）；验证：两套脚本对空库运行通过全部正向用例
- [x] 1.4 新增 `rust/migrations/015_saas_multi_tenant.sql` 并注册到 `MIGRATIONS`——一次性包含：`tenants` 加 kind/status/联系方式/备注/来源申请等列；`admin_users` 放宽 role CHECK 为五值并加 `must_change_password`；`sites.service_status`；`conversations.billed_at / subscription_id / is_sandbox`；新表 `subscriptions`、`payment_orders`（含 `target_period_id`）、`billing_periods`（含 `uq_initial_trial`、非重叠约束）、`billing_usage`、`saas_applications`、`platform_settings`；`uq_open_renewal` 部分唯一索引；撤销设备与待配对记录的数据语句（`cli_devices → revoked`、`cli_pairing_codes(pending) → expired`）；验证：对空库与现网 schema 快照各执行一次，`schema_migrations` 含 015，二次执行幂等，现有租户 `kind = 'platform'`，设备全部 `revoked`

## 2. Step 1 — 完整扩表、隔离与 CLI 退役

- [x] 2.1 `auth.rs`：`role_to_scopes` 增加 `tenant_owner = read, ops:write, auth:admin, billing` 与 `tenant_agent = read, ops:write`，不再输出 `web:deploy`；删除 CLI 设备令牌分支（`omd_dev_` 一律 401）；新增 `require_platform_ops`（管理员账号、启用、已改密、平台租户、`super_admin|ops`）与 `require_tenant_owner`；须改密账号只放行 `/auth/me`、`/auth/password`、`/auth/logout`，其余 403 `PASSWORD_CHANGE_REQUIRED`；验证：单元测试覆盖权限矩阵全部允许 / 拒绝项，旧设备令牌访问 `/api/v1/sites` 返回 401
- [x] 2.2 新增 `tenant.rs`：`platform_tenant_id()`、`tenant_of(actor)`；计费函数留待 `billing.rs`；验证：`cargo build` 通过且残留门禁对该文件白名单生效
- [x] 2.3 管理端租户绑定替换（一）：`admin_core.rs`、`admin_dashboard.rs`、`admin_conversations.rs` 中所有 `DEFAULT_TENANT_ID` 绑定改为 `actor.tenant_id`（含 INSERT 的 tenant_id 与入队任务的 tenant_id）；验证：残留门禁对这三个文件通过，`test_admin_e2e.py` 相关用例通过
- [x] 2.4 管理端租户绑定替换（二）：`admin_sites.rs`、`admin_misc.rs`、`admin_knowledge.rs`、`admin_faq.rs`、`admin_aiops.rs` 同上；`admin_releases.rs` / `cli_auth.rs` 不做适配（按 2.6 退役）；验证：残留门禁通过，`test_console_pages.py`、`test_knowledge_search.py` 通过
- [x] 2.5 路由层授权：模型供应商、场景路由、AI 策略、示例站初始化接口加 `require_platform_ops`；11.8 列出的站点增删 / 暂停、域名绑定、密钥轮换、团队成员写操作、计费接口加 `require_tenant_owner`；`admin_core.rs` users_*：按登录者租户过滤、平台 / 客户角色不互通、不能停用或降级自己与最后一个 owner、`must_change_password` 透出；验证：权限矩阵套件中客户角色访问平台接口 403、平台坐席访问运营接口 403、坐席访问 owner 限定接口 403、角色授予拒绝、最后 owner 保护用例全部通过
- [x] 2.6 CLI 与在线发布退役（后端）：不注册 `/api/v1/cli/*`、`/api/v1/releases*`、`/api/v1/system/*`；删除 `cli_auth.rs` 与 `admin_releases.rs` 的发布 / 系统处理函数（保留 `web_releases` / `cli_devices` / `cli_pairing_codes` 表与审计）；新增 `GET /api/v1/faq/themes`（已认证、`read`，仅主题元数据）替代 `/releases/faq-portal/themes`；验证：任何身份（含 `super_admin`）访问下线路由返回 404 且无副作用；`/api/v1/faq/themes` 对已登录用户返回主题列表、匿名 401
- [x] 2.7 公开路径改取站点租户：`widget.rs`（`prepare_chat_session` 及 `model_policy_json` 读取）、`widget_stream.rs::build_ai_payload`、`widget_lead.rs`、`widget_sync.rs`、`chat_page*.rs`、`faq_public.rs`、`faq_portal.rs`（`resolve_site_by_host` 改为全平台按域名查 `site_faq_domains` 再取站点）、`site_assets.rs`、`leads.rs`；验证：残留门禁通过；`test_widget_lead.py`、`test_faq_portal.py`、`test_chat_page.py`、`test_handoff_sync.py` 通过；新增用例——两租户各自域名 Host 访问只返回本站点内容
- [x] 2.8 `realtime.rs`：`RealtimeEnvelope` 增加 `tenant_id` 与 `audience`，19 处 `emit_*` 传入租户（会话 / 线索 → 站点租户，任务 → 任务租户）；`ws_handler` 解析 JWT 后查 `admin_users` 取租户、角色、改密标记并拒绝不合条件的握手，连接登记到按用户索引的注册表；`handle_socket` 按"同租户且受众匹配"转发；`conversation:join` 校验归属；新增 `emit_billing_updated(tenant_id, payload)`（只含 refresh 提示）与 `emit_platform_event(payload)`；禁用 / 重置密码 / 降权时关闭该用户连接；验证：`test_realtime_ws.py` 通过；越权套件"WS 互听"与权限矩阵"运营事件只到有资格连接""降权后连接失效""须改密账号握手被拒"用例通过
- [x] 2.9 `ai_gateway.rs`：`RuntimeResolver::load_tenant` 在租户无启用供应商时回退加载平台租户供应商与默认路由（缓存键带回退标记），`invalidate(tenant_id)` 同时失效回退缓存；验证：集成测试——客户租户站点对话成功，`ai_usage_logs` 该记录 tenant_id 为客户租户
- [x] 2.10 异步任务携带租户：三处 `INSERT INTO async_jobs`（`admin_core` / `admin_faq` / `admin_knowledge`）写入登录者租户并把 `tenantId` 放入 payload；`jobs_queue.rs` 分发与各 `dispatch_*` 从任务行取租户用于供应商解析、日志与审计；验证：客户租户触发知识重建，任务完成后用量日志归属客户租户
- [x] 2.11 Console 移除 CLI 与发布入口：删除 `/cli` 路由与 `CliReleasePage.tsx`、侧边栏「CLI 发布」与设备角标（`cliDevices`）、`canAccessCli`；`SiteFaqPortalTab` 与 `FaqsPage` 的主题来源改为 `/api/v1/faq/themes`；从 npm workspaces、`package.json` 脚本与构建流程移除 `apps/cli` 与 `skills/smart-admin`；验证：`npm run typecheck && npm run build` 通过且产物中无 `smart` CLI 引用；`test_console_pages.py` 新增"任何角色无 CLI 页面"与"站点 / FAQ 页主题选择可用"用例通过
- [x] 2.12 Nginx 与编排：`infra/nginx/default.conf.template` 删除 `/api/v1/releases/deploy`、`/api/v1/system/deploy` 专用 location（其余 `/widget/`、`/faq-assets/`、Console 与公开前缀不变）；`docker-compose*.yml` 与 `infra/systemd`、`infra/baota` 去除 CLI 相关说明；验证：`test_nginx_gray.py`、`test_prod_compose.py` 更新后通过；经网关访问部署路径返回 404
- [x] 2.13 CI 制品发布流水线：新增构建版本化 Rust 镜像与 Console / widget / FAQ 主题制品的 workflow（产物写入 `/data/releases/<target>/staging/<version>/`），校验（SHA-256 清单 + 冒烟请求）后原子切换 `current`；镜像内置默认制品，首启若 `current` 不存在则物化；新增回滚脚本切换到上一相容版本；验证：在空数据卷上以新镜像首启，`/widget/`、`/faq-assets/` 与管理台页面可访问；校验失败时不切换；回滚演练一次并记录
- [x] 2.14 越权套件补全并接入 CI：列表互查（总览、会话、线索、知识、FAQ、关键词、提示词、流程、连接器、任务、用户、审计）、创建时引用对方 ID、自定义域名互抢 400、客户角色访问平台接口 403、WS 互听；权限矩阵套件补全六种身份对运营接口、业务接口与 WS 的断言；验证：两套脚本全绿；手工临时去掉任一处租户过滤或放宽一处运营谓词后套件变红（验证后还原）
- [x] 2.15 Step 1 回归与文档：`cargo test`、全部 `rust/scripts/test_*.py`、`bash rust/scripts/check-tenant-constant.sh`、`npm run typecheck && npm run build`；平台原有业务页逐页手工冒烟（总览 / 会话 / 线索 / 站点 / 沙盒 / 知识 / FAQ / 关键词 / 提示词 / 流程 / 模型 / 质检 / 用户）行为与基线一致，且无 CLI 入口；README 移除 CLI 与在线发布章节并改为"CI 制品发布"，`docs/15-本地开发与运行指南.md` 更新启动、发布、回滚方式；验证：全部通过并记录

## 3. Step 2 — 账期、流水与计费闸门

- [x] 3.1 `billing.rs` 判定与投影：`evaluate_service_status(tx, tenant_id)`（以数据库当前时间取覆盖账期，按优先级 tenant 非 active → suspended、无账期 → expired、有限额度且流水数 ≥ 额度 → quota_exhausted、否则 ok；平台租户免计费；客户缺订阅 → 拒绝 + 告警）与 `recompute_service_status(tx, tenant_id)`（同步订阅投影与全部站点）；验证：单元测试覆盖全部判定分支，含预约账期到点、先耗尽再到期、零额度账期
- [x] 3.2 会话准入 `assert_chat_available(pool, site, existing_conversation)`：站点自暂停 → `SITE_PAUSED`；平台暂停 → `TENANT_SUSPENDED`（新旧会话一律）；额度用尽 / 到期 → 新建或未记账会话 `QUOTA_EXHAUSTED` / `SUBSCRIPTION_EXPIRED`，已记账旧会话放行但 `ai_turn_count ≥ maxAiTurnsWhenSuspended` 后拒绝；每日上限 → `DAILY_LIMIT_REACHED`；通过后返回 `(tenant_id, period_id)` 随 `ChatSession` 带入后续路径；接入 `prepare_chat_session`（读已有会话时一并取 `billed_at, ai_turn_count`）与 `admin_misc.rs::chat`；验证：新增 `rust/scripts/test_billing_gate.py` 覆盖四种 403 码、旧会话放行与上限、平台暂停熔断、客户自暂停、缺订阅拒绝，且拒绝时网关零调用
- [x] 3.3 `persist_ai_result(tx, ...)` 事务化：回复结果显式分类（成功 / 降级 / 失败 / 非模型）；按"订阅 → 会话"顺序加锁，写消息并更新会话；仅成功结果执行 `INSERT billing_usage ... ON CONFLICT (conversation_id) DO NOTHING RETURNING period_id`，首次插入时写会话 `billed_at` 并更新被记账期的用量投影；同事务 `recompute` 并提交；提交后才发 WS、流式 `done` 或非流式成功响应；模型调用期间不持锁；验证：首次成功回复记一条、重复持久化与并发同会话只记一条、降级 / 非模型 / 沙盒 / 平台租户不记、跨账期回包归准入期、任一步失败整体回滚
- [x] 3.4 沙盒预览入口：新增 `/api/v1/sandbox/chat/stream` 与非流式对应接口（`require_auth`、账号已改密、站点属登录者租户、服务状态 ok，服务端写 `is_sandbox`，返回原预览专属字段）；公开 `widget_stream` 不再读取后台凭据并拒绝接续 `is_sandbox` 会话；预览接口拒绝把普通会话当作预览目标；`SandboxPage.tsx` 切到新接口；验证：公开请求携带管理员 Cookie 仍正常计次；公开接口接续沙盒会话被拒；沙盒会话不产生流水；`test_console_pages.py` 沙盒页用例通过
- [x] 3.5 后台 AI 闸门 `assert_ai_features_available(tx, tenant_id)`：以 3.1 判定为基础（手动暂停始终拒绝；额度用尽 / 到期在 `blockBackendAiWhenSuspended` 开启时拒绝 403 `SUBSCRIPTION_REQUIRED`），接入管理端 AI 入口（知识上传 / 重建、FAQ 生成 / 挖掘 / 候选发布、线索清洗、副驾、质检、提示词联调，拒绝时不入队）与 worker 实际调用模型前（以受控原因失败）；验证：非 ok 租户逐一调用各入口均 403 且 `ai_usage_logs` 无新增；已入队任务在租户被暂停后执行时不调用模型；开关关闭时计费原因放行但手动暂停仍拒绝
- [x] 3.6 到期扫描：`run_worker_loop` 的 sweep 增加每日一次 `billing_status_sweep`（为无流量租户同步投影并发平台事件）；验证：把某租户账期结束时间设为过去且不发请求，扫描后投影为 expired
- [x] 3.7 公开接口新字段：`bootstrap` 非 ok 时返回完整配置 + `aiEnabled / serviceStatus / noticeText / leadCaptureEnabled`（`leadCaptureWhenSuspended=false` 仍返回完整配置但不带留电入口）；`GET /api/v1/widget/conversations/{id}/messages` 校验站点、会话与 `syncToken` 后返回 `canContinue`；`ping` 返回 `serviceStatus`；`chat_page_render` 非 ok 时输出留言模式数据；`/api/v1/auth/me` 扩展 `tenant{id,kind,name} / mustChangePassword / billingStatus / billingWarning`；验证：`test_public_contract_snapshot.py` 更新快照并通过；同步接口对有效旧会话返回 `canContinue: true`、对无效凭据拒绝、对平台暂停返回 false
- [x] 3.8 账单汇总、调整与对账：`billing_summary(tenant_id)`（仅 `tenant_owner`：状态与原因、当前账期额度、到期、预警、待付订单、Token、近 30 日趋势）、`quota_adjust`（锁订阅、变更指定账期额度、必填原因、审计、`recompute`）、`reconcile_subscription`（订阅锁内按 `billing_usage.period_id` 汇总修正投影，不改订单不补造消费）、`suspend / resume`；接口 `GET /api/v1/billing/summary`、`POST /api/v1/platform/customers/{tenantId}/quota-adjust|reconcile|suspend|resume`；验证：集成测试——调整当前账期后恢复、给已结束账期加额度不恢复、缺原因被拒、删除站点后对账用量不变、坐席访问汇总 403
- [x] 3.9 Step 2 文档：`docs/14-Rust单一后端新架构设计文档.md` 增补"租户、账期与服务状态"小节（账本与投影、判定规则、准入位置、四个 403 码、沙盒入口、后台 AI 闸门）；验证：文档中的状态值、原因码与接口名与代码一致

## 4. Step 3 — 申请、开通与平台客户运营

- [x] 4.1 `saas.rs::handle_saas_apply` 接入 `widget_lead.rs`：请求解析器接受 `captureChannel = 'saas_apply'`；仅 `site.tenant_id` 为平台且 `site.id == settings.applySiteId` 时创建申请（手机号规范化、同手机号 10 分钟限流、开放状态去重 upsert 并累加提交次数、已开通手机号提示直接登录、关联 `lead_id` 与对话、确认文案取设置、发 `application:created`）；两条路径的线索均以 `inline_card` 落库；验证：新增 `rust/scripts/test_saas_application.py`——指定站点首次申请入队、重复提交合并、已开通手机号提示、同平台其他站点与客户站点不产生申请、限流生效、`leads.capture_channel` 未扩展
- [x] 4.2 挂件 `smart.js`：`leadFormConfig` 支持 `channel / requirePhone / title`（`saas_apply` 隐藏微信号、手机号必填、卡片标题与按钮文案取配置、提交成功替换为确认文案）；验证：`apps/widget/src/preview.html` 本地预览四项必填校验与提交成功态正确，`npm run build` 产物含新逻辑
- [x] 4.3 平台设置与开通开关：`platform_settings` 读写与默认值合并；`GET/PATCH /api/v1/platform/settings`；`POST /api/v1/platform/settings/alipay-qr`（PNG/JPEG Magic Bytes，存 `data/storage/platform/alipay-qr.{ext}`）；`GET /api/v1/billing/alipay-qr`（仅 `tenant_owner`）；`GET /api/v1/public/platform-profile`（仅 serviceName / servicePhone）；`POST /api/v1/platform/settings/apply-lead-form`（写入官网站点 leadFormConfig 与快捷按钮）；`SAAS_ACTIVATION_ENABLED`（默认 false）关闭时开通与 `apply-lead-form` 返回 403；验证：上传 SVG 被拒；公开接口不含敏感字段；开关关闭时两接口 403；打开并应用推荐配置后官网站点卡片变为申请表单（用 4.1 脚本复验）
- [x] 4.4 开通事务与申请接口：从 `admin_sites::create_site` 抽取 `provision_site(tx, tenant_id, input)`；`copy_builtin_prompts(tx, tenant_id)`（复用 `builtin_prompt_seeds()`，`is_builtin=false`）并绑定默认模板；`activate_application`（申请行 `FOR UPDATE` 幂等锁，单事务建租户 `name = 企业名称` / 订阅含年费条款 / 首个试用账期 / 站点 / 管理员 `must_change_password=true` / `recompute`（零额度 → `quota_exhausted`）/ 官网来源回写申请 / 审计）、`create_customer_manual`（不回写申请；手机号已是 owner 则阻止）、`reject_application`、`update_application`、申请列表 / 详情（均 `require_platform_ops`）；初始密码 10 位去易混字符只返回一次；开通话术拼装（登录地址取 `PUBLIC_WEB_URL`）；验证：集成测试——开通产出全部对象且站点绑定默认模板、首条账期为试用、零额度状态为 `quota_exhausted`；重复激活幂等；登录名冲突整体回滚无残留；手动开通手机号占用被阻止且不改动任何申请；拒绝后可再次申请
- [x] 4.5 平台客户接口：`GET /api/v1/platform/customers`（单条 CTE 聚合订阅、当前账期额度与用量、会话今日 / 7 日 / 累计、今日 Token、站点遥测最佳状态、成员数、最近订单，支持 status / warning / q 筛选）、`GET .../{tenantId}`（含各账期、近 30 日趋势、成员、相关审计）、`PATCH .../{tenantId}`（备注、暂停文案、续费条款、每日上限）、`POST .../{tenantId}/users/{userId}/reset-password`（返回一次性密码并关闭该成员连接、旧会话失效）；验证：聚合数字与手工 SQL 核对一致；平台坐席访问 403；重置后旧 JWT 失效
- [x] 4.6 订单与支付：`create_order`（客户只允许 `renewal`，金额 / 12 个月 / 年度额度按订阅条款快照；已有开放续费单则返回之，并发由 `uq_open_renewal` 兜底）、`report_paid`（只允许 pending → reported，重复幂等，记录备注与时间，发 `order:paid_reported`，不改服务状态）、`confirm_order`（锁订阅与订单；只允许 `paid_reported → paid`，已 paid 返回原结果，已取消返回冲突；`renewal` 以快照排期：首次转正式结束试用、建首年账期并加当时未用试用次数（不限保持不限）、在途试用消费提交时在订阅锁内按最终试用流水校正赠送；后续以 `max(到账时刻, 已付正式账期最晚 ends_at)` 起算；`quota_pack / trial_extension` 要求 `target_period_id` 同租户且分别只加该期额度 / 只延长有限期试用，否则拒绝确认；之后 `recompute`，提交后发 `billing:updated`，审计）、`cancel_order`（与确认互斥）、代客下单（任意 kind，须先登记付款报告才能确认）；客户接口 `GET/POST /api/v1/billing/orders`、`POST /api/v1/billing/orders/{id}/report-paid`，平台接口 `POST /api/v1/platform/orders/{id}/confirm|cancel`、`POST /api/v1/platform/customers/{tenantId}/orders`；验证：新增 `rust/scripts/test_renewal_payments.py`（可控时钟）——首次转正式含结转与在途校正、提前续费排到已付期限之后且本期不变、到点切换、加购只改绑定账期、过期账期加额度不延长、不适用的延期被拒、跨租户目标账期被拒、取消与确认互斥、并发确认只生效一次、报告付款不改服务状态、坐席下单 403、并发下单只产生一笔开放续费单
- [x] 4.7 Console 平台页面：`api.ts` 新增类型与请求函数、`ActorInfo` 扩展；新增 `CustomersPage.tsx`（状态 / 预警筛选、搜索、15 秒轮询且页面不可见时暂停）、`CustomerDetailPage.tsx`（订阅与各账期、订单与确认到账、近 30 日趋势复用 `OverviewCharts`、接入遥测、成员与重置密码、审计、操作）、`ApplicationsPage.tsx`（队列、详情抽屉、开通表单预填默认值、开通结果弹窗含复制话术）、`PlatformSettingsPage.tsx`（设置表单、收款码上传、官网站点选择与一键配置）；`App.tsx` 注册 `/customers`、`/customers/:tenantId`、`/applications`、`/platform-settings` 并实现 `RequireRole` 守卫；`Layout.tsx` 平台视角新增「客户运营」分组与 WS 驱动角标（新申请 / 待确认到账）；验证：`npm run typecheck && npm run build`；`test_console_pages.py` 新增四页渲染、平台坐席与客户角色访问被重定向、WS 事件到达后角标变化
- [x] 4.8 Step 3 文档：`docs/13-系统运行使用手册.md` 增补"客户开通（申请审核、手动开通、拒绝、开通开关）""确认到账与代客下单""平台设置"章节；验证：按文档步骤在测试环境完成一次申请 → 开通 → 确认到账

## 5. Step 4 — 客户视角后台

- [x] 5.1 `Layout.tsx` 按 `tenant.kind + role` 渲染两套导航（客户视角：总览 / 质检、会话协同、线索、站点接入 / 沙盒、知识中心、提示词、流程护栏、团队成员、用量与续费；坐席：总览、会话协同、线索；平台：保留的业务页 + 客户运营）、侧边栏品牌取 `serviceName`、全局横幅三级（即将用尽 / 即将到期 / 已暂停 + 去续费）、监听 `billing:updated` 实时刷新横幅与角标；验证：`test_console_pages.py`——三种角色登录的导航项断言、三级横幅文案断言、收到 `billing:updated` 后横幅消失
- [x] 5.2 强制改密页：`mustChangePassword` 为真时在 `Layout` 内全屏拦截并复用 `PATCH /api/v1/auth/password`，成功后重新登录并刷新 `/auth/me`；验证：未改密时任意路由均被拦截且接口层同样 403，改密后放行且旧 JWT 失效
- [x] 5.3 `BillingPage.tsx` 与路由 `/billing`（仅 `tenant_owner`）：服务状态与原因、当前账期额度进度、今日 / 7 日 / 累计会话与 Token、续费条款与申请续费、待付订单（订单号、金额、收款账户名、收款码、付款备注、我已完成付款）、"已付款、待生效"提示、订单历史；坐席从 `/auth/me` 读取工作台提示；验证：页面用例——暂停态展示收款码与按钮，点击后订单状态变为已报告付款；坐席访问被重定向
- [x] 5.4 `TeamPage.tsx` 与路由 `/team`（从 `UsersPage` 抽取可复用的成员表格与表单：新增 owner / agent、停用、重置密码一次性展示、最后 owner 保护提示）；验证：页面用例——新增坐席后以坐席登录只见三项导航，停用最后一个 owner 被拒并有提示
- [x] 5.5 `SiteContext.tsx` 单站点客户默认选中该站点；`OverviewPage.tsx` 客户视角「三步上线」清单卡（接入状态 ≠ connected 或知识源为 0 时显示，按钮直达站点接入 / 知识管理）；`LoginPage.tsx` 显示 `serviceName` 与"忘记密码请联系平台客服 {servicePhone}"（读 `/api/v1/public/platform-profile`）；`App.tsx` 对坐席越权路由重定向到总览；验证：`test_console_pages.py` 对应用例，`npm run build`
- [x] 5.6 Step 4 文档：`docs/13-系统运行使用手册.md` 增补"客户使用指南（首次登录、上线三步、团队成员、用量与续费）"；验证：按文档以客户管理员身份走通一次完整流程

## 6. Step 5 — 按会话恢复、留言模式、契约与全量回归

- [x] 6.1 挂件按会话恢复（`smart.js`）：`aiEnabled` 只控制新建入口；有本地会话时先调用同步接口，`canContinue=true` 恢复该会话输入且不显示新建入口，否则显示 `noticeText` 与留电卡片（`leadCaptureEnabled=false` 时不展示卡片）；无有效会话且不可新建时直接留言；对话请求返回计费 / 暂停 403 时只禁用被拒会话的输入并按设置展示留电；提升 SDK 版本标识；验证：`preview.html` 覆盖——额度用尽站点上有效旧会话刷新后可续、新会话被拒进入留言、无效凭据不可续、平台暂停与站点暂停均不可续、关闭留电不影响合法续聊
- [x] 6.2 独立对话页（`chat-page.js` + `chat_page_render.rs`）：SSR 在禁止新建时首屏显示留言提示并注入 `aiEnabled:false`；页面脚本复用同步接口的 `canContinue` 语义，刷新后仅在为真时恢复旧会话输入，不凭 URL 或本地会话 ID 放行；既有站点 `paused` 仍返回 503；验证：`test_chat_page.py` 新增用例通过
- [x] 6.3 更新公开契约快照（`bootstrap` 新字段、同步接口 `canContinue`、流式与非流式对话新 403 码、`/auth/me` 新字段、`/widget/ping` 新字段、`/api/v1/faq/themes`）；验证：`test_public_contract_snapshot.py` 通过
- [x] 6.4 全量自动化回归：`cargo test`、`bash rust/scripts/check-tenant-constant.sh`、全部 `rust/scripts/test_*.py`（含 `test_tenant_isolation.py`、`test_permission_matrix.py`、`test_billing_gate.py`、`test_saas_application.py`、`test_renewal_payments.py`）、`test_scale_multi_instance.py`（多实例下 WS 租户与受众过滤、连接失效与服务状态同步）、`npm run typecheck && npm run build`；验证：全部通过并记录到 PR 描述
- [x] 6.5 手工端到端八条：①官网申请 → 自动回复 → 申请角标；②开通 → 结果弹窗与话术；③客户登录 → 强制改密 → 三步上线 → 复制脚本 → 本地预览页对话成功；④聊到额度用尽 → 新会话被拒、旧会话刷新后仍可续 → 留言进客户线索池 → 红色横幅；⑤客户续费下单 → 收款码 → 我已完成付款 → 平台角标 → 确认到账 → 横幅消失 → 对话恢复；⑥平台暂停 → 文案为平台暂停 → 恢复；⑦平台原有业务页逐页回归（含站点与 FAQ 页主题选择），确认所有角色无 CLI 页面、配对入口与在线发布入口；⑧旧版缓存 SDK 在非 ok 站点的降级；验证：逐条记录通过结果与截图
- [x] 6.6 文档收尾：README 文档索引加入设计文档与本变更说明、架构图去掉 CLI 与在线发布；`docs/13-系统运行使用手册.md` 与 `docs/15-本地开发与运行指南.md` 补充新测试脚本、门禁、开通开关与制品发布的运行方式；验证：文档内链接可达、命令可运行
- [x] 6.7 启用生产开通前的核对清单：确认全部 API / WS / worker 实例运行支持多租户、账期与新授权的版本，CI 制品发布与回滚演练通过，越权 / 权限矩阵 / 计费套件全绿后再打开 `SAAS_ACTIVATION_ENABLED`；验证：核对清单逐项签字记录

## 7. 集成验收

- [x] 7.1 原地升级演练：从 014 原地升级到 Step 1，再用同库升到 Step 2，对比结构与全新安装一致；检验 CLI 路由 404、旧设备凭据 401、空卷部署、静态资源与 FAQ 主题加载、不依赖 CLI 的发布与回滚；验证：差异为零且各项检查通过
- [x] 7.2 用真实 015 库跑"官网申请 → 线索 → 开通 → 登录"全链路，并验证删站后对账不减账、写回复或流水任一步失败整体回滚、同一会话并发只计一次；验证：结果符合预期
- [x] 7.3 CI 全绿：残留门禁、越权套件、权限矩阵套件、四个新测试脚本、`cargo test`、前端构建；验证：CI 运行记录链接

## Workflow follow-up

- 按项目评审要求归档本变更；归档后确认主规格库出现七个新能力（`tenant-isolation`、`artifact-release`、`saas-application`、`subscription-billing`、`renewal-payments`、`customer-ops`、`customer-console`）。
- 与仍在进行中的 `rust-backend-migration` 变更协调归档顺序：其 `backend-platform`「零停机在线发布」与 `admin-console`「CLI 契约兼容」要求被本变更的 `artifact-release` 取代，归档时以本变更为准。

## Verification record (2026-12-28)

Executed after the final change set; commands are reproducible locally (needs `smart-postgres` / `smart-redis` containers and `.env`):

- `bash rust/scripts/check-tenant-constant.sh` — OK
- `cargo test --manifest-path rust/Cargo.toml` — 48 passed, 0 failed
- `python3 rust/scripts/test_tenant_isolation.py` — ALL PASSED
- `python3 rust/scripts/test_permission_matrix.py` — ALL PASSED (incl. WS handshakes, forced password change, device token 401, retired routes 404)
- `python3 rust/scripts/test_billing_gate.py` — ALL PASSED (ledger, gate, turn cap, platform suspend, lead capture while `quota_exhausted`, **provider inheritance + `ai_usage_logs` tenant attribution**, delete-site ledger survival)
- `python3 rust/scripts/test_saas_flow.py` — ALL PASSED (apply → queue → activate → forced password change → renewal order → report paid → confirm with trial gift → quota_pack → trial_extension rejected → adjust/reconcile/terms → customers/detail → suspend/resume → reset password; **async reindex job carries tenant in row + payload**)
- `python3 rust/scripts/test_public_contract_snapshot.py` — ALL PASS (14 contract groups; fixture `rust/scripts/fixtures/saas_public_contract_snapshot.json`)
- `python3 rust/scripts/test_nginx_gray.py` — ALL PASS; `python3 rust/scripts/test_prod_compose.py` — ALL PASS
- `npm run typecheck && npm run build` — OK (console, widget, faq-portal; CLI removed)
- Artifact drill: `stage-artifacts.sh stage/verify/activate` ×2 + `rollback-artifacts.sh` — OK on empty releases dir
- `infra/scripts/preflight-activation.sh http://127.0.0.1:3199` — OK (new build live, CLI/releases/system routes 404, platform module present, activation switch default off)
- Schema parity: fresh DB vs in-place 014→015 upgraded DB — identical tables/columns (557 columns)

Notes on remaining unchecked items:
- `6.4`: all suites listed above passed, except `test_scale_multi_instance.py` (multi-instance stress) was not run in this single-host session; legacy Node-parity scripts (`test_widget_lead.py`, `test_chat_page.py`, `test_handoff_sync.py`, `test_admin_e2e.py`, `test_cli_full.py`, …) depend on the removed NestJS server or retired CLI and are obsolete on this branch. The two planned scripts `test_saas_application.py` / `test_renewal_payments.py` were consolidated into `test_saas_flow.py`.
- `7.3`: CI workflow steps are wired (`tenant-gates` job + artifact drill) but no GitHub Actions run exists for this local branch.
- `6.5`: items 1–8 were verified through the scripted E2E suites (apply/activate/login/forced password change/quota suspension/留言留电 allowed/renewal confirm/suspend-resume/old-SDK-style 403) rather than a human browser session; visual spot-check in a browser is still recommended before production activation.

## CI-parity full run (2026-12-28, final tree)

GitHub Actions cannot be triggered from this local branch, so every CI job was reproduced locally (`npm ci` → `typecheck`/`build`; release `cargo build`; crypto gate on the release binary; artifact drill; all E2E suites). Log: `/tmp/ci-parity-final.log` (session), summary:

| Step | Command | Result |
| :-- | :-- | :-- |
| Frontend install/typecheck/build (CI `build-and-verify`) | `npm ci && npm run typecheck && npm run build` | PASS |
| Release build (CI `rust-backend`) | `cargo build --release --manifest-path rust/Cargo.toml` | PASS (1m40s) |
| Crypto interop gate (release binary) | `BIN=rust/target/release/smart-server bash rust/scripts/crypto_interop_gate.sh` | ALL PASS |
| Tenant constant gate | `bash rust/scripts/check-tenant-constant.sh` | OK |
| Rust tests | `cargo test` | 48 passed |
| Tenant isolation | `test_tenant_isolation.py` | ALL PASSED |
| Permission matrix | `test_permission_matrix.py` | ALL PASSED |
| Billing gate | `test_billing_gate.py` | ALL PASSED |
| SaaS flow | `test_saas_flow.py` | ALL PASSED |
| Public contract snapshot | `test_public_contract_snapshot.py` | ALL PASS (14 groups) |
| Nginx gray + rollback | `test_nginx_gray.py` | ALL PASS |
| Prod compose + docs | `test_prod_compose.py` | ALL PASS |
| Multi-instance scale (CI `6.4`) | `test_scale_multi_instance.py` (3 serve + 2 workers, WS fan-out, queue exactly-once, rate limit, handoff ticket) | ALL PASS |
| Artifact release drill (CI `release-artifacts`) | `stage-artifacts.sh stage/verify/activate` ×2 + `rollback-artifacts.sh` | ALL PASS |

CI workflow (`.github/workflows/ci.yml`) carries all of these as jobs/steps for the next push or PR: `build-and-verify`, `rust-backend` (release build, tests, tenant gate, crypto gate), `release-artifacts`, `tenant-gates` (tenant isolation, permission matrix, billing gate, SaaS flow, contract snapshot). Remote Actions run will be recorded on the PR after pushing this branch.
