# SaaS 多租户平台化改造设计

> 日期：2026-12-28
> 状态：评审修订版，待批准；本设计不保留产品 CLI。
> 关联请求：把现有「单管理员管多站点」的系统改造成可对外销售的 SaaS 平台——客户在平台官网聊天窗申请开通、后台电话确认后填写免费次数与年费并开通、客户自助配置并嵌入脚本、按会话计次、免费次数用尽自动暂停并引导续费（支付宝静态收款码 + 后台确认到账）、平台管理员实时掌握客户使用情况。
> 基线分支：`feat/rust-backend-migration-2`（单一 Rust 后端终态）。建议实施分支 `feat/saas-platform`。
> 方案：三条路径已在前置讨论中对比（见第 5 节），本设计按选定的 **方案一：真多租户 + 单 Console 双视角** 展开。

---

## 1. 意图与为什么

当前系统功能完整（多站点、Hybrid RAG、人机协同、FAQ 门户、CLI 热发布），但它是"一家企业自用"的形态：所有管理员看到所有站点，没有"客户"概念，没有计费。本次改造要把它变成**能卖给多家企业、按年收费的产品**：

1. **获客闭环自动化**：申请 → 电话确认 → 开通 → 客户自助上线，平台只做"确认"和"定价"两件事。
2. **计费与止损**：按会话计次，免费额度用尽或年费到期自动停 AI，杜绝模型成本被无限白嫖。
3. **客户自助**：客户自己配站点、传知识库、复制脚本，不占平台人力。
4. **平台可见**：谁在用、用了多少、谁快用完、谁付了钱——一眼可见，支撑高触达的销售与续费动作。

---

## 2. 目标 / 非目标 / 反目标

### 目标

- **真多租户隔离**：一个客户 = 一个租户。业务数据（站点、访客、会话、消息、线索、知识源与切片、FAQ、关键词、流程、连接器、提示词、质检、异步任务、审计）严格按租户隔离。平台管理员在常规页面只看平台租户自身的数据。
- **官网申请**：平台官网站点的聊天窗内直接填表（企业名称、站点名称、联系人、手机号），自动回复"将电话联系确认"，进入平台"开通申请"队列；同一手机号不重复排队。
- **后台开通**：管理员填写免费次数、年费，可选填写年费包含会话量、试用有效期、站点域名，一键开通。事务内创建：租户 + 订阅 + 站点 + 客户管理员账号 + 提示词模板副本。登录名 = 企业名称 + 手机号；初始密码只显示一次。也支持"手动录入并开通"（客户直接来电、未经官网申请）。
- **客户自助**：登录即见已开通的站点；按角色看到精简导航；在「站点接入」复制脚本嵌入自己网站；管理自己的团队成员；在「用量与续费」看剩余次数、到期日、订单与收款码。
- **计次与暂停**：一个会话计 1 次，在 AI 首次成功回复时扣减；免费额度用尽或服务到期 → AI 停、挂件转"留言留电"模式、客户后台顶部出现续费横幅。
- **续费**：客户在续费页看到金额 + 支付宝收款码 → 扫码付款 → 点"我已完成付款" → 平台"待确认到账"队列实时提醒 → 管理员核对支付宝账单后点"确认到账" → 自动续期并恢复服务。
- **平台客户运营**：客户列表（实时用量、状态、预警）、客户详情（订阅、订单、用量趋势、接入状态、成员、操作）、开通申请队列、平台设置（收款码、默认定价、文案）。
- **零停机上线**：现有数据归入平台租户；保留业务工作流。唯一主动退役的工作流是 CLI 与在线发布，发布转由部署环境完成。

### 非目标（v1 明确不做）

- 在线支付接口（支付宝当面付 / 微信支付）、自动对账、线上退款——数据结构预留 `provider` 字段，接口不做。
- 短信 / 邮件通知、验证码、自助找回密码。
- 发票、合同、多套餐自助购买页、按 Token 计费。
- 一个客户多站点的界面引导（数据模型天然支持，不主动引导、不额外收费策略）。
- 客户自带模型密钥（BYOK）。
- "以客户身份登录"（impersonation）、客户数据导出 / 销毁自动化、PostgreSQL 行级安全（RLS）。
- SaaS 不提供 CLI，包括平台内部使用；不分发客户端或管理技能包，不提供配对、设备令牌、源码导出或在线部署。不是延后到 v1.1。数据库运维、CI 和容器工具不属于产品 CLI。
- 不改变公开业务域名分流；网关须移除旧部署代理，保留挂件、FAQ 静态资源和 Console 的读取路径。

### 反目标（做成这样就算失败）

- 任何形式的跨租户数据可见：列表、详情、聚合、导出、文件、**WebSocket 推送**。
- 免费额度可被绕过（沙盒、非流式接口、旧版缓存 SDK、并发）。
- 除明确退役的发布功能外，平台管理员原有业务页面功能倒退。
- 钱没到账服务就被恢复。
- 迁移破坏现有单租户数据或公开接口契约。

---

## 3. 约束

- 技术栈不变：Rust（axum / tokio / sqlx）+ React Console + 原生 JS 挂件；PostgreSQL 16 + pgvector；Redis 7。
- 公开契约只增不改：`/api/v1/widget/*`、`/chat/:siteKey`、FAQ 公开接口新增字段，不改已有字段语义；已有 403 `SITE_PAUSED` 行为保留。
- 迁移链：新增 `rust/migrations/015_saas_multi_tenant.sql`，仅增量（新表、新列、放宽 CHECK），在 `migrate/mod.rs` 的 `MIGRATIONS` 列表续写。
- 无短信 / 邮件通道：密码发放、所有通知都在控制台内完成。
- 支付宝静态收款码：到账由人工确认；系统必须让"核对"足够好做——每笔订单有订单号、金额、客户填写的付款备注、申请时间。
- 现有安全护栏全部保留：SSRF 拦截、Magic Bytes 校验、SVG 禁令、HMAC / JWT 验签、各类限流。
- 加密互操作不变：`APP_MASTER_KEY` AES-256-GCM、JWT 签名逻辑不动。

---

## 4. 现状（关键事实，均在代码核实）

1. **单租户事实**：`rust/crates/smart-server/src/migrate/mod.rs` 定义 `DEFAULT_TENANT_ID = 11111111-1111-4111-8111-111111111111`，在 `admin_*.rs`、`widget*.rs`、`ai_*`、`jobs` 入队处等 100+ 处直接绑定；`tenants` 表只有一行；所有表的 `tenant_id` 都是默认租户。
2. **鉴权**：`auth.rs::require_auth` 返回 `Actor { actor_type, actor_id, actor_label, role, scopes, tenant_id, username, device_id, ip }`；角色 `super_admin | ops | agent`（DB CHECK 约束）；登录用户名全局唯一（迁移 007）；登录限流 12 次 / 5 分钟 / IP + 用户名；`PATCH /api/v1/auth/password` 改密后旧 JWT 失效。
3. **公开入口的停用开关**：`sites.status = 'paused'` 在以下位置有检查：`widget.rs::prepare_chat_session`、`admin_misc.rs`（bootstrap / ping / 非流式 chat）、`widget_sync.rs`、`widget_lead.rs`、`chat_page_render.rs`、`faq_public.rs`、`faq_portal.rs`。bootstrap 对 paused 返回 `{ status: 'paused', disabledReason: 'SITE_PAUSED' }`，挂件据此不挂载。
4. **会话与 AI 回复**：`prepare_chat_session` 在请求无 `conversation_id` 时 INSERT `conversations`；`widget_stream.rs::persist_ai_result` 在 AI 成功后 INSERT `messages(sender_type='ai')` 并更新会话计数。流式接口在 prepare 阶段出错直接返回 HTTP 4xx JSON（含 `code`）；挂件对非 2xx 响应已有降级处理（`smart.js` 约 L1382）。
5. **AI 网关**：`ai_gateway.rs::RuntimeResolver::load_tenant(tenant_id)` 按租户从 DB 加载供应商与场景路由并缓存；`log_usage` 以传入的 `tenant_id` 写 `ai_usage_logs`；`widget_stream.rs::build_ai_payload` 写死 `tenantId: DEFAULT_TENANT_ID`。场景路由有 `daily_token_limit` 预算检查。
6. **WebSocket 泄露点**：`realtime.rs` 的 `/ws` 只校验 JWT 有效性，不解析身份；`handle_socket` 把全部 envelope（`conversation` / `lead` / `job`）转发给所有已连接客户端，envelope 没有租户字段。
7. **留电表单已支持自定义字段**：`marketing_config_json.leadFormConfig` 含 `customFields[{ key, label, required }]` 与 `submitText`；挂件卡片渲染自定义字段并 POST 到 `/api/v1/widget/lead`（含 `customFields`、`captureChannel`、`company`、`name`、`phone`），返回 `confirmText` 作为 AI 消息展示；限流 10 次 / 分钟 / 站点 / IP；`normalize_china_phone` 校验手机号。
8. **提示词模板**：`agent_prompts` 按租户隔离，`is_builtin` 模板由 `migrate/prompts.rs::builtin_prompt_seeds()` 种入默认租户；`sites.prompt_id` 绑定站点生效模板。
9. **遥测**：`sites.widget_last_seen_at / last_origin / last_page_url / sdk_version / boot_count`；`build_installation_telemetry` 得出 `not_installed | preview_only | connected`。
10. **Console**：`App.tsx` 扁平路由 15 页；`Layout.tsx` 导航只用 `role !== 'agent'` 控制 CLI 入口；`apiFetch` 遇 401 跳登录；`ActorInfo` 没有租户信息。
11. **存储**：品牌图存 `data/storage/sites/{site_id}/brand/`，公开读取 `/api/v1/public/site-assets/{site_id}/{filename}`，Magic Bytes 校验（仅 PNG/JPEG/WebP/GIF/ICO）。
12. **异步任务**：`async_jobs(tenant_id, type, payload_json)`，`jobs_queue.rs` 按 `type + payload` 分发执行；各入队处绑定 `DEFAULT_TENANT_ID`。
13. **Nginx**：管理台 SPA 与 `/api/` 仅 `CONSOLE_HOST_REGEX` 域名可达；`/chat/`、`/widget/`、`/api/v1/widget/`、`/api/v1/public/` 全域名放行。
14. **代码量**：9 个 `admin_*.rs` 约 3.8 万行；`/api/v1` 下 82 条管理路由。

---

## 5. 方案（Approaches）

| 方案 | 做法 | 取舍 | 结论 |
| :-- | :-- | :-- | :-- |
| **一 · 真多租户 + 单 Console 双视角** | 每客户一租户；业务查询绑定登录者租户；供应商与客户运营按平台运营权限授权；同一 Console 按角色渲染导航 | 改动面最大，必须配越权测试与租户常量门禁；可扩展到多站点 | **选定** |
| 二 · 轻量站点归属 | 不动租户，`sites` 加归属字段，按"可见站点列表"过滤 | 数组型"空数组 = 全局通用"资产会全平台可见；按租户建的索引用不上；AI 网关按租户解析要另起一套；半吊子模型 | 否决 |
| 三 · 独立客户门户 | 新建客户门户应用 + 租户隔离接口面，现有后台原样留给平台 | 隔离最硬、零回归；但 11 个页面与接口重复实现，长期双份维护 | 否决 |

---

## 6. 已定决策

### 用户已定

- **D1 计费口径**：按会话。一个访客的一次会话 = 1 次，在 AI 首次成功回复时扣减；欢迎语、留电卡、人工坐席回复不计。
- **D2 付款**：支付宝静态收款码 + 后台人工确认到账；订单 / 订阅数据结构为将来接入"当面付"预留。
- **D3 架构**：方案一。
- **D18 产品边界**：平台和客户均不保留 CLI；已有设备不享有兼容期或隐藏管理通道。退役顺序及部署替代方案见 11.7、16。

### 我的裁定（可改，交付时请一并核对）

- **D4** 暂停期挂件保留"留言留电"，访客留下的线索仍进客户的线索池。
- **D5** FAQ 帮助中心不受计费暂停影响（不耗模型成本，避免伤及客户的终端用户）；只有 AI 对话（挂件 + 独立对话页）受控。
- **D6** 平台管理员在常规页面只看平台租户数据；客户业务数据只在「客户运营」看聚合；v1 不做 impersonation。
- **D7** 登录名 = 去除空格的企业名称 + 11 位手机号（如 `智云科技13800138000`），登录不区分大小写；初始密码 10 位随机、开通结果弹窗只显示一次，首次登录强制改密。
- **D8** 客户角色两种：`tenant_owner`（客户管理员）、`tenant_agent`（坐席，界面只见总览 / 会话协同 / 线索）。权限域：`tenant_agent = read, ops:write`（坐席要回复 / 接管 / 交还 / 处理线索，这些现在都在 `ops:write` 下）；`tenant_owner = read, ops:write, auth:admin, billing`。坐席在界面看不到知识库 / 站点页，但 API 层不做更细的拆分——那是客户自己租户内的数据，由客户自行管理员工；v1 不引入细粒度权限域。**租户敏感操作额外要求 `tenant_owner` 角色**（不看权限域）：站点增删 / 暂停、域名白名单与自定义域名绑定、HMAC 密钥轮换、团队成员管理、计费与订单。
- **D9** 软限额：会话开始时只"检查"，AI 首次成功回复后才"扣减"；失败 / 降级回复不计；并发导致的少量超额接受。**已计费的旧会话在额度用尽 / 到期后仍可继续聊**（这正是"按会话计费"对客户的承诺），但设硬上限：租户处于非 ok 状态期间，单个会话 `ai_turn_count ≥ 50` 后不再给 AI 回复。**平台手动暂停（suspended）是熔断开关**：新旧会话一律 403。
- **D10** 沙盒与后台预览对话不计次（`conversations.is_sandbox`）。
- **D11** 开通时把平台内置提示词模板复制进客户租户（客户可编辑），站点绑定默认模板。
- **D12** 订单三种：`renewal`（续 12 个月）、`quota_pack`（加购会话量）、`trial_extension`（延长试用期）；另有免费的"调整次数"操作（必填原因，审计）。
- **D13** 平台手动暂停客户（`tenants.status = 'suspended'`）与计费暂停分离，都能让 AI 停，但原因码不同、文案不同。
- **D14** 平台设置集中存收款码、默认免费次数、默认年费、各类文案、客服电话；登录页展示"忘记密码请联系平台客服"。
- **D15** 开通时保存年费条款，下单时冻结报价，到账时按该订单快照创建账期。试用转正式从到账时起算，未用试用次数赠入首年；正式期提前续费排到当前已付期限之后，不改本期，后续年度不结转。
- **D16** 计费暂停时默认关闭后台模型功能，`blockBackendAiWhenSuspended` 只可放开计费原因导致的后台限制。手动暂停始终关闭模型；旧会话例外仅适用于 D9 的计费暂停。
- **D17** 客户可以自助绑定自己的 FAQ / 独立对话域名（沿用现有功能）；按 Host 分流改为全平台按域名查站点再取租户，域名全局唯一，客户只能管理自己站点的域名。

---

## 7. 总体架构

```mermaid
flowchart LR
  subgraph Visitor["访客 / 潜在客户"]
    OFF["平台官网聊天窗<br/>申请开通表单"]
    CUST["客户官网挂件 / 独立对话页"]
  end

  subgraph Console["管理台 Console（同一 React 应用，按角色两种视角）"]
    CVIEW["客户视角<br/>总览 / 会话 / 线索 / 站点接入 / 知识 / 提示词 / 流程 / 团队 / 用量续费"]
    PVIEW["平台视角<br/>保留的业务页面 + 客户运营（申请 / 客户 / 设置）"]
  end

  subgraph Rust["Rust 后端"]
    AUTH["鉴权：Actor.tenant_id + 角色"]
    SCOPE["租户过滤（全部管理端查询）"]
    APPLY["申请模块 saas_applications"]
    BILL["计费模块：订阅 / 订单 / 计次闸门"]
    OPS["客户运营模块（跨租户聚合，仅平台角色）"]
    GW["AI 网关：客户租户无供应商 → 继承平台租户"]
    WS["WebSocket：按租户过滤"]
  end

  OFF -->|"/api/v1/widget/lead captureChannel=saas_apply"| APPLY
  CUST -->|"/api/v1/widget/*"| BILL
  BILL -->|service_status| CUST
  CVIEW --> AUTH --> SCOPE
  PVIEW --> AUTH --> OPS
  SCOPE --> GW
  OPS --> BILL
  APPLY -->|确认开通| BILL
  WS --> CVIEW
  WS --> PVIEW
```

核心原则一句话：**现有管理端代码只认"登录者的租户"；跨租户的代码只有新写的「客户运营」模块，天生带租户维度。** 这样 3.8 万行管理端代码的改造是纯机械替换，不需要在每个查询里引入"平台管理员看全部"的分支。

---

## 8. 角色与权限模型

| 角色 | 所属租户类型 | 可见页面 | 说明 |
| :-- | :-- | :-- | :-- |
| `super_admin` | 平台 | 保留的业务页 + 客户运营（客户列表 / 开通申请 / 平台设置） | 唯一能管理超管 |
| `ops` | 平台 | 同上 | 不能管理超管 |
| `agent` | 平台 | 现有坐席业务页 | 仅平台自身业务，不见客户运营 |
| `tenant_owner` | 客户 | 总览 / 质检、会话协同、线索、站点接入 / 沙盒、知识中心（知识 / FAQ / 关键词）、提示词、流程护栏、团队成员、用量与续费 | **不见**：模型配置、平台用户管理、客户运营 |
| `tenant_agent` | 客户 | 总览、会话协同、线索 | 坐席 |

规则：

- `admin_users.role` CHECK 放宽为五值；新增不变量：**平台角色只能存在于平台租户，客户角色只能存在于客户租户**（`users_create` / `users_update` 校验，DB 层以触发器兜底可选）。
- 保留各平台角色原有业务权限，不再签发或消费 `web:deploy`。客户权限按 D8。
- `require_platform` 是运营授权，不仅是租户判断：所有 `/api/v1/platform/*`（含只读、确认到账、重置密码、收款码与平台设置）均要求已改初始密码、启用的真实管理员账号，`tenants.kind = 'platform'` 且 `role IN ('super_admin','ops')`。平台 `agent` 与所有客户均禁止，设备凭据不构成任何 SaaS 身份。WS 的运营事件使用同一谓词。
- 新增 `require_tenant_owner(...)`：客户租户内要求角色为 `tenant_owner`，用于租户敏感操作（D8 列表）。平台角色对自己的租户不受此限。
- `/api/v1/users*`：按登录者租户过滤；平台角色只能授予平台角色，`tenant_owner` 只能授予客户角色（`auth:admin` 已授予 owner）；不能停用 / 降级自己；不能降级 / 停用最后一个 owner。
- 模型配置和示例站初始化要求 `require_platform`；旧发布与配对 API 下线（11.7）。
- `/api/v1/ai/usage`：客户角色可见，但只看自己租户的用量（只展示 Token 与调用次数，不展示供应商密钥信息）。

---

## 9. 数据模型（迁移 `015_saas_multi_tenant.sql`）

全部为增量；现有默认租户保持 `kind = 'platform'`。

```sql
-- 1. 租户表升级
ALTER TABLE tenants
  ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'platform'
    CHECK (kind IN ('platform', 'customer')),
  ADD COLUMN IF NOT EXISTS status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active', 'suspended', 'closed')),
  ADD COLUMN IF NOT EXISTS company_name TEXT,
  ADD COLUMN IF NOT EXISTS contact_name TEXT,
  ADD COLUMN IF NOT EXISTS contact_phone TEXT,
  ADD COLUMN IF NOT EXISTS suspend_notice_text TEXT NOT NULL DEFAULT '',
  ADD COLUMN IF NOT EXISTS notes TEXT NOT NULL DEFAULT '',
  ADD COLUMN IF NOT EXISTS activated_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS closed_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS source_application_id UUID;
CREATE INDEX IF NOT EXISTS idx_tenants_kind_status ON tenants(kind, status);

-- 2. 角色放宽 + 首次登录强制改密
ALTER TABLE admin_users DROP CONSTRAINT IF EXISTS admin_users_role_check;
ALTER TABLE admin_users
  ADD CONSTRAINT admin_users_role_check
    CHECK (role IN ('super_admin', 'ops', 'agent', 'tenant_owner', 'tenant_agent'));
ALTER TABLE admin_users
  ADD COLUMN IF NOT EXISTS must_change_password BOOLEAN NOT NULL DEFAULT FALSE;

-- 3. 站点服务状态（计费 / 平台侧，区别于客户自己操作的 sites.status）
ALTER TABLE sites
  ADD COLUMN IF NOT EXISTS service_status TEXT NOT NULL DEFAULT 'ok'
    CHECK (service_status IN ('ok', 'quota_exhausted', 'expired', 'suspended'));

-- 4. 会话计费标记
ALTER TABLE conversations
  ADD COLUMN IF NOT EXISTS billed_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS subscription_id UUID,
  ADD COLUMN IF NOT EXISTS is_sandbox BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX IF NOT EXISTS idx_conversations_subscription_billed
  ON conversations(subscription_id, billed_at) WHERE subscription_id IS NOT NULL;

-- 5. 订阅：每客户一行。条款用于报价，当前用量与状态字段仅为投影。
CREATE TABLE IF NOT EXISTS subscriptions (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  status TEXT NOT NULL DEFAULT 'trial'
    CHECK (status IN ('trial', 'active', 'suspended', 'expired')),
  suspension_reason TEXT NOT NULL DEFAULT ''
    CHECK (suspension_reason IN ('', 'quota_exhausted', 'trial_expired', 'period_ended')),
  trial_quota_total INTEGER NOT NULL DEFAULT 0,
  trial_quota_used INTEGER NOT NULL DEFAULT 0,
  trial_expires_at TIMESTAMPTZ,                  -- NULL = 试用不限期
  included_conversations_per_period INTEGER,     -- 谈定条款：正式期每年包含会话量，NULL = 不限
  included_conversations INTEGER,                -- 本期实际额度（含加购 / 首年结转赠送），NULL = 不限
  included_used INTEGER NOT NULL DEFAULT 0,
  period_start TIMESTAMPTZ,
  period_end TIMESTAMPTZ,
  renewal_price_cents INTEGER NOT NULL DEFAULT 0,-- 续费时的默认年费
  currency TEXT NOT NULL DEFAULT 'CNY',
  daily_conversation_limit INTEGER,              -- NULL = 不限；可选防滥用
  notes TEXT NOT NULL DEFAULT '',
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_subscriptions_tenant ON subscriptions(tenant_id);
CREATE INDEX IF NOT EXISTS idx_subscriptions_status ON subscriptions(status, updated_at DESC);

-- 6. 订单（静态码 v1；预留 provider 对接当面付）
CREATE TABLE IF NOT EXISTS payment_orders (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES tenants(id) ON DELETE CASCADE,
  order_no TEXT NOT NULL UNIQUE,                 -- 例：SO-20261228-0001
  kind TEXT NOT NULL DEFAULT 'renewal'
    CHECK (kind IN ('renewal', 'quota_pack', 'trial_extension')),
  amount_cents INTEGER NOT NULL CHECK (amount_cents >= 0),
  currency TEXT NOT NULL DEFAULT 'CNY',
  period_months INTEGER,                         -- renewal: 12
  included_conversations INTEGER,                -- renewal: 下单时的年费条款快照；quota_pack: N
  extend_days INTEGER,                           -- trial_extension: N
  status TEXT NOT NULL DEFAULT 'pending_payment'
    CHECK (status IN ('pending_payment', 'paid_reported', 'paid', 'cancelled')),
  payment_method TEXT NOT NULL DEFAULT 'alipay_qr_static',
  provider TEXT NOT NULL DEFAULT 'static',
  provider_trade_no TEXT,
  notify_payload_json JSONB NOT NULL DEFAULT '{}'::jsonb,
  payer_note TEXT NOT NULL DEFAULT '',           -- 客户点"我已付款"时填写的备注
  paid_reported_at TIMESTAMPTZ,
  confirmed_at TIMESTAMPTZ,
  confirmed_by UUID REFERENCES admin_users(id) ON DELETE SET NULL,
  confirm_note TEXT NOT NULL DEFAULT '',
  created_by_type TEXT NOT NULL DEFAULT 'customer',   -- customer | platform
  created_by_id TEXT NOT NULL DEFAULT '',
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_payment_orders_tenant_created
  ON payment_orders(tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_payment_orders_status_reported
  ON payment_orders(status, paid_reported_at DESC);
CREATE UNIQUE INDEX IF NOT EXISTS uq_open_renewal ON payment_orders(tenant_id)
  WHERE kind = 'renewal' AND status IN ('pending_payment','paid_reported');

-- 7. 开通申请
CREATE TABLE IF NOT EXISTS saas_applications (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  company_name TEXT NOT NULL,
  site_name TEXT NOT NULL,
  contact_name TEXT NOT NULL,
  phone TEXT NOT NULL,
  source_url TEXT NOT NULL DEFAULT '',
  source_site_id UUID REFERENCES sites(id) ON DELETE SET NULL,
  lead_id UUID,                                   -- 关联平台官网站点的线索
  conversation_id UUID,                           -- 关联申请时的对话
  status TEXT NOT NULL DEFAULT 'pending'
    CHECK (status IN ('pending', 'contacted', 'activated', 'rejected')),
  submit_count INTEGER NOT NULL DEFAULT 1,
  contact_notes TEXT NOT NULL DEFAULT '',         -- 电话沟通记录
  reject_reason TEXT NOT NULL DEFAULT '',
  free_quota INTEGER,
  annual_price_cents INTEGER,
  included_conversations INTEGER,
  trial_days INTEGER,
  site_domain TEXT NOT NULL DEFAULT '',
  activated_tenant_id UUID REFERENCES tenants(id) ON DELETE SET NULL,
  activated_username TEXT NOT NULL DEFAULT '',
  handled_by UUID REFERENCES admin_users(id) ON DELETE SET NULL,
  contacted_at TIMESTAMPTZ,
  activated_at TIMESTAMPTZ,
  rejected_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
-- 同一手机号在待处理 / 已联系状态只允许一条
CREATE UNIQUE INDEX IF NOT EXISTS uq_saas_applications_open_phone
  ON saas_applications(phone) WHERE status IN ('pending', 'contacted');
CREATE INDEX IF NOT EXISTS idx_saas_applications_status_created
  ON saas_applications(status, created_at DESC);

-- 8. 平台设置（平台租户一行）
CREATE TABLE IF NOT EXISTS platform_settings (
  tenant_id UUID PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,  -- 恒为平台租户
  settings_json JSONB NOT NULL DEFAULT '{}'::jsonb,
  updated_by UUID REFERENCES admin_users(id) ON DELETE SET NULL,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
```

**`platform_settings.settings_json` 字段**（均有默认值）：

| 键 | 默认 | 用途 |
| :-- | :-- | :-- |
| `serviceName` | `"AIChat 智能客服"` | 客户视角侧边栏品牌、登录页 |
| `servicePhone` | `""` | 登录页"忘记密码请联系" |
| `alipayQrPath` | `""` | 收款码图片相对存储路径 |
| `alipayAccountName` | `""` | 二维码旁展示的收款账户名 |
| `defaultTrialQuota` | `200` | 开通表单默认免费次数 |
| `defaultAnnualPriceCents` | `980000` | 开通表单默认年费（¥9,800） |
| `defaultTrialDays` | `null` | 试用有效期（天），null = 不限 |
| `applySiteId` | `null` | 承载申请表单的平台官网站点 |
| `applyConfirmText` | 见第 18 节 | 申请提交后的自动回复 |
| `suspendedNoticeText` | 见第 18 节 | 计费暂停时访客看到的提示 |
| `leadCaptureWhenSuspended` | `true` | 暂停期是否保留留言留电 |
| `blockBackendAiWhenSuspended` | `true` | 暂停 / 到期期间是否一并暂停知识向量化、FAQ 生成、线索清洗等后台 AI 功能（D16） |
| `maxAiTurnsWhenSuspended` | `50` | 非 ok 状态下已计费会话允许的 AI 回复总数上限（D9） |
| `renewalGuideText` | 见第 18 节 | 续费页说明 |

**账期与用量（同一迁移 015 的必建表）**：

| 表 | 关键字段与约束 | 用途 |
| :-- | :-- | :-- |
| `billing_periods` | `id` 主键、`tenant_id`、`kind`（trial/annual）、`starts_at`、`ends_at`（仅试用可为空）、`quota_total`（空为不限）、`source_order_id`（正式期唯一且非空）；`UNIQUE(tenant_id,id)` | 每个客户一条初始试用期，之后每笔续费一条独立正式期。时间为左闭右开；锁订阅行后排期，禁止同租户区间重叠。额度调整只改指定期，保留订单或调整审计。 |
| `billing_usage` | `conversation_id` 全局唯一、`tenant_id`、`period_id`、`billed_at`；`(tenant_id,period_id)` 外键指向账期；索引 `(tenant_id,period_id,billed_at)` | 首次成功回复产生一条不可变流水。不引用可级联删除的站点、访客或会话，不保存消息正文。删站不删流水。 |

账期表决定权益，流水决定已用；`conversations.billed_at` 是续聊标记，不是账本。`reconcile` 在订阅锁内按租户及账期汇总流水，修复缓存计数和站点投影，不改订单、不补造消费。

```sql
CREATE TABLE billing_periods (
  id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id UUID NOT NULL REFERENCES subscriptions(tenant_id),
  kind TEXT NOT NULL CHECK (kind IN ('trial','annual')),
  starts_at TIMESTAMPTZ NOT NULL, ends_at TIMESTAMPTZ,
  quota_total INTEGER CHECK (quota_total >= 0),
  source_order_id UUID UNIQUE REFERENCES payment_orders(id),
  UNIQUE (tenant_id,id),
  CHECK (ends_at IS NULL OR ends_at > starts_at),
  CHECK ((kind='trial' AND source_order_id IS NULL) OR
         (kind='annual' AND ends_at IS NOT NULL AND source_order_id IS NOT NULL))
);
CREATE UNIQUE INDEX uq_initial_trial ON billing_periods(tenant_id) WHERE kind='trial';
CREATE INDEX idx_period_start ON billing_periods(tenant_id,starts_at);
ALTER TABLE payment_orders ADD COLUMN target_period_id UUID,
  ADD FOREIGN KEY (tenant_id,target_period_id) REFERENCES billing_periods(tenant_id,id);
CREATE TABLE billing_usage (
  conversation_id UUID PRIMARY KEY, tenant_id UUID NOT NULL, period_id UUID NOT NULL,
  billed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  FOREIGN KEY (tenant_id,period_id) REFERENCES billing_periods(tenant_id,id)
);
CREATE INDEX idx_billing_usage_period ON billing_usage(tenant_id,period_id,billed_at);
```

---

## 10. 核心流程

### 10.1 官网申请（访客 → 申请队列）

1. 平台管理员在「平台设置」选择承载申请表单的官网站点（`applySiteId`），点"应用推荐表单配置"。后端把如下 `leadFormConfig` 写入该站点的 `marketing_config_json`：
   - `channel: 'saas_apply'`（新增字段）、`requirePhone: true`（新增字段）、`title: '申请开通账号'`（新增字段）、`submitText: '提交申请'`
   - `customFields: [{ key: 'company', label: '企业名称', required: true }, { key: 'siteName', label: '站点名称', required: true }]`
   - 内置字段：`name` 显示为"联系人"、`phone` 显示为"手机号"；该表单隐藏微信号输入。
2. 该站点的快捷按钮新增 `open_lead_card` 类型动作"申请开通"（既有机制）；官网站点的人设 / AOP 流程可在访客表达开通意向时触发同一张卡片（既有机制）。
3. 访客提交 → `POST /api/v1/widget/lead`，`captureChannel = 'saas_apply'`。
4. `saas_apply` 是请求动作，不是落库的 `leads.capture_channel`。请求解析器先接受它，再按站点和来源校验；仅 `site.tenant_id` 为平台且 `site.id = applySiteId` 才建申请；其他站点降级为普通 `inline_card`。两条路径的线索都保存为现有合法值 `inline_card`，申请来源由 `saas_applications.lead_id` 关联，不扩展线索表 CHECK。流程：
   - 手机号规范化（既有 `normalize_china_phone`），企业名称 / 站点名称 / 联系人去空格、限长（60 / 60 / 40）。
   - Redis 限流：同一手机号 10 分钟 1 次（新增，键 `saas:apply:phone:{phone}`）；站点 + IP 限流沿用既有 10 次 / 分钟。
   - 若该手机号已存在 `status = 'activated'` 的申请 → 不新建，返回确认文案"该手机号已开通账号，请直接登录管理台"。
   - 若存在 `pending / contacted` 申请 → 更新字段、`submit_count + 1`。
   - 否则 INSERT `saas_applications(status = 'pending')`。
   - 同时走既有线索流程 `upsert_lead`（`company` = 企业名称，`customFields` = { siteName }），写 `lead_id`，并在对话里插入 AI 确认消息（既有 `confirmText` 机制，文案取 `applyConfirmText`）。
   - 发实时事件 `application:created`（平台租户频道）。
5. 挂件侧改动：卡片支持 `channel / requirePhone / title`；提交成功后卡片替换为确认文案。**访客看到的卡片**：

```text
┌──────────────────────────────────┐
│ 申请开通账号                       │
│ 企业名称  [____________]  *        │
│ 站点名称  [____________]  *        │
│ 联系人    [____________]  *        │
│ 手机号    [____________]  *        │
│           [ 提交申请 ]             │
└──────────────────────────────────┘
→ 已收到您的开通申请！我们将在 1 个工作日内
  电话联系您确认免费使用次数与年费，请保持手机畅通。
```

### 10.2 后台审核与开通（平台）

「客户运营 → 开通申请」列表：状态筛选（待联系 / 已联系 / 已开通 / 已拒绝）、手机号搜索、提交次数、来源页、时间。详情抽屉：申请信息、关联对话链接、电话沟通记录。

动作：
- **标记已联系**：填沟通记录 → `status = 'contacted'`。
- **填写并开通**：表单（预填平台设置默认值）：

```text
企业名称      [智云科技________]   站点名称 [智云官网____]
联系人        [王__________]      手机号   [13800138000]
免费使用次数  [200]               年费(元) [9800]
年费每年包含会话量 [空=不限]      试用有效期(天) [空=不限]
站点域名(可选) [www.zhiyun.com]
登录名预览    智云科技13800138000（企业名称可改，手机号不可改）
初始密码      自动生成 · 开通后只显示一次
                                [ 取消 ]  [ 确认开通 ]
```

  点"确认开通"→ **单个事务**：
  1. `INSERT tenants(name=企业名称, kind='customer', company_name=企业名称, contact_name, contact_phone, source_application_id, activated_at=NOW())`；既有 `name NOT NULL` 不变。
  2. `INSERT subscriptions(status='trial', trial_quota_total, trial_expires_at, renewal_price_cents = 年费, included_conversations_per_period = 年费每年包含会话量, included_conversations = NULL)`——谈定的年费条款在开通时就落库，后续每次续费按它起算（D15）。
  3. 创建站点：复用 `admin_sites.rs::create_site` 的默认值逻辑抽成 `provision_site(tx, tenant_id, input)`：`name = 站点名称`、`site_key = 'sk_' + 12 位随机小写字母数字`、`allowed_domains = [站点域名]`（为空则留空）、默认主题 / 营销 / FAQ / 独立页配置、`chat_mode = 'hybrid'`、`service_status = 'ok'`。
  4. 复制内置提示词模板到客户租户（`is_builtin = false`，可编辑），站点 `prompt_id` 绑定默认模板。
  5. `INSERT admin_users(tenant_id, username = 登录名, name = 联系人, role = 'tenant_owner', must_change_password = true, password_hash)`。
  6. 同事务建首个试用账期并按 10.4 计算站点状态（零额度不得显示 ok）；官网来源更新申请为 `activated`，手动开通无此更新。
  7. `audit_logs`：`saas.application_activated`（resource_type = `tenant`）。

  **幂等**：以申请 ID 为锁（`SELECT ... FOR UPDATE`），已 `activated` 的再次提交直接返回已开通信息；登录名冲突（极小概率）→ 返回错误并允许管理员修改企业名称部分。
- **拒绝**：填原因 → `status = 'rejected'`（该手机号可再次申请）。
- **手动录入并开通**：同一表单，不需要申请记录；手机号若已有已开通客户 → 提示"该手机号已是某客户管理员"，阻止。

开通成功弹窗（只显示一次，可复制）：

```text
✓ 账号已开通
登录地址  https://cs.yourdomain.com
登录名    智云科技13800138000
初始密码  Kq7mP2xZ9a
[ 复制开通话术 ]  [ 我已保存 ]
```

### 10.3 客户首次登录与自助上线

1. 登录后 `must_change_password = true` 时仅允许读取本人身份、改密及退出，其他管理 API 和 WS 均由服务端拒绝。Console 跳改密页；成功后失效旧会话，再进入工作台。
2. 进入总览：`tenant_owner` 且站点接入状态 ≠ `connected` 或知识源为 0 时，顶部显示「三步上线」清单卡：① 在「站点接入」添加网站域名白名单 → ② 上传知识库 / 编写 FAQ → ③ 复制脚本嵌入网站（按钮直达站点接入页的脚本区块）。
3. 站点接入页（现有）：域名白名单、外观、欢迎语、留电表单、脚本代码（`<script src=".../widget/smart.js" data-site-key="sk_...">`）、直链 / 二维码。客户自助完成。
4. 站点切换器：客户只有一个站点时默认选中该站点（而不是"全部站点"）。
5. 团队成员页：`tenant_owner` 增删坐席（`tenant_agent`）与另一个管理员；重置成员密码（显示一次）。

### 10.4 计次与暂停（闸门）

**服务状态机**（`sites.service_status`，所有同租户站点同步）：

```mermaid
stateDiagram-v2
  [*] --> ok: 开通（trial）
  ok --> quota_exhausted: 试用 used ≥ total / 年费 included_used ≥ included
  ok --> expired: trial_expires_at 过期 / period_end 过期
  quota_exhausted --> ok: 加购 / 调整次数 / 续费确认
  expired --> ok: 延长试用 / 续费确认
  ok --> suspended: 平台手动暂停
  quota_exhausted --> suspended: 平台手动暂停
  expired --> suspended: 平台手动暂停
  suspended --> ok: 平台恢复（订阅健康）
  suspended --> quota_exhausted: 平台恢复（额度仍用尽）
  suspended --> expired: 平台恢复（仍过期）
```

**唯一判定规则**：客户先取数据库当前时间与覆盖该时刻的账期。按优先级判断：租户非 active → `suspended`；无有效账期（含到期且无接续期）→ `expired`；有限额度且本期已用 ≥ 额度 → `quota_exhausted`；否则 `ok`。平台注册站点免计费。客户缺少订阅是数据异常，拒绝模型请求并告警，不当成免费。`recompute_service_status(tx, tenant_id)` 同步订阅与全部站点投影，不读取旧状态作判定依据；建站、权益变更、跨账期、暂停和恢复均复算。`sites.status = paused` 始终独立生效。

**检查（软限额）**：`assert_chat_available(pool, &site, conversation: Option<&ExistingConversation>)`，其中 `ExistingConversation { id, billed_at, ai_turn_count }` 是请求携带的已有会话（新建会话时为 `None`）：
1. `site.status = 'paused'` → 403 `SITE_PAUSED`（既有）。
2. 每次准入按上述规则评估（包括先耗尽再到期及预约账期生效），使用本次评估结果而非请求开始时的站点行；定时扫描只用于无流量租户的展示。
3. `site.service_status = 'suspended'`（平台手动暂停，熔断）→ 新旧会话一律 403 `TENANT_SUSPENDED`。
4. `site.service_status ∈ {quota_exhausted, expired}`：
   - 新建会话（`conversation = None`）或已有会话**尚未计费**（`billed_at IS NULL`）→ 403 `QUOTA_EXHAUSTED` / `SUBSCRIPTION_EXPIRED`。
   - 已计费的旧会话（`billed_at IS NOT NULL`）→ **放行**，不再扣减；但若 `ai_turn_count ≥ maxAiTurnsWhenSuspended`（默认 50）→ 403 同状态码（防止一条长会话无限消耗模型）。
5. 若请求会新建会话且 `daily_conversation_limit` 非空 → 当日已计费会话 ≥ 上限 → 403 `DAILY_LIMIT_REACHED`（新建拦、旧会话放行，文案同暂停）。

`prepare_chat_session` 目前在插入访客消息前已查过已有会话（`c.id, c.status, c.visitor_id, c.lead_captured, v.visit_count`），把 `billed_at, ai_turn_count` 一并读出即可，不增加查询。

调用点：`prepare_chat_session`（覆盖流式与非流式对话入口）、`admin_misc.rs` 非流式 `chat` 的既有 paused 检查处、`chat_page_render.rs`（渲染为留言模式而非 503）、`bootstrap`（返回完整配置 + `aiEnabled: false`）、`ping`。

**扣减（首次成功 AI 回复）**：在准入时记录租户及账期 ID，跨期返回仍归准入期。模型调用不持有数据库锁。流式与非流式共用 `persist_ai_result(tx, ...)`：
1. 回复结果显式区分成功、降级与失败，不以 `sender_type='ai'` 推断。开启事务，按订阅、会话的固定顺序加锁，写消息并更新会话。平台、沙盒、非模型回复和降级结果不产生流水。
2. 可计费结果执行 `INSERT billing_usage ... ON CONFLICT (conversation_id) DO NOTHING RETURNING period_id`。仅首次插入时写会话计费标记，并按被记账期更新用量；晚到的上一期回复不得增加新一期用量。试用转正时有在途请求的结转见 10.5。
3. 同事务复算当前期投影并提交；任一步失败全部回滚。提交后才发 WS、流式 `done` 或非流式成功响应；流式片段不是结算成功信号。

**沙盒判定**：只由已鉴权的 Console 同源预览入口创建，校验账号、站点所属租户及有效服务状态，服务端写 `is_sandbox`。普通公开请求即便携带后台 Cookie 也不免计费；公开路径不得接续沙盒会话，预览路径不得把普通会话改成沙盒。

**并发说明**：两个首条消息同时到达可能各自创建会话并都通过"检查"，随后都扣减——最多超额并发数个会话，接受（D9）。

**后台 AI 闸门（D16）**：入口及 worker 实际调用模型前均按租户实时评估，不能依赖任一站点的缓存值。手动暂停始终拒绝；计费到期/耗尽且 `blockBackendAiWhenSuspended=true` 时也拒绝（403 `SUBSCRIPTION_REQUIRED`）。覆盖向量化、重建、FAQ 生成/挖掘/发布向量化、线索清洗、副驾、质检和提示词联调；不阻止普通留电落库。沙盒走会话闸门，无旧会话续聊豁免。

### 10.5 续费（静态码 + 确认到账）

**客户侧**「用量与续费」页：

```text
┌ 服务状态 ──────────────────────────────────────────┐
│ ⚠ AI 客服已暂停：免费使用次数已用完（200 / 200）       │
│ 访客仍可留言留电，线索会进入「线索管理」。              │
├ 本期用量 ──────────────────────────────────────────┤
│ 已用 200 次 · 剩余 0 次  [████████████████████] 100% │
│ 今日会话 12 · 近 7 日 86 · 累计 540 · 今日 Token 81k  │
├ 续费 ──────────────────────────────────────────────┤
│ 年费 ¥9,800 / 12 个月（不限会话量）      [ 申请续费 ]  │
│                                                   │
│   ┌──────────────┐  订单号 SO-20261228-0001        │
│   │  支付宝收款码  │  应付 ¥9,800                   │
│   │  [二维码图片] │  收款账户：xx科技有限公司        │
│   └──────────────┘  请扫码支付，金额请与订单一致     │
│   付款备注（选填）[ 例如：支付宝尾号 1234 / 公司名 ]  │
│                        [ 我已完成付款 ]              │
├ 订单记录 ──────────────────────────────────────────┤
│ SO-20261227-0003  加购 500 次  ¥2,000  已确认 12-27 │
│ SO-20261201-0002  年费续费    ¥9,800  已确认 12-01 │
└───────────────────────────────────────────────────┘
```

- `POST /api/v1/billing/orders`（`tenant_owner`）：只允许 `kind = renewal`。金额、12 个月期限与年度额度在下单时快照；平台代客加购/延期不是续费。同租户有待付/待确认的**续费单**则返回该单，并发由部分唯一索引兜底，不误返回其他类型订单。
- `POST /api/v1/billing/orders/{id}/report-paid`（`tenant_owner`）：`status → paid_reported`，记录 `payer_note`、`paid_reported_at`；发实时事件 `order:paid_reported` 到平台租户频道（客户运营导航角标 + 列表"待确认到账"筛选）。
- 二维码图片：`GET /api/v1/billing/alipay-qr`（`tenant_owner`），返回平台设置里的收款码图片。

**平台侧**「客户运营 → 客户详情 → 订单」：
- 待确认订单醒目展示：订单号、金额、类型、客户、申请时间、付款备注、联系方式。
- **确认到账** `POST /api/v1/platform/orders/{id}/confirm { note }`：锁订阅及订单，只允许 `paid_reported → paid`（代客订单也先登记付款报告）。已 paid 返回原结果，不再生效；已取消返回冲突。确认、权益变更、审计一次提交，提交后发 `billing:updated`。报告付款只允许 pending → reported，重复报告幂等；取消和确认互斥。
  - `renewal`：只用该订单的金额、月份和额度快照。首次转正式在到账时结束试用并建首年账期，有限额度加上当时未用试用次数（不限仍为不限）；在途试用消费提交时，锁订阅并据最终试用流水校正首年赠送，不重复结转。后续续费以 `max(到账时刻, 已付款正式账期的最晚结束时间)` 起算；未到生效日只显示“已付款、待生效”，不动本期用量、余量或加购额度。到边界再切换，之后各年不结转。
  - `quota_pack`：下单时绑定目标账期；只增加该期额度，不改期限和未来条款。`trial_extension` 只延长绑定的有限期试用；已转正式或不适用时不确认，交运营核对。订单增加 `target_period_id` 外键供这两类使用，禁止跨租户关联。
  - 所有权益操作只改对应事实，随后按 10.4 重新计算状态，不直接写“恢复”。过期后的加次数不延长时间；暂停中的客户到账不解除手动暂停。
- 客户自己创建的续费订单只允许 `kind = renewal`，金额与每年包含会话量取订阅上的条款快照；条款本身由平台在客户详情里修改（改的是"以后每次续费"，不影响本期）。
- **取消订单** `POST /api/v1/platform/orders/{id}/cancel { reason }`。
- **平台代客下单** `POST /api/v1/platform/customers/{tenantId}/orders`（任意 `kind` 与金额）。
- **调整次数** `POST /api/v1/platform/customers/{tenantId}/quota-adjust { delta, reason }`：锁订阅、变更指定账期额度、记录原因并复算；只有该期有效且无其他停服原因时才恢复。

**到期提醒（无短信 / 邮件，全在控制台内）**：
- 客户后台全局横幅：用量 ≥ 80%（或剩余 ≤ 20 次）显示黄色"即将用尽"；≤ 7 天到期显示黄色"即将到期"；已暂停显示红色 + "去续费"。
- 平台客户列表"预警"筛选：即将用尽 / 已暂停 / 7 日内到期 / 待确认到账。平台侧据此电话跟进（与高触达销售方式一致）。

### 10.6 平台客户运营（实时）

**客户列表**（15 秒轮询，页面不可见时暂停）：

```text
[ 全部 (37) ] [ 试用中 (12) ] [ 正式中 (20) ] [ 预警 (5) ] [ 待确认到账 (2) ]   🔍 企业/手机号
┌──────────┬─────────┬──────────┬───────────────┬──────┬──────┬────────┬─────────┬──────────┬──────┐
│ 企业      │ 状态     │ 次数       │ 今日 / 7日 / 累计 │ 接入  │ 年费  │ 到期     │ 最近活跃  │ 今日Token │ 操作  │
├──────────┼─────────┼──────────┼───────────────┼──────┼──────┼────────┼─────────┼──────────┼──────┤
│ 智云科技  │ ● 试用中 │ 186/200 ⚠│ 12 / 86 / 540  │ 已接入│ —    │ 不限      │ 2 分钟前 │ 81k     │ 详情  │
│ 恒达制造  │ ● 正式中 │ 1,204/∞  │ 3 / 41 / 1,204 │ 已接入│ 9,800│ 2027-12-01│ 昨天     │ 22k     │ 详情  │
│ 星辰教育  │ ⚠ 已暂停 │ 200/200  │ 0 / 9 / 200    │ 已接入│ 9,800│ —        │ 3 天前   │ 0       │ 详情  │
│ 蓝海电商  │ ● 试用中 │ 0/300    │ 0 / 0 / 0      │ 未接入│ —    │ 30 天后   │ 从未     │ 0       │ 详情  │
└──────────┴─────────┴──────────┴───────────────┴──────┴──────┴────────┴─────────┴──────────┴──────┘
```

列定义：状态 = 订阅状态 + 租户状态；次数 = 试用 `used/total` 或正式 `used/included|null`；今日 / 7 日 / 累计 = 该租户全部站点的会话数；接入 = 取租户站点的最佳遥测状态；到期 = `trial_expires_at` 或 `period_end`；最近活跃 = 最近一条会话 / 留电 / 挂件可见时间的最大值；今日 Token = `ai_usage_logs` 当日 `total_tokens` 之和。

**客户详情**：企业信息、订阅与额度（含调整）、订单列表（含确认到账）、用量趋势（近 30 日会话柱状 + Token 折线，复用 `OverviewCharts`）、站点接入状态（遥测字段）、成员列表（含重置密码）、审计流水（该租户相关）、操作：暂停 / 恢复、代客下单、调整次数、编辑暂停文案、编辑续费条款（年费、每年包含会话量）、编辑备注。

**实时提醒**：WS 新增两类 envelope —— 到客户租户的 `billing:updated`，到平台租户的 `application:created` / `order:paid_reported` / `tenant:suspended`。导航角标实时更新；列表数据以 15 秒轮询为准（实现者可选择改为 WS 触发刷新）。

**平台设置**页：编辑 `settings_json` 全部字段；上传收款码（PNG / JPEG，Magic Bytes 校验，存 `data/storage/platform/alipay-qr.{ext}`）；选择官网站点并"应用推荐表单配置"；恢复默认文案。

---

## 11. 后端改造清单

### 11.1 租户绑定（核心、机械）

- `auth.rs`：`role_to_scopes` 增加客户角色；新增 `is_platform_staff(&Actor)`、`require_platform()`。
- 新增 `tenant.rs`：`PLATFORM_TENANT_ID`、`tenant_of(actor)`；计费函数归 `billing.rs`。
- 所有保留的管理控制器按 `actor.tenant_id` 读写；发布与配对控制器按 11.7 退役，不为设备增加多租户适配。
- **公开路径**（`widget*.rs / chat_page*.rs / faq_public.rs / faq_portal.rs / site_assets.rs`）：租户取自 `sites.tenant_id`（随站点行一起读出），不再使用常量。`widget_stream.rs::build_ai_payload` 的 `tenantId` 改为站点租户。**按 Host 分流**（`resolve_site_by_host` 等 FAQ / 对话自定义域名查找）：改为全平台按域名查 `site_faq_domains`（域名全局唯一）再取站点所属租户，不依赖任何登录者；`allow-tls` 对任何已绑定域名照常放行（这正是该功能的目的），既有"禁止绑定管理台域名"校验保留（D17）。
- **异步任务**：入队时把 `tenantId` 写入 `payload_json`；`jobs_queue.rs` 分发与各 `dispatch_*` 从 payload 取租户（用于供应商解析、日志、审计）。
- **AI 网关**：`RuntimeResolver::load_tenant(tenant_id)` 增加回退——若该租户无启用的供应商，则加载平台租户的供应商与默认路由（缓存键区分）。`ai_usage_logs` 仍记调用方租户（客户），成本归属清晰。`invalidate(Some(tenant_id))` 同时失效回退缓存。
- **残留门禁**：新增 CI 脚本 `rust/scripts/check-tenant-constant.sh`：`DEFAULT_TENANT_ID` 只允许出现在 `migrate/`、`tenant.rs`、`demo.rs` 及其测试中；其他位置出现即失败。

### 11.2 WebSocket 租户过滤（必须）

- `RealtimeEnvelope` 新增 `tenant_id: String`；所有 `emit_*` 要求传入租户 ID（会话 → 站点租户；线索 → 站点租户；任务 → 任务租户；新增 `billing` / `platform` 事件显式指定）。
- `ws_handler` 校验有效管理会话、账号状态及改密要求。投递必须同时符合租户和事件受众：普通业务事件限本租户；`application:created`、`order:paid_reported`、`tenant:suspended` 还要求第 8 节平台运营资格；客户账单事件仅含状态刷新提示，订单详情另验 owner。禁用、重置密码或降权时失效已有连接，不得继续接收原权限事件。
- `conversation:join` 校验会话属于连接租户。
- 客户端 `realtime.ts` 无需改动（服务端过滤）。

### 11.3 计费与闸门

- 新增 `billing.rs`：统一状态判定、会话准入、事务内首次消费、订单状态转换、用量汇总及 `reconcile_subscription(tenant_id)`（按 `billing_usage.period_id` 重算）。
- 接入点：`prepare_chat_session`、`admin_misc.rs::chat`、`persist_ai_result`（调用 `try_bill_conversation`）、`bootstrap`、`ping`、`chat_page_render`。
- 到期扫描：`jobs_queue.rs::run_worker_loop` 已有周期 sweep，新增每日一次 `billing_expiry_sweep`（惰性评估已覆盖线上请求，扫描用于无流量的客户也能正确翻转与出现在"预警"里）。
- `is_sandbox` 标记：`prepare_chat_session` 新建会话时按 10.4 的判定写入。
- 后台 AI 功能闸门按 10.4 覆盖请求及任务执行；对被拒绝的操作断言网关调用为零，另测允许的旧会话续聊。

### 11.4 申请与开通

- 新增 `saas.rs`：`handle_saas_apply`（仅 10.1 指定官网入口调用）、`list_applications`、`get_application`、`update_application`、`activate_application`、`reject_application`、`create_customer_manual`、`apply_recommended_lead_form(site_id)`。
- `provision_site(tx, tenant_id, input)`：从 `admin_sites.rs::create_site` 抽取默认值与 INSERT 逻辑复用。
- `copy_builtin_prompts(tx, tenant_id)`：复用 `migrate/prompts.rs::builtin_prompt_seeds()` 的结构体，按租户 INSERT（`is_builtin = false`）。

### 11.5 平台客户运营接口（均 `require_platform`）

| 方法 | 路径 | 说明 |
| :-- | :-- | :-- |
| GET | `/api/v1/platform/applications?status=&q=` | 申请列表 |
| GET | `/api/v1/platform/applications/{id}` | 申请详情（含关联对话 ID） |
| PATCH | `/api/v1/platform/applications/{id}` | 联系记录、标记已联系 |
| POST | `/api/v1/platform/applications/{id}/activate` | 确认开通（10.2 事务），返回一次性初始密码 |
| POST | `/api/v1/platform/applications/{id}/reject` | 拒绝 |
| POST | `/api/v1/platform/customers/manual-activate` | 手动录入并开通，返回一次性初始密码 |
| GET | `/api/v1/platform/customers?status=&warning=&q=` | 客户列表（含聚合列） |
| GET | `/api/v1/platform/customers/{tenantId}` | 客户详情（订阅、订单、成员、站点遥测、近 30 日趋势） |
| POST | `/api/v1/platform/customers/{tenantId}/suspend` / `resume` | 平台暂停 / 恢复 |
| POST | `/api/v1/platform/customers/{tenantId}/quota-adjust` | 调整次数 `{ delta, reason }` |
| POST | `/api/v1/platform/customers/{tenantId}/orders` | 代客下单 |
| POST | `/api/v1/platform/customers/{tenantId}/reconcile` | 按明细重算计数器 |
| PATCH | `/api/v1/platform/customers/{tenantId}` | 备注、暂停文案、续费条款（`renewalPriceCents`、`includedConversationsPerPeriod`——只影响以后每次续费）、`dailyConversationLimit` |
| POST | `/api/v1/platform/customers/{tenantId}/users/{userId}/reset-password` | 重置成员密码（返回一次性临时密码） |
| POST | `/api/v1/platform/orders/{id}/confirm` / `cancel` | 确认到账 / 取消 |
| GET / PATCH | `/api/v1/platform/settings` | 读取 / 保存设置 |
| POST | `/api/v1/platform/settings/alipay-qr` | 上传收款码（multipart） |
| POST | `/api/v1/platform/settings/apply-lead-form` | 把推荐申请表单写入官网站点 |

### 11.6 客户侧接口

| 方法 | 路径 | 角色 | 说明 |
| :-- | :-- | :-- | :-- |
| GET | `/api/v1/billing/summary` | owner | 订阅状态、额度、到期、预警、待付订单、Token 用量与趋势；坐席只从 `/auth/me` 获取工作台提示 |
| GET | `/api/v1/billing/orders` | owner | 订单记录 |
| POST | `/api/v1/billing/orders` | owner | 创建续费订单（已存在待付订单则返回之） |
| POST | `/api/v1/billing/orders/{id}/report-paid` | owner | "我已完成付款" + 备注 |
| GET | `/api/v1/billing/alipay-qr` | owner | 收款码图片 |
| GET | `/api/v1/auth/me`（扩展） | — | 新增 `tenant: { id, kind, name }`、`mustChangePassword`、`billingStatus`、`billingWarning` |
| GET | `/api/v1/public/platform-profile` | 公开 | `serviceName`、`servicePhone`（登录页用） |
| `/api/v1/users*`（既有） | — | — | 按登录者租户过滤；角色授予规则见第 8 节 |

### 11.7 平台权限与 CLI 退役

- 保留的模型供应商、路由、策略及示例站初始化接口使用 `require_platform`。FAQ 主题目录是业务读取能力：改用 `GET /api/v1/faq/themes`（已认证、`read`；仅展示可选主题元数据），迁移 `SiteFaqPortalTab` 和 `FaqsPage`，保留 FAQ 主题选择与渲染。
- SaaS 服务端不注册 `/api/v1/cli/*`（包括公开配对、设备、技能下载）、`/api/v1/releases` 及其子路径、旧 `/api/v1/system/*` 源码/部署/回滚及发布状态接口；网关同步去掉专用部署代理。移除 `/cli` 页面、设备角标、客户端及管理技能包发行入口。下线路由返回 404，无隐藏管理员例外。
- 管理 API/WS 不再接受 CLI 设备凭据；切换时统一撤销设备、使待配对记录失效，旧设备令牌即使访问保留的业务 API 也返回 401。历史发布和设备审计不删，不以删除历史表作为退役条件。
- 部署改由受控 CI/运维发布版本化 Rust 镜像和匹配的 Console、widget、FAQ 主题制品；先暂存并校验，再切换到对应只读静态目录，保持 `/widget/`、`/faq-assets/` 与 Console URL 不变。回滚使用相容镜像和制品，不通过 SaaS HTTP API；空卷首次部署也必须能提供资源。

### 11.8 客户租户内要求 `tenant_owner` 的既有接口

`require_tenant_owner`：站点创建 / 删除 / 暂停恢复（`POST /api/v1/sites`、`DELETE /api/v1/sites/{id}`、`PATCH /api/v1/sites/{id}` 中的 `status`）、域名白名单修改与 FAQ / 对话自定义域名的增删（`/api/v1/sites/{id}/faq-domains*`、`chat-domains*`）、HMAC 密钥轮换（`/sites/{id}/rotate-secret`）、团队成员增改与重置密码（`/api/v1/users*` 写操作，已由 `auth:admin` 覆盖，再加角色校验）、计费与订单（`/api/v1/billing/*`）。平台角色操作平台租户时不受此限。

---

## 12. 前端改造清单

### 12.1 Console（`apps/console`）

- **`api.ts`**：`ActorInfo` 增加 `tenant`、`mustChangePassword`、`billingStatus`、`billingWarning`；新增平台 / 计费 / 申请的请求函数与类型。
- **`Layout.tsx`**：按 `tenant.kind + role` 生成导航。平台视角：现有导航 + 「客户运营」分组（客户列表 `/customers`、开通申请 `/applications`、平台设置 `/platform-settings`），角标来自 WS + 15 秒轮询。客户视角：按第 8 节表格；侧边栏品牌显示 `serviceName`；全局横幅（即将用尽 / 即将到期 / 已暂停 + 去续费）。
- **`App.tsx`**：新增路由 `/customers`、`/customers/:tenantId`、`/applications`、`/platform-settings`、`/billing`、`/team`；新增 `RequireRole` 守卫（无权跳回 `/`，服务端仍强制校验）。
- **新页面**：
  - `CustomersPage.tsx`（列表 + 筛选 + 15 秒轮询）
  - `CustomerDetailPage.tsx`（订阅 / 订单 / 用量 / 成员 / 审计 / 操作）
  - `ApplicationsPage.tsx`（队列 + 详情抽屉 + 开通表单 + 开通结果弹窗）
  - `PlatformSettingsPage.tsx`（设置 + 收款码上传 + 一键配置官网表单）
  - `BillingPage.tsx`（客户用量与续费）
  - `TeamPage.tsx`（团队成员；可基于 `UsersPage` 抽取复用）
- **改页面**：`LoginPage.tsx`（品牌名、"忘记密码请联系平台客服 {servicePhone}"）；`OverviewPage.tsx`（客户「三步上线」清单卡）；`SiteContext.tsx`（单站点客户默认选中该站点）；`UsersPage.tsx`（角色选项按租户类型过滤、最后 owner 保护）；首次登录强制改密页（可做成 `Layout` 内的全屏拦截）。
- 遵循 `docs/03-UI设计规范.md`：表格、抽屉、徽章、横幅复用现有组件与令牌；1280×800 无滚动约束延续。

### 12.2 挂件（`apps/widget/src/smart.js`）

- `leadFormConfig` 新增 `channel / requirePhone / title` 支持；`channel = 'saas_apply'` 时隐藏微信号、手机号必填、卡片标题与按钮文案用配置。
- **按会话恢复**：bootstrap 的 `aiEnabled` 表示可否新开 AI 对话，不授权续聊。挂件有本地会话时，用既有同步令牌读取消息；服务端验证站点、会话、访客凭据后，按 10.4 返回新增字段 `canContinue`。为 true 时恢复该会话输入，不显示新建入口；否则显示 `noticeText` 与留电卡。无有效会话且不允许新建时直接留言；关闭留电时不展示卡片，但不能阻止获准的旧会话续聊。平台暂停和站点暂停均不允许续聊。
- 对话请求返回计费/暂停 403 时，禁用本次被拒会话的输入并按 `leadCaptureEnabled` 展示留电；不把本次拒绝缓存为其他会话的续聊决定。
- 更新 SDK 版本，通过 11.7 的部署流程发布。旧版缓存 SDK（`max-age=300`）即使尝试新对话也由服务端闸门裁决。

### 12.3 独立对话页（`chat-page.js` + `chat_page_render.rs`）

- SSR 无访客会话凭据，禁止新建时首屏显示留言提示；`chat-page.js` 与挂件共用上述同步校验语义，刷新后 `canContinue=true` 才恢复旧会话输入，不能仅凭 URL 或本地会话 ID 放行。既有站点 `paused` 仍返回 503。
- FAQ 门户不变。

---

## 13. 公开接口行为矩阵

| 接口 | `sites.status = paused`（客户自己暂停） | `service_status = quota_exhausted / expired` | `service_status = suspended`（平台暂停） |
| :-- | :-- | :-- | :-- |
| `GET /api/v1/widget/bootstrap` | 既有：`{ status: 'paused', disabledReason }`，不挂载 | 完整配置 + `aiEnabled: false` + `noticeText` + `leadCaptureEnabled` | 同左，`noticeText` 为"平台暂停"文案 |
| `POST /api/v1/widget/chat/stream` · 新建会话 | 403 `SITE_PAUSED` | 403 `QUOTA_EXHAUSTED` / `SUBSCRIPTION_EXPIRED` / `DAILY_LIMIT_REACHED`（不调模型） | 403 `TENANT_SUSPENDED` |
| `POST /api/v1/widget/chat/stream` · 已计费旧会话 | 403 `SITE_PAUSED` | **放行不扣减**；`ai_turn_count ≥ 50` 后 403 同上 | 403 `TENANT_SUSPENDED` |
| `POST /api/v1/widget/chat`（非流式） | 403 `SITE_PAUSED` | 同上两行 | 同上 |
| `POST /api/v1/widget/lead` | 403 `SITE_PAUSED` | **允许**（线索进客户线索池，D4） | **允许**（仍可留电；全局开关 `leadCaptureWhenSuspended = false` 时退回不挂载） |
| `GET /api/v1/widget/conversations/{id}/messages` | 既有读取行为，不可续聊 | 验证同步凭据；已计费且未达上限才返回 `canContinue: true` | 允许只读同步，`canContinue: false` |
| `POST /api/v1/widget/ping` | `{ status: 'paused' }` | `{ status, serviceStatus }`，照常记录遥测 | 同左 |
| `GET /chat/:siteKey` | 503 暂休页 | 200 留言模式页（已计费旧会话续聊规则同流式接口） | 200 留言模式页（仅留电） |
| FAQ 公开读取 / 门户 | 既有行为（暂停则不可用） | **不受影响**（D5） | **不受影响** |
| 客户后台：沙盒预览对话 | — | 403（沙盒会话未计费，暂停期不提供模型消耗） | 403 |
| 客户后台：知识向量化 / FAQ 生成 / 线索清洗 / 副驾 / 质检 / 提示词联调 | — | 403 `SUBSCRIPTION_REQUIRED`（`blockBackendAiWhenSuspended` 开时） | 403 `SUBSCRIPTION_REQUIRED` |
| 客户后台：其他非 AI 功能（看报表、改文案、导出线索、管团队、续费） | — | 允许 | 允许（便于续费） |

---

## 14. 安全与隔离

1. **租户过滤**：所有管理端查询以 `actor.tenant_id` 为硬条件；公开路径以 `sites.tenant_id` 为准；跨租户只存在于 `require_platform` 保护的 `/api/v1/platform/*`。
2. **越权测试套件（CI 必跑）**：`rust/scripts/e2e-tenant-isolation.sh`——种两个客户租户 A / B（各含站点、知识源、FAQ、关键词、提示词、流程、连接器、会话、线索、任务、用户、自定义域名），枚举所有带 ID 的管理接口，以 A 的身份访问 B 的资源 → 必须 404 / 403；列表接口以 A 身份 → 不得出现 B 的任何 ID；以 A 身份创建资源时引用 B 的 ID（如 `siteId`、`promptId`、`sourceId`）→ 必须 400 / 404；以 A 身份用 B 的域名做 Host 访问公开接口 → 只能看到 B 站点的公开内容、绝不能触发任何 A 的管理操作；A 尝试绑定已被 B 绑定的自定义域名 → 400；WS 以 A 连接 → 收不到 B 的事件；客户角色访问 `/api/v1/platform/*` 与平台限定接口 → 403；`tenant_agent` 访问 11.8 的 owner 限定接口 → 403；客户角色不能授予平台角色。
3. **残留门禁**：`check-tenant-constant.sh`（见 11.1）。
4. **申请入口**：仅指定的平台官网 `applySiteId` 受理；手机号 10 分钟 1 次；沿用站点 + IP 限流。
5. **收款码**：仅 PNG / JPEG；Magic Bytes 校验；仅 `tenant_owner` 与授权平台运营人员可读。
6. **密码**：初始 / 重置密码 10 位随机（去除易混字符）、只显示一次；`must_change_password` 首次登录强制改；沿用既有改密后旧 JWT 失效机制。
7. **手机号展示**：平台 `super_admin / ops` 可见完整号码；`agent` 不可访问客户运营。
8. **审计**：开通、拒绝、暂停 / 恢复、调整次数、下单、确认到账、取消、重置密码、设置变更全部写 `audit_logs`（平台租户，`resource_type ∈ { tenant, application, order }`，`meta_json` 带目标租户 ID）；客户侧下单、报告付款写客户租户。
9. **付款欺诈面**：客户点"我已完成付款"不改变服务状态；只有平台"确认到账"才生效。订单页展示客户填写的付款备注辅助核对。
10. **既有护栏不变**：SSRF、SVG 禁令、HMAC 验签、同步令牌、登录限流。

---

## 15. 测试与验收

### 自动化

- **计费单元 / 集成**（Rust）：试用达到上限翻转 → 新建会话 403；已计费旧会话续聊放行且不重复扣减，`ai_turn_count` 达上限后 403；平台 `suspended` 下旧会话同样 403；扣减幂等（同一会话两次 `persist` 只扣一次）；沙盒不计；平台租户不计；惰性到期翻转；三种订单生效逻辑，含首次转正式的免费次数结转（仅一次）与加购不改条款；`reconcile` 修正计数器；平台暂停 / 恢复；`recompute_service_status` 全分支；非 ok 租户调用后台 AI 入口 → 403 且网关零调用。
- **开通事务**：申请开通创建全部对象；重复激活幂等；登录名冲突处理；手动开通对已开通手机号的阻止。
- **WS 过滤**：两租户连接只收各自事件；平台事件只到平台。
- **公开契约快照**：更新 `bootstrap` 新字段与流式接口新 403 码的快照（`rust/scripts` 既有对拍机制）。
- **越权套件**：见 14.2。
- **前端**：`typecheck` + `build`；角色导航渲染单测（可选）。

### 手工端到端（发布前必跑）

1. 官网聊天窗申请 → 自动回复 → 申请队列出现 → 角标。
2. 开通 → 弹窗账号密码 → 电话话术可复制。
3. 客户登录 → 强制改密 → 看到站点与「三步上线」→ 配白名单 → 传知识 → 复制脚本 → 本地预览页对话成功。
4. 对话至免费额度用尽 → 第 N+1 次新会话被拒 → 挂件留言模式 → 留言进线索池 → 客户后台红色横幅。
5. 客户续费下单 → 二维码可见 → 点"我已完成付款" → 平台角标 → 确认到账 → 客户后台横幅消失（WS）→ 对话恢复。
6. 平台暂停客户 → AI 停且文案为"平台暂停" → 恢复。
7. 平台原有业务页逐页回归，含站点与 FAQ 页主题选择；确认所有角色都没有 CLI 页面、配对入口和在线发布入口。
8. 旧版缓存 SDK 在暂停站点的降级表现。

### 验收标准

- 越权套件与残留门禁在 CI 通过。
- 上述 8 条端到端全部通过。
- 迁移在现有生产库副本上执行成功且平台管理员数据可见性不变。
- 权限矩阵覆盖平台超管、运营、平台坐席、客户两角色、首次改密账号及旧设备。平台坐席不可读运营数据、确认到账、重置客户密码或订阅运营 WS；已连接时降权同样生效。
- 用真实 015 库跑“官网申请 → 线索 → 开通 → 登录”；同平台非指定站点不得产生申请。删站后对账不减账，写回复或流水任一步失败均整体回滚，同一会话并发只计一次。
- 可控时钟验证：提前续费及修改报价不影响本期，按订单快照到点切换；双击/并发确认只生效一次；先耗尽再到期、只加次数不恢复，手动暂停后到账不解封。
- 挂件与独立页均覆盖刷新：有效旧会话可续，新会话、无效凭据、达到上限或平台暂停均不可续。开关关闭留言不影响合法续聊。
- 从 014 原地升级到 Step 1，再用同库升 Step 2，结构与全新安装一致；检验 CLI 路由 404、旧凭据 401、空卷部署、静态资源和 FAQ 主题加载、不依赖 CLI 的发布与回滚。

---

## 16. 分步实施与上线

迁移 **015 一次完整交付并登记**（含本设计全部表、索引、约束），后续只发应用行为；已登记的 015 永不追加，后续 DDL 使用新版本号。客户开通默认关闭。回滚以租户隔离能力为界，不承诺回滚到任意历史版本。

1. **Step 1 · 完整扩表、隔离与 CLI 退役**
   - 完整 015、11.1/11.2/11.7、权限矩阵、CI 制品部署。先验证替代发布及主题目录，再移除在线发布、撤销设备并切换网关。摘除旧 API、WS 与 worker 实例，关闭遗留连接；开通开关保持关闭。
   - 验收：平台业务可用；新系统无 CLI；隔离、旧凭据拒绝与无 CLI 部署演练通过。
2. **Step 2 · 订阅数据模型与计费闸门**
   - 直接使用已完整登记的 015；接入账期、流水、统一状态判定、公开会话及后台 AI 闸门、worker 扫描。
   - 验收：15 节计费自动化测试通过。
3. **Step 3 · 申请与开通 + 平台客户运营**
   - `saas.rs`、`/api/v1/platform/*`、挂件卡片字段、平台设置、客户列表 / 详情 / 申请三个页面、收款码上传、WS 平台事件。
   - 验收：手工 1、2、5（平台侧）、6。
4. **Step 4 · 客户视角**
   - 角色导航、`/billing`、`/team`、强制改密、横幅、单站点默认选中、「三步上线」、登录页品牌与客服提示。
   - 验收：手工 3、4、5（客户侧）。
5. **Step 5 · 挂件留言模式与独立页留言模式、收尾**
   - 12.2、12.3；契约快照更新；全量回归；README / `docs/13-系统运行使用手册.md` 增补"客户开通与续费"章节；本文档纳入 README 文档索引。
   - 验收：15 节全部。确认运行中的 API、WS、worker 全部支持多租户、账期和新版授权后，才启用生产客户开通。首个客户创建后，回滚仅限满足这些条件且不会重新启用 CLI 的版本；无相容版本则关闭开通及相关写入、保留账本并前向修复。禁止把流量切回旧单租户服务。

---

## 17. 留给实现者的决定

- Rust 新模块文件划分（建议 `tenant.rs`、`billing.rs`、`saas.rs`、`admin_platform.rs`、`admin_billing.rs`）与 router 合并方式。
- 客户列表聚合 SQL 的具体写法（CTE / 子查询 / 物化视图）；是否改为 WS 触发刷新。
- 订单号生成规则（建议 `SO-YYYYMMDD-####`，按日序列，用 Redis `INCR` 或 PG 序列）。
- 初始密码字符集与生成方式（建议去除 `0O1lI` 的 10 位）。
- 到期扫描放在 `run_worker_loop` 的 sweep 中还是独立定时任务。
- `platform_settings` 读取是否缓存（建议进程内 60 秒缓存 + 变更时失效）。
- 留言模式下挂件是否保留品牌头部 / 海报轮播（建议保留头部，隐藏轮播）。
- 「三步上线」清单放在总览还是站点接入页（建议总览，按钮直达）。
- 越权套件的路由枚举方式（从 router 静态表导出 vs 手工维护清单）。
- 是否为 `tenants.kind ↔ admin_users.role` 不变量加 DB 触发器（应用层校验已足够，触发器为加固项）。
- `docs/13` 使用手册的章节组织。

---

## 18. 默认文案

| 场景 | 文案 |
| :-- | :-- |
| 申请提交成功（`applyConfirmText`） | 已收到您的开通申请！我们将在 1 个工作日内电话联系您确认免费使用次数与年费，请保持手机畅通。 |
| 已开通手机号再次申请 | 该手机号已开通账号，请直接登录管理台；如忘记密码请联系平台客服。 |
| 计费暂停访客提示（`suspendedNoticeText`） | 智能客服暂时停服，您可以留下联系方式，我们会尽快与您联系。 |
| 平台暂停访客提示 | 在线客服暂时停服，请通过官方热线联系我们。 |
| 后台 AI 功能被拦（`SUBSCRIPTION_REQUIRED`） | 服务已暂停，续费后可继续使用 AI 功能。您仍可查看报表、编辑文案与管理团队。 |
| 挂件留言模式输入框占位 | AI 客服暂停服务，请点击下方按钮留下联系方式 |
| 挂件留言模式主按钮 | 留下联系方式 |
| 续费页说明（`renewalGuideText`） | 请使用支付宝扫码支付，金额与订单一致；付款后点击"我已完成付款"，平台核对后通常 1 小时内恢复服务。 |
| 客户横幅 · 即将用尽 | 免费使用次数即将用尽（已用 {used} / {total}），用尽后 AI 客服将暂停，请及时续费。 |
| 客户横幅 · 即将到期 | 服务将于 {date} 到期，请及时续费以免影响官网客服。 |
| 客户横幅 · 已暂停 | AI 客服已暂停：{原因}。访客仍可留言留电。 [去续费] |
| 开通话术（弹窗可复制） | 您的账号已开通。登录地址：{url}；登录名：{username}；初始密码：{password}。首次登录请修改密码。免费使用 {quota} 次对话，正式使用年费 {price} 元/年。 |
