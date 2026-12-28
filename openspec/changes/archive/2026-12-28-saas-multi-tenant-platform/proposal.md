# Proposal

## Why

系统目前是「一家企业自用」的形态：所有管理员看到所有站点、后端 100 多处写死同一个默认租户、没有「客户」概念也没有计费，无法对外销售。本次把它改造成可对外销售的 SaaS 平台：客户在平台官网聊天窗申请、后台电话确认后开通、客户自助配置并嵌入脚本、按会话计次、免费次数用尽或年费到期自动暂停 AI 并引导续费（支付宝静态收款码 + 后台确认到账）、平台实时掌握客户使用情况。完整设计见 `docs/superpowers/specs/2026-12-28-saas-multi-tenant-platform-design.md`（评审修订版）。

## What Changes

- **真多租户**：一个客户 = `tenants` 表一行；现有默认租户成为「平台租户」。全部管理端查询由写死的默认租户改为「登录者所属租户」，公开路径取站点所属租户；跨租户代码只有新写的客户运营模块。
- **角色与授权**：新增客户角色 `tenant_owner` / `tenant_agent`。`/api/v1/platform/*` 与模型供应商、场景路由、AI 策略、示例站初始化要求**平台运营资格**（真实管理员账号、已改初始密码、启用、平台租户、`super_admin` 或 `ops`）；平台坐席与所有客户禁止。首次改密期间服务端只放行读取本人身份、改密、退出。
- **CLI 与在线发布退役（BREAKING）**：SaaS 服务端不注册 `/api/v1/cli/*`、`/api/v1/releases*`、`/api/v1/system/*`（404，无管理员例外）；设备令牌对管理 API 与 WebSocket 一律 401；切换时统一撤销设备、使待配对记录失效；`web:deploy` 权限域不再签发或消费；移除 `/cli` 页面、设备角标、`apps/cli` 与 `skills/smart-admin` 发行入口；网关去掉专用部署代理。发布改由受控 CI 发布版本化 Rust 镜像与匹配的 Console / widget / FAQ 主题制品到只读静态目录。FAQ 主题目录改为业务读取接口 `GET /api/v1/faq/themes`。
- **WebSocket 按租户与受众投递**：`/ws` 目前把全部实时事件广播给所有已登录客户端，改为只投递登录者租户的事件；申请、报告付款、暂停等运营事件还要求平台运营资格；账号被禁用、重置密码或降权时失效既有连接。
- **AI 供应商继承**：客户租户没有自己的模型供应商时继承平台租户的；用量记在客户头上。
- **官网申请与开通**：仅平台设置指定的官网站点（`applySiteId`）受理申请表单（企业名称 / 站点名称 / 联系人 / 手机号），自动回复"将电话联系确认"，进入申请队列；后台填写免费次数、年费（可选年费每年包含会话量、试用有效期、站点域名）一键开通，事务内创建租户 + 订阅 + 首个试用账期 + 站点 + 客户管理员 + 提示词模板副本并计算服务状态；登录名 = 企业名称 + 手机号，初始密码只显示一次；支持手动录入开通与拒绝。客户开通由开关控制，默认关闭。
- **账期与流水账本**：新增 `billing_periods`（每客户一条试用期，之后每笔续费一条独立正式期，同租户不重叠）与 `billing_usage`（首次成功回复产生一条不可变流水，删站不删）。账期决定权益、流水决定已用；订阅计数与站点服务状态只是投影。客户缺少订阅视为数据异常，拒绝模型请求并告警。
- **按会话计次与闸门**：一个会话计 1 次，仅在模型**成功**回复时记账（降级、非模型回复、沙盒、平台租户不计），同一会话只记一次且归入准入时的账期。服务状态按统一规则在每次准入时以数据库当前时间评估：租户非 active → 平台暂停；无有效账期 → 到期；有限额度已用 ≥ 额度 → 额度用尽；否则 ok。额度用尽或到期 → 新会话 403、已计费旧会话可续聊（每会话最多再 50 条 AI 回复）；平台暂停 → 一律 403。后台 AI 功能（向量化、FAQ 生成、线索清洗、副驾、质检、提示词联调）在入口与 worker 调用模型前实时评估，手动暂停始终拒绝。
- **按会话恢复（BREAKING，公开接口新增字段）**：`bootstrap.aiEnabled` 只表示可否新开对话；同步接口 `GET /api/v1/widget/conversations/{id}/messages` 新增 `canContinue`，服务端校验站点、会话与同步凭据后按闸门规则返回；挂件与独立对话页只在它为真时恢复旧会话输入。对话接口新增 403 码 `QUOTA_EXHAUSTED / SUBSCRIPTION_EXPIRED / TENANT_SUSPENDED / DAILY_LIMIT_REACHED`（既有 `SITE_PAUSED` 不变）。FAQ 帮助中心不受影响。
- **续费**：客户按订阅条款快照创建续费订单（同租户同时只允许一笔待付续费单），扫码付款后报告；平台确认到账只允许「已报告 → 已支付」，并按订单快照开新正式期：首次转正式在到账时结束试用并把未用试用次数赠入首年；提前续费排到已付正式期之后（显示"已付款、待生效"）；加购与延期绑定目标账期；所有权益变更后按统一规则重算，不直接写"恢复"；平台手动暂停不因到账解除。
- **平台客户运营**：客户列表（实时用量、状态、预警筛选、15 秒轮询）、客户详情（订阅 / 账期 / 订单 / 用量趋势 / 成员 / 操作）、开通申请队列、平台设置（收款码上传、默认定价、文案、官网申请表单一键配置）。
- **客户视角后台**：同一 Console 按角色渲染两套导航；首次登录强制改密（服务端强制）；额度 / 到期横幅；「三步上线」清单；单站点客户默认选中该站点；团队成员管理；用量与续费页仅客户管理员可见，坐席从 `/auth/me` 取工作台提示。
- **迁移与上线**：`015_saas_multi_tenant.sql` 一次完整交付（含全部表、索引、约束与设备撤销语句），登记后不再追加；Step 1 同时完成扩表、隔离与 CLI 退役；所有 API / WS / worker 实例支持多租户、账期与新授权后才启用生产开通；禁止把流量切回旧单租户服务。
- 新增 CI 门禁：`DEFAULT_TENANT_ID` 残留检查、跨租户越权测试套件、权限矩阵测试。

## Capabilities

### New Capabilities

- `tenant-isolation`: 多租户隔离——登录者租户绑定、平台 / 客户角色与权限域、平台运营资格、首次改密期间的服务端限制、CLI 设备凭据失效、WebSocket 按租户与受众投递及连接失效、自定义域名跨租户 Host 分流、AI 供应商继承、越权测试与常量残留门禁。
- `artifact-release`: 制品发布与 CLI 退役——配对 / 设备 / 在线发布 / 系统热更接口下线，`/cli` 页面与客户端、技能包移除，`web:deploy` 退役，FAQ 主题目录改为业务读取接口，网关去除部署代理，版本化制品经 CI 发布到只读静态目录并支持空卷首启与回滚。
- `saas-application`: 官网申请与开通——指定官网站点的申请表单、申请队列与手机号去重、开通开关、一键开通事务（含首个试用账期）、初始密码一次性展示、手动录入开通、拒绝。
- `subscription-billing`: 账期、流水与闸门——账期与不可变流水、按成功回复计次、统一服务状态判定、会话准入与旧会话续聊规则、按会话恢复、后台 AI 闸门、沙盒会话边界、平台手动暂停与按账期调整额度、按流水对账。
- `renewal-payments`: 续费与订单——续费订单快照、报告付款、确认到账开新账期、首次转正式结转、提前续费排期、加购 / 延期绑定账期、修改条款、订单历史。
- `customer-ops`: 平台客户运营——客户列表聚合与预警、客户详情、实时提醒、平台设置、收款码上传、官网申请表单一键配置。
- `customer-console`: 客户自助控制台——角色导航、首次登录强制改密、用量与续费页、团队成员管理、额度与到期横幅、三步上线清单、单站点默认选中。

### Modified Capabilities

（无——主规格库 `openspec/specs/` 当前为空，前一变更 `rust-backend-migration` 仍在进行中、尚未归档同步。注意：该变更的 `backend-platform`「零停机在线发布」与 `admin-console`「CLI 契约兼容」要求与本变更的 CLI 退役相互取代，归档时需协调顺序，以本变更的 `artifact-release` 为准。本变更对访客对话入口与管理台鉴权的跨切要求由上述新能力各自拥有。）

## Impact

- **后端（Rust）**：保留的 7 个 `admin_*.rs` 控制器做租户绑定替换；`cli_auth.rs` 与 `admin_releases.rs` 的发布 / 系统热更部分退役（表与审计保留）；`widget*.rs`、`chat_page*.rs`、`faq_public.rs`、`faq_portal.rs`（含 `resolve_site_by_host`）改取站点租户；`realtime.rs` 增加租户、受众与连接失效（19 处 emit 调用）；`ai_gateway.rs` 供应商继承回退；3 处 `async_jobs` 入队携带租户；新增 `tenant.rs`、`billing.rs`、`saas.rs`、`admin_platform.rs`、`admin_billing.rs`；`auth.rs` 角色、运营资格与改密限制；新增沙盒预览接口；`GET /api/v1/faq/themes`。
- **数据库**：迁移 015——`tenants` / `admin_users` / `sites` / `conversations` / `payment_orders` 加列，新表 `subscriptions`、`billing_periods`、`billing_usage`、`payment_orders`、`saas_applications`、`platform_settings`，撤销设备与待配对记录的数据语句；现有数据全部归入平台租户，无回填。
- **前端**：`apps/console` 移除 `/cli` 页与客户端依赖、主题选择迁移、新增 6 个页面、路由守卫、角色导航、横幅、强制改密、沙盒切到新预览接口；`apps/widget/src/smart.js` 申请表单字段、按会话恢复、留言模式；`apps/widget/src/chat-page.js` 同样的恢复语义。
- **仓库与工程**：移除 `apps/cli`、`skills/smart-admin` 及相关 npm 脚本；`infra/nginx/default.conf.template` 去除部署代理；新增 CI 制品发布流水线与回滚脚本；新增 CI 脚本 `check-tenant-constant.sh`、`test_tenant_isolation.py`、`test_permission_matrix.py`、`test_billing_gate.py`、`test_saas_application.py`、`test_renewal_payments.py`。
- **API**：新增 `/api/v1/platform/*`（平台运营）、`/api/v1/billing/*`（客户管理员）、`/api/v1/sandbox/*`（预览）、`/api/v1/faq/themes`、`/api/v1/public/platform-profile`；扩展 `/api/v1/auth/me`、`/api/v1/widget/bootstrap`、同步接口；下线 `/api/v1/cli/*`、`/api/v1/releases*`、`/api/v1/system/*`。
- **运维 / 文档**：发布与回滚流程改为 CI 制品；`docs/13-系统运行使用手册.md` 增补客户开通与续费并移除 CLI 章节；`docs/14`、`docs/15` 同步；README 文档索引与架构说明更新。
- **非目标**：在线支付接口、短信 / 邮件通知、自助找回密码、发票、客户多站点引导、BYOK、impersonation、RLS、任何形式的 CLI（含平台内部）。
