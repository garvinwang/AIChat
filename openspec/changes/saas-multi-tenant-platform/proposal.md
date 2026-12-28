# Proposal

## Why

系统目前是「一家企业自用」的形态：所有管理员看到所有站点、后端 100 多处写死同一个默认租户、没有「客户」概念也没有计费，无法对外销售。本次把它改造成可对外销售的 SaaS 平台：客户在平台官网聊天窗申请、后台电话确认后开通、客户自助配置并嵌入脚本、按会话计次、免费次数用尽或年费到期自动暂停 AI 并引导续费（支付宝静态收款码 + 后台确认到账）、平台实时掌握客户使用情况。完整设计见 `docs/superpowers/specs/2026-12-28-saas-multi-tenant-platform-design.md`。

## What Changes

- **真多租户**：一个客户 = `tenants` 表一行；现有默认租户成为「平台租户」。全部管理端查询由写死的默认租户改为「登录者所属租户」，公开路径取站点所属租户；跨租户代码只有新写的客户运营模块。
- **角色扩展**：新增客户角色 `tenant_owner` / `tenant_agent`；平台级接口（CLI、发布、系统热更、模型供应商、场景路由、示例站）与新的 `/api/v1/platform/*` 仅平台角色可用；站点增删、域名绑定、密钥轮换、团队管理、计费要求客户管理员。
- **WebSocket 按租户过滤**：`/ws` 目前把全部实时事件广播给所有已登录客户端，改为只转发登录者租户的事件（现有泄露点，必须修）。
- **AI 供应商继承**：客户租户没有自己的模型供应商时继承平台租户的供应商与默认路由；用量记在客户头上。
- **官网申请与开通**：官网站点聊天窗内置申请表单（企业名称 / 站点名称 / 联系人 / 手机号），自动回复"将电话联系确认"，进入申请队列；后台填写免费次数、年费（可选年费包含会话量、试用有效期、站点域名）一键开通，事务内创建租户 + 订阅 + 站点 + 客户管理员 + 提示词模板副本；登录名 = 企业名称 + 手机号，初始密码只显示一次；支持手动录入开通与拒绝。
- **按会话计次与闸门**：一个会话计 1 次，AI 首次成功回复时扣减；额度用尽或到期 → 新会话 403、已计费旧会话可续聊（每会话最多再 50 条 AI 回复）；平台手动暂停 → 一律 403。挂件与独立对话页转「留言留电」模式，线索仍进客户线索池；FAQ 帮助中心不受影响；沙盒不计次；暂停期间后台 AI 功能（向量化、FAQ 生成、线索清洗、副驾、质检）一并暂停。
- **续费**：客户在「用量与续费」看到金额 + 支付宝收款码 → 扫码付款 → 点"我已完成付款" → 平台「待确认到账」实时提醒 → 确认到账后自动续期并恢复；订单分续费 / 加购 / 延长试用三种；首次试用转正式时未用完的免费次数结转为首年赠送；另有审计的免费「调整次数」与按明细对账。
- **平台客户运营**：客户列表（实时用量、状态、预警筛选、15 秒轮询）、客户详情（订阅 / 订单 / 用量趋势 / 成员 / 操作）、开通申请队列、平台设置（收款码上传、默认定价、文案、官网申请表单一键配置）。
- **客户视角后台**：同一 Console 按角色渲染两套导航；首次登录强制改密；额度 / 到期横幅；「三步上线」清单；单站点客户默认选中该站点；团队成员管理。
- **BREAKING（内部）**：`admin_users.role` CHECK 放宽为五值；公开接口 `/api/v1/widget/bootstrap` 新增 `aiEnabled / noticeText / serviceStatus / leadCaptureEnabled` 字段，流式与非流式对话新增 403 码 `QUOTA_EXHAUSTED / SUBSCRIPTION_EXPIRED / TENANT_SUSPENDED / DAILY_LIMIT_REACHED`（既有 `SITE_PAUSED` 不变）。
- 新增迁移 `015_saas_multi_tenant.sql`（纯增量）；新增 CI 门禁：`DEFAULT_TENANT_ID` 残留检查与跨租户越权测试套件。

## Capabilities

### New Capabilities

- `tenant-isolation`: 多租户隔离——登录者租户绑定、平台 / 客户角色与权限域、平台限定与客户管理员限定接口、WebSocket 按租户过滤、自定义域名跨租户 Host 分流、AI 供应商继承、越权测试与常量残留门禁。
- `saas-application`: 官网申请与开通——聊天窗申请表单、申请队列与手机号去重、一键开通事务、初始密码一次性展示、手动录入开通、拒绝。
- `subscription-billing`: 订阅计次与闸门——按会话计次、软限额、服务状态机、惰性到期、已计费旧会话续聊规则、后台 AI 功能闸门、沙盒不计次、平台手动暂停与恢复。
- `renewal-payments`: 续费与订单——静态收款码展示、续费订单创建、报告付款、确认到账生效（续费 / 加购 / 延长试用）、试用转正式结转、免费调整次数、按明细对账。
- `customer-ops`: 平台客户运营——客户列表聚合与预警、客户详情、实时提醒、平台设置、收款码上传、官网申请表单一键配置。
- `customer-console`: 客户自助控制台——角色导航、首次登录强制改密、用量与续费页、团队成员管理、额度与到期横幅、三步上线清单、单站点默认选中。

### Modified Capabilities

（无——主规格库 `openspec/specs/` 当前为空，前一变更 `rust-backend-migration` 仍在进行中、尚未归档同步。本变更对访客对话入口与管理台鉴权的跨切要求由上述新能力各自拥有：对话入口的闸门与留言模式归 `subscription-billing`，角色 / 权限域 / WebSocket 过滤归 `tenant-isolation`。）

## Impact

- **后端（Rust）**：9 个 `admin_*.rs` 控制器约 3.8 万行做租户绑定替换；`widget*.rs`、`chat_page*.rs`、`faq_public.rs`、`faq_portal.rs`（含 `resolve_site_by_host`）改取站点租户；`realtime.rs` 增加租户字段与过滤（19 处 emit 调用）；`ai_gateway.rs` 供应商继承回退；3 处 `async_jobs` 入队携带租户；新增 `tenant.rs`、`billing.rs`、`saas.rs`、`admin_platform.rs`、`admin_billing.rs`；`auth.rs` 角色与权限域扩展。
- **数据库**：迁移 015——`tenants` / `admin_users` / `sites` / `conversations` 加列，新表 `subscriptions`、`payment_orders`、`saas_applications`、`platform_settings`；现有数据全部归入平台租户，无需回填。
- **前端**：`apps/console` 新增 6 个页面、路由守卫、角色导航、横幅、强制改密；`apps/widget/src/smart.js` 申请表单字段与留言模式；`apps/widget/src/chat-page.js` 留言模式。
- **API**：新增 `/api/v1/platform/*`（平台）、`/api/v1/billing/*`（客户管理员）、`/api/v1/public/platform-profile`（公开）；扩展 `/api/v1/auth/me` 与 `/api/v1/widget/bootstrap`。
- **运维 / 文档**：Nginx 不变；新增 CI 脚本 `check-tenant-constant.sh` 与 `test_tenant_isolation.py` 等测试；`docs/13-系统运行使用手册.md` 增补「客户开通与续费」；README 文档索引。
- **非目标**：在线支付接口、短信 / 邮件通知、自助找回密码、发票、客户多站点引导、BYOK、impersonation、RLS、CLI `customers` 子命令。
