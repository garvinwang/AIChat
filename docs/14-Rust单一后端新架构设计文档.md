# AIChat 新架构设计文档：Rust 单一后端与水平扩展部署

> 版本：2.0（终态架构）
> 适用代码：`rust/crates/smart-server`、`apps/{console,widget,faq-portal,cli}`、`packages/*`、`infra/`
> 关联变更：`openspec/changes/rust-backend-migration`（33/33 任务已完成）
> 历史设计：[`02-技术架构与技术栈设计.md`](./02-技术架构与技术栈设计.md)、[`docs/superpowers/specs/2026-12-24-rust-backend-migration-design.md`](./superpowers/specs/2026-12-24-rust-backend-migration-design.md)

---

## 1. 文档目标与架构结论

### 1.1 一句话结论

AIChat 的终态后端是**一个 Rust 可执行文件 `smart-server`**（通过 `--mode serve | worker | supervisor` 承担 API/SSE/WS、持久化队列消费与蓝绿发布），配合 **Nginx 边缘网关 + PostgreSQL 16(pgvector) + Redis 7 + 本地共享存储**，完全替代原来的 NestJS(`apps/api`) + FastAPI(`apps/ai-engine`) 双运行时。

### 1.2 终态拓扑

```mermaid
flowchart TB
  subgraph Client["客户端 / 触点"]
    C1["运营管理中台 Console<br/>React 19 + Vite"]
    C2["访客悬浮挂件 widget<br/>smart.js (Shadow DOM)"]
    C3["独立对话页 chat-page<br/>SSR + chat-page.js"]
    C4["FAQ 帮助中心 faq-portal<br/>SSR Handlebars 主题"]
    C5["smart CLI / AI Agent Skill"]
  end

  subgraph Edge["边缘层 · Nginx Gateway"]
    NG["多域名分流 ($is_console_host)<br/>/api /ws /widget /faq /chat /ai-engine<br/>SSE 零缓冲 / 静态发布挂载"]
  end

  subgraph Rust["单一 Rust 后端 · smart-server"]
    SUP["--mode supervisor<br/>蓝绿槽位管理 / 优雅排空"]
    S1["--mode serve · blue<br/>HTTP API · SSE · WS · SSR"]
    S2["--mode serve · green<br/>SO_REUSEPORT 同端口热备"]
    WK["--mode worker × N<br/>async_jobs 持久化队列消费"]
    SUP --> S1
    SUP -.发布切换.-> S2
  end

  subgraph Data["数据与存储基座"]
    PG[("PostgreSQL 16 + pgvector<br/>业务数据 / 向量 / 任务队列 / 发布元数据")]
    RD[("Redis 7<br/>Pub/Sub / 限流 / 一次性票据 / 域名缓存 / 吊销标记")]
    FS[("共享本地卷<br/>data/storage + data/releases")]
  end

  C1 --> NG
  C2 --> NG
  C3 --> NG
  C4 --> NG
  C5 --> NG
  NG --> S1
  NG --> S2
  S1 --> PG
  S1 --> RD
  S1 --> FS
  S2 --> PG
  S2 --> RD
  S2 --> FS
  WK --> PG
  WK --> RD
  WK --> FS
```

### 1.3 设计原则

| 原则 | 落地方式 |
| --- | --- |
| 单一语言、单一二进制 | 业务 API、AI 运行时、SSR、实时 WS、任务队列、发布控制器全部在 `smart-server` 内；无内部 HTTP 双跳 |
| 无状态水平扩展 | `serve` 实例不保存会话内存态；上下文从 PostgreSQL 读取；协调状态在 Redis；任务是数据库行 |
| 数据与协调分离 | 持久化事实源：PostgreSQL；临时协调/广播/限流：Redis；大文件：本地共享卷或 `STORAGE_DIR` |
| 对外契约不变 | 保留原 `/api/v1/**`、`/api/v1/widget/**`、`/api/v1/public/**`、`/faq/**`、`/chat/:siteKey`、`/ws`、CLI 输出与三端前端契约 |
| 零停机发布 | 前端三端静态产物共享卷原子切换；后端二进制由 `supervisor` 蓝绿双槽 + `SO_REUSEPORT` + 优雅排空上线 |
| 可回滚 | 数据库迁移独立版本链；静态版本与系统二进制归档并在 `releases` 中保留历史，秒级回滚 |
| 安全默认 | 生产弱密钥启动拒绝；AES-256-GCM 密文；JWT/CLI scoped token；SSRF/上传/来源校验；错误体兼容 |
| 跨语言字节级一致 | AES-256-GCM、JWT HS256、HMAC syncToken、scrypt 密码哈希与旧 Node/Python 完全同格式（保留互操作 gate） |

---

## 2. 运行形态与进程模型

### 2.1 可执行模式

`smart-server` 通过 clap 参数 `--mode` 选择运行模式：

| 模式 | 用途 | 是否监听端口 | 说明 |
| --- | --- | --- | --- |
| `serve` | HTTP API / SSE / WS / SSR 全量服务 | 是（`API_HOST:API_PORT`） | 无状态可多实例；启动时自动跑迁移、种子、初始化发布目录与实时订阅 |
| `worker` | `async_jobs` 持久化任务队列消费者 | 否 | 可多实例；PostgreSQL `FOR UPDATE SKIP LOCKED` 领取；受 `JOB_QUEUE_CONSUMER_ENABLED` 控制 |
| `supervisor` | 蓝绿发布守护进程（生产 PID1） | 控制面 `127.0.0.1:${SMART_SUPERVISOR_PORT}`（默认 API_PORT+1） | 管理 blue/green 两个 `serve` 子进程；提供 `/rollout`、`/state` 控制 API |
| `migrate` | 仅执行迁移与默认 bootstrap 后退出 | 否 | CI/运维手工迁移 |
| `crypto-gate` / `session-parity` / `ticket-consume` / `gateway-probe` | 对拍/验收辅助模式 | 否 | 保留用于跨语言互操作 gate 与历史 parity/回归脚本 |

### 2.2 `serve` 启动与关闭生命周期

```text
启动
 1. 加载配置（Config::from_env：向上查找 .env，不覆盖已有进程环境变量；生产弱密钥检查）
 2. 建立 PostgreSQL 连接池（sqlx PgPool）
 3. run_migrate：幂等基础 schema + schema_migrations 版本链（002~014）+ 默认管理员/路由/bootstrap
 4. 按配置运行 seed（SEED_DEMO_DATA=true 时演示数据）
 5. 启动 Realtime Hub：Redis 发布队列 + Pub/Sub 订阅（smart:realtime）
 6. 初始化默认发布目录（console/widget/faq-portal 的 INIT 基线）
 7. sync_active_web_releases：从共享存储回填 active web 发布版本
 8. 以 SO_REUSEPORT 绑定 API 监听端口（支持蓝绿同端口重叠）
 9. 写 SMART_READY_FILE（pid / releaseNo / slot / startedAt），通知 supervisor 就绪
10. 启动后台任务：每 RELEASES_SYNC_INTERVAL_SEC（默认 2s）同步 active 静态发布
11. axum::serve 开始接收流量（含 /api、SSE、/ws、SSR、内部 /v1/*）

关闭（SIGTERM / SIGINT）
 1. 触发 graceful shutdown：停止 accept 新连接
 2. 等待在途 HTTP/SSE/WS 连接自然收尾（排空上限 SMART_DRAIN_TIMEOUT_SEC，默认 120s）
 3. 超时后进程强制退出，防止旧槽位永久占用
```

### 2.3 `supervisor` 蓝绿发布模型

`rust/crates/smart-server/src/supervisor.rs` 实现进程内蓝绿控制器，适合当前 Docker Compose / systemd 单机多实例部署，无需引入额外编排器：

```mermaid
sequenceDiagram
  participant Admin as API 调用方 (smart system deploy)
  participant Old as 旧槽位 serve (blue)
  participant Sup as supervisor (PID1)
  participant New as 新槽位 serve (green)
  participant FS as releases/system/slots.json

  Admin->>Old: POST /api/v1/system/deploy
  Old->>Old: 校验/应用源码 → 构建新二进制 → 安装 releases/system/bin/<relNo>/
  Old->>Sup: POST /rollout {releaseNo, binaryPath} + X-Supervisor-Token
  Sup->>New: spawn smart-server --mode serve (SMART_SLOT=green, READY_FILE)
  New->>New: 迁移/初始化/绑定同端口(SO_REUSEPORT)/写 ready 文件
  Sup->>New: 轮询 ready 文件（SMART_ROLLOUT_TIMEOUT_SEC，默认 45s）
  Sup->>Old: 新槽位就绪后发送 SIGTERM（旧连接继续排空）
  Sup->>FS: 持久化 active=green / previous=blue
  Sup-->>Old: 返回 rollout 结果
  Old->>Old: 完成 DB active release 更新与响应，随后优雅退出
  Note over New: 新流量由 green 接收；旧连接在 blue 排空完毕
```

关键设计点：
- **同端口重叠**：监听 socket 设置 `SO_REUSEPORT`，新槽位可在旧槽位未退出前绑定同一 `API_PORT`，避免端口切换空窗。
- **就绪门控**：新槽位完成迁移/初始化并绑定监听后才写 ready 文件；未就绪失败则 supervisor 放弃切换，旧槽位继续服务。
- **排空**：旧槽位收到 `SIGTERM` 后 `axum::serve` 优雅关闭；`SMART_DRAIN_TIMEOUT_SEC` 兜底强制退出（默认 120s），期间已建立的 SSE/长请求可完成。
- **状态持久化**：`RELEASES_DIR/system/slots.json` 记录 active/previous slot、releaseNo、binary、pid；supervisor 重启时优先恢复已安装的 active 二进制，否则使用自身可执行文件启动初始槽位 `BOOT-INIT`。
- **控制面安全**：control API 只监听 `127.0.0.1`，使用 `SMART_SUPERVISOR_TOKEN` 校验；子进程通过环境变量继承 URL/token。
- **秒级回滚**：回滚到带已安装二进制的 release 时，不重新编译，直接调用 `/rollout` 切换二进制槽位（实测 ~0.1–0.2s）。

### 2.4 `worker` 队列消费循环

- 每实例独立循环：`poll_interval_ms` 轮询 → `claim_next_job`（单条 SQL 原子领取）→ 执行对应 executor → 更新状态与结果。
- 长任务通过进度更新刷新 `started_at` 作为租约心跳；同时有独立 heartbeat 任务周期性续租。
- 清扫器周期性把 `running` 且 `started_at < NOW() - stale` 的行重置回 `queued`（`progress=0`，清空错误/完成时间），随后任意 worker 可重新领取。
- 任务状态变更通过 `realtime::emit_job_updated` 发布到 Redis `smart:realtime`，所有实例的 WS 客户端都能收到 `job:updated`。
- 支持类型：`qa_batch`（批量质检分析）、`kb_reindex`（知识库重建/向量化）、`faq_generate`（从文档生成 FAQ）、`faq_mine`（从会话挖掘 FAQ）。

---

## 3. 技术栈与代码结构

### 3.1 Rust 技术栈

| 领域 | 组件 |
| --- | --- |
| HTTP / 路由 | `axum 0.8`（`multipart`、`ws` features）、`tower-http`（Trace / CatchPanic / RequestId） |
| 异步运行时 | `tokio`（rt-multi-thread、signal、process、fs、io-util、sync、time、net） |
| 数据库 | `sqlx 0.8`（PostgreSQL，运行期 SQL，无宏；`PgPool`） |
| Redis | `redis 0.27`（异步 `ConnectionManager`、Pub/Sub） |
| HTTP Client | `reqwest`（rustls，LLM/Webhook/自探活） |
| 序列化 | `serde` / `serde_json`（`preserve_order` 以兼容旧 JSON 字段顺序敏感场景） |
| 模板 SSR | `handlebars 6`（安全沙箱 Helpers） |
| 正则 | `fancy-regex`（兼容 JS 部分正则特性） |
| 加密 | `aes-gcm`、`hmac`、`sha2`、`scrypt`、`base64`、`hex`、`rand`、`uuid` |
| 文档解析 | `pdf-extract`、`zip`、`quick-xml`、`encoding_rs`、`flate2`、`tar` |
| 系统 | `socket2`（SO_REUSEPORT）、`libc`（SIGTERM/信号）、`clap`（模式参数） |
| 日志 | `tracing` + `tracing-subscriber` |

### 3.2 源码模块地图

`rust/crates/smart-server/src/`（约 6.2 万行 Rust）：

| 模块 | 职责 |
| --- | --- |
| `main.rs` | 模式入口、构建 Router、全部顶层路由注册、`nest_post_status` 中间件、优雅关闭与 ready 文件 |
| `config.rs` / `state.rs` / `db.rs` | 环境变量/.env 加载与生产弱密钥保护；共享 `AppState`（PG、Redis、HTTP、AI gateway、配置）；连接池 |
| `auth.rs` / `auth_api.rs` / `cli_auth.rs` | JWT/CLI token/cookie 鉴权与 scopes；登录/登出/me/改密；CLI 设备短码配对、审批、吊销 |
| `crypto.rs` / `crypto_gate.rs` / `validation.rs` | AES-256-GCM、JWT HS256、HMAC syncToken/handoff、scrypt；跨语言 gate；Zod-like 校验/错误 flatten |
| `admin_core.rs` | audit、jobs、analytics（QA/gaps/run-batch）、keywords、users |
| `admin_aiops.rs` | AI policy/providers/routes/usage、procedures、connectors、CLI skill-meta/skill-package |
| `admin_sites.rs` | 多站点 CRUD、平台聊天设置、诊断、demo init/clear、FAQ/chat 域名、rotate-secret |
| `admin_dashboard.rs` | `/api/v1/dashboard/overview` 聚合看板（趋势/漏斗/知识缺口/未留资诊断） |
| `admin_knowledge.rs` | embedding 配置、知识源 CRUD/上传/同步/scope/reindex/解析/chunk 预览、提示词模板中心 |
| `admin_faq.rs` | FAQ 文档 CRUD/导出/发布/归档/修订审批回滚、FAQ 候选生成/挖掘/审批/发布、设置 |
| `admin_conversations.rs` | 会话列表/详情/消息/接管/交回/解决/分析/Copilot；线索 CRUD/导入/清洗/批量清洗/导出 |
| `admin_releases.rs` | 静态热发布/回滚/导出、主题列表；system status/source-export/deploy/rollback；supervisor 发布对接 |
| `admin_misc.rs` | 剩余 Widget 路由（bootstrap/ping/chat/feedback）与站点品牌图片上传 |
| `widget.rs` / `widget_stream.rs` / `widget_lead.rs` / `widget_sync.rs` | 公开挂件：会话准备、SSE 流式、留电、同步消息、handoff ticket、Origin/HMAC/限流 |
| `chat_page.rs` / `chat_page_config.rs` / `chat_page_render.rs` | 独立对话页配置、一次性票据、`/chat/:siteKey` SSR 上下文与 HTML |
| `faq_engine.rs` / `faq_markdown.rs` / `faq_portal.rs` / `faq_portal_config.rs` / `faq_public.rs` | Handlebars 主题编译/安全渲染、Markdown/TOC、FAQ JSON/SSR/sitemap/custom domain/反馈 |
| `leads.rs` / `knowledge.rs` / `prompts.rs` / `marketing_defaults.rs` / `unconverted.rs` / `site_origin.rs` / `site_assets.rs` | 领域服务与共享逻辑（线索、检索、提示词、营销默认值、未留资诊断、Origin 校验、品牌资产） |
| `ai_gateway.rs` / `ai_runtime.rs` | 多供应商 LLM 网关：解密 provider key、场景路由、主备降级、chat/stream/embedding/rerank、用量记账、预算、缓存失效 |
| `ai_chat.rs` / `ai_rag.rs` / `ai_lead_cleaner.rs` / `ai_faq.rs` / `ai_tools.rs` / `ai_health.rs` | 人设/话术状态机与 SSE、Hybrid RAG、线索清洗、FAQ 生成/挖掘/分析、Copilot/会话质检、健康探活 |
| `documents.rs` | `/v1/documents/parse` 与 `/v1/documents/chunk`（txt/md/json/csv/html/docx/pdf；program/delimiter/fixed_window/none/model 切片） |
| `realtime.rs` | `/ws` 原生 WebSocket、连接鉴权、房间 join、Redis Pub/Sub 信封解析与本地扇出 |
| `jobs_queue.rs` | 队列 schema 访问语义、SKIP LOCKED 领取、进度/心跳、成功/失败、stale 清扫、worker 主循环 |
| `supervisor.rs` | 蓝绿槽位、child spawn、ready 轮询、SIGTERM 排空、控制面 `/rollout` `/state`、slots.json |
| `storage.rs` / `migrate/` / `parity.rs` / `util.rs` / `error.rs` / `health.rs` | 本地存储键安全拼接与读写；幂等迁移/种子；对拍入口；JS 兼容工具；Nest 兼容错误体；健康检查 |

### 3.3 前端与 CLI 工作区

| Workspace | 技术 | 与后端关系 |
| --- | --- | --- |
| `apps/console` | React 19 + Vite 6 + TanStack Query + React Router | 使用 `/api/v1/**` JWT/Cookie 鉴权；Inbox/Leads 使用原生 WebSocket `/ws` |
| `apps/widget` | 原生 JS/CSS 构建（esbuild 风格构建脚本） | `smart.js`、`chat-page.js`、`chat-page.css` 静态热发布产物，由 Nginx `/widget/` 挂载 |
| `apps/faq-portal` | 主题模板 + 构建脚本 | `themes/default/*.hbs` + assets 交由 Rust SSR 渲染 |
| `apps/cli` | TypeScript + esbuild 单文件 `smart.mjs` | 调 `/api/v1/**`；全管理命令与热发布；并在 `skills/smart-admin/cli/smart.mjs` 同步分发 |
| `packages/faq-engine` | TS / Handlebars | 仍作为 CLI/faq-portal 本地主题校验与构建工具链；Rust 端 `faq_engine.rs` 渲染保持契约一致 |
| `packages/ui-tokens` | CSS tokens | Console 通过相对路径引入 |
| `packages/shared` | 共享 TS 类型 | 前端/工具类型补充 |

---

## 4. 核心请求链路

### 4.1 C 端对话链路（Widget SSE）

```mermaid
sequenceDiagram
  participant W as 访客挂件/独立页
  participant NG as Nginx
  participant S as Rust serve 实例
  participant R as Redis
  participant PG as PostgreSQL
  participant AI as AI Runtime (Gateway/RAG/Chat)
  participant LLM as 外部 LLM Provider

  W->>NG: POST /api/v1/widget/chat/stream
  NG->>S: 透传 SSE（proxy_buffering off）
  S->>S: Origin 校验 / 限流(Redis INCR) / HMAC 验签 / payload 校验
  S->>PG: prepare_chat_session（站点配置/访客/会话/历史上下文）
  S->>R: 计数/缓存/必要的票据/同步状态
  S->>AI: chat 决策（route scene=chat_reply → chat 或 stream）
  AI->>PG: 读取 ai_providers（AES 解密）/ ai_scene_routes / agent_prompts / knowledge
  AI->>LLM: 按供应商协议请求流式响应
  AI-->>S: 流式 delta
  S-->>W: SSE event: meta/status/delta/done（逐字 flush）
  S->>PG: 持久化 messages / 更新 conversations / lead_captured / usage_logs
  S->>R: 发布 realtime 事件（如需更新工作台）
```

关键契约：
- 成功响应状态为 `200`（显式豁免默认 POST 201），Header 含 `Content-Type: text/event-stream`、`Cache-Control: no-cache, no-transform`、`X-Accel-Buffering: no`。
- SSE 事件序列：`meta` → 可选 `status` → `delta`… → `done`；`done` 附带 `reply`、`confidence`、`sentiment`、`handoff`、`showLeadCard`、`citations` 等。
- `prepare_chat_session` 完整兼容原 NestJS 逻辑：站点模式（service/marketing/hybrid）、公开/认证 audience、来源 Origin 校验、HMAC 登录态验签、会话复用或新建、限流与一次性接力票据。

### 4.2 公开线索与同步

- `POST /api/v1/widget/lead`：Origin + 限流 → 线索规范化/去重/入库 → 可选 AI 清洗 → 写 audit/realtime `lead:captured`（初始与清洗完成事件）。
- `POST /api/v1/widget/handoff-ticket`：生成 Redis `od:chat_ticket:ct_<36hex>`（TTL 60s）并返回 ticket；服务端校验站点、可选会话归属、HMAC。
- `GET /chat/:siteKey?ticket=...`：`consume_handoff_ticket` 使用 Redis **`GETDEL` 原子消费**，跨实例并发仅一个请求能读到上下文；随后把 `handoffConversation`、预填文本、来源 URL 等注入 `window.__SMART_CHAT_BOOT__` SSR 页面。
- `GET /api/v1/widget/conversations/:id/messages`：根据 `syncToken = HMAC(sync:{siteKey}:{conversationId}:{visitorUid})` 校验后增量拉取坐席回复，严格过滤 `internal_note = TRUE`。

### 4.3 FAQ 门户与独立对话页 SSR

- **FAQ 门户**：
  - `/faq`、`/faq/list`、`/faq/category/:cat`、`/faq/tag/:tag`、`/faq/p/:slug`，以及站点路径 `/faq/site/:siteKey/**`。
  - 自定义域名/`/_portal/**`：`portal_dispatch` 解析 `Host`/`X-Forwarded-Host`，先查 Redis `faq:domain:{clean_host}`（命中 `__NONE__` 也缓存），再查 `site_faq_domains` 绑定 → 选择站点主题配置渲染。
  - 主题解析顺序：`RELEASES_DIR/faq-portal/{theme}/current` → `default/current` → 仓库内置主题；`release-meta.json` 提供 `releaseNo` 作静态资源版本号。
  - 模板由 `faq_engine.rs` 安全编译（白名单 helper、CSS/URL 消毒、JSON-LD），输出 HTML + TOC + `FAQPage` JSON-LD。
- **独立对话页** `/chat/:siteKey`：
  - 解析平台路径/自定义客服域名（`site_chat_domains`，Redis `chat:domain:*` 缓存）；
  - 应用打开模式、平台路径访问限制、`forcePrimaryDomain` 重定向与查询参数保留；
  - 消费票据、拼装品牌/主题/FAQ/快捷问题上下文，SSR 输出 boot 数据，前端 `chat-page.js` 接管交互。
- **公开 API**：`/api/v1/public/faqs`、`/api/v1/public/faqs/:slug/feedback`、`/api/v1/public/custom-domain/allow-tls`（同时识别 FAQ 与客服域名）、`/sitemap-faq.xml`、站点 sitemap。

### 4.4 管理台 API 与错误/HTTP 语义

- 路由均为 `/api/v1/**`，使用 `auth.rs::require_auth`：
  1. `Authorization: Bearer <JWT 或 CLI token>`；
  2. Cookie `smart_session`（管理员登录会话，HttpOnly/SameSite=Lax/Secure-in-prod）；
  3. 开发环境 `AUTH_DEV_BYPASS=true` 可绕过（生产强制忽略）。
- 权限域：`read`、`ops:write`、`web:deploy`、`auth:admin`（CLI 设备令牌可请求/审批子集；super_admin 拥有全部）。
- 兼容旧 NestJS HTTP 约定：
  - `nest_post_status` 中间件统一将成功 `POST /api/**` 转为 `201 Created`（`/api/v1/widget/chat/stream` 显式保持 200）。
  - 错误体包含 `statusCode`、`message`、`error`；内置异常含 `error` 字段，未知内部错误返回通用 `Internal server error`；Zod-like 校验错误返回 `formErrors`/`fieldErrors` flatten 结构。
  - 所有响应带 `X-Request-Id`（可传入覆盖）；请求/响应日志含 method/path/request_id/latency/status。
- 响应与字段命名保持 JS 兼容：`camelCase`、ISO/JS Date 字符串格式（`js_date_string`）、BigInt 数字序列化等由 `util.rs` 统一实现。

### 4.5 实时协同 WebSocket `/ws`

```mermaid
flowchart LR
  A["Console WS client<br/>(InboxPage / LeadsPage)"] -->|"ws://host/ws?token= | Cookie | Bearer"| N["Nginx /ws"]
  N --> S1["serve 实例 A"]
  S1 -->|"PUBLISH envelope"| R[("Redis channel smart:realtime")]
  R --> S1
  R --> S2["serve 实例 B"]
  S2 --> B["WS client B"]
```

- 鉴权：`Authorization: Bearer`、query `?token=`/`?access_token=`、Cookie `smart_session`，或 development dev bypass；连接成功发送 `{"event":"connected","payload":{}}`。
- 客户端消息：
  - `{"event":"ping"}` → `pong`；
  - `{"event":"conversation:join","conversationId":"..."}` → 仅该连接订阅此会话的 `message:new`，返回 `conversation:joined`。
- 服务端广播事件（frame 统一 `{event, payload}`）：
  - `conversation:updated`：所有连接；
  - `message:new`：仅已 join 对应会话的连接；
  - `lead:captured`：所有连接（初始/清洗完成）；
  - `job:updated`：所有连接（任务入队/领取/进度/成功/失败/重排）。
- 信封（Redis）：`{kind:"conversation"|"lead"|"job", conversationId?, jobId?, payload}`。
- 可靠性：发布失败两次重试后回退本地 broadcast（单实例可用）；订阅断开每 500ms 重连；Console `lib/realtime.ts` 自动重连与心跳；Socket.IO 已完全移除，仅 Nginx 保留 `/socket.io/` 兼容路径用于旧 bundle 回滚（当前指向 Rust）。

### 4.6 异步任务链路

```mermaid
sequenceDiagram
  participant API as 任意 serve 实例
  participant PG as PostgreSQL async_jobs
  participant W1 as worker-1
  participant W2 as worker-2
  participant R as Redis smart:realtime
  participant WS as WS 客户端

  API->>PG: INSERT async_jobs(status=queued, type, payload)
  API->>R: emit job:updated queued
  par 多 worker 竞争
    W1->>PG: UPDATE ... WHERE id=(SELECT ... FOR UPDATE SKIP LOCKED LIMIT 1)
  and
    W2->>PG: 同上（跳过已锁定行）
  end
  W1->>R: emit running/progress
  W1->>PG: 定期 set_job_progress（刷新 started_at 心跳）
  W1->>PG: finish_job_success / failed（result_json/error_message/finished_at）
  W1->>R: emit succeeded/failed
  R-->>WS: job:updated 跨实例广播
  Note over W1,PG: 若 worker 崩溃无心跳 → 清扫器将 stale running 置回 queued → 其他 worker 重领
```

- 队列 API 端点（serve 仅入队，不执行）：`POST /api/v1/analytics/run-batch`、`/api/v1/knowledge/reindex`、`/api/v1/faq/generate-from-source`、`/api/v1/faq/mine-from-conversations` 等返回 `{job}`。
- `GET /api/v1/jobs`、`/api/v1/jobs/:id` 查询进度；`smart jobs watch <id>` 轮询。
- 调优环境变量：`ASYNC_JOB_STALE_SEC`（默认 120）、`ASYNC_JOB_HEARTBEAT_SEC`（默认 stale/3，至少 1）、`ASYNC_JOB_SWEEP_SEC`（默认 2）、`ASYNC_JOB_POLL_MS`（默认 250）、`JOB_QUEUE_CONSUMER_ENABLED`（生产 worker 默认 true）。

### 4.7 AI 运行时（进程内服务）

```mermaid
flowchart TB
  subgraph Entry["调用入口"]
    E1["Widget 对话 / SSE"]
    E2["FAQ 生成 / 挖掘任务"]
    E3["线索清洗 / 批量清洗"]
    E4["会话分析 / QA / Copilot"]
    E5["知识库 Embedding / Reindex / 检索"]
    E6["内部 HTTP /v1/* 兼容端点"]
  end

  subgraph Runtime["Rust AI Runtime"]
    RT["RuntimeResolver + 30s 租户配置缓存<br/>ai_providers / ai_scene_routes / embedding config"]
    GW["ProviderGateway<br/>OpenAI-compatible / Anthropic / Gemini"]
    RAG["Hybrid RAG<br/>pgvector 余弦 Top20 + BM25/pg_trgm Top60 + FAQ 直取 → RRF"]
    CHAT["人设/话术状态机<br/>chatMode 三态 / 留电时机 / 护栏 / 确定性兜底"]
    PIPE["FAQ Pipeline / Lead Cleaner / QA / Copilot"]
    DOC["文档解析与切片<br/>txt/md/json/csv/html/docx/pdf"]
  end

  subgraph External["外部与数据"]
    LLM["LLM Provider APIs"]
    PG[("PG: ai_* / knowledge_* / faq_* / prompts")]
  end

  Entry --> RT --> GW
  Entry --> RAG
  Entry --> CHAT
  Entry --> PIPE
  Entry --> DOC
  GW --> LLM
  GW --> PG
  RAG --> PG
  CHAT --> PG
  PIPE --> PG
```

- **场景路由**（`ai_scene_routes`）：`intent_router`、`chat_reply`、`agent_copilot`、`embedding`、`rerank`、`auto_analysis`、`faq_generation`、`lead_extraction`；支持全局默认与 `site_id` 覆盖、主/备 provider+model、温度/maxTokens/timeout/dailyTokenLimit。
- **供应商**（`ai_providers`）：`openai_compatible`、`anthropic`、`gemini`；API key 存 `api_key_enc`（AES-256-GCM），请求时解密；额外 headers 同样加密；支持模型能力列表 chat/embedding/rerank、健康状态、日 token 预算熔断、`ai_usage_logs` 记账。
- **降级**：路由/provider 不可用或超时按 maxRetries 重试后 fallback；仍失败则走确定性本地兜底（不依赖外部 LLM），保证 C 端可答与 FAQ/线索流程可运行。
- **混合检索**（`ai_rag.rs`）：`normalize_embedding_1536` 统一维度；向量余弦 + 全文/trigram + 已发布 FAQ 联合召回 + RRF 融合；站点/受众严格隔离；可选 rerank。
- **文档切片**：`documents.rs` 解析多格式文档并按 program / delimiter / fixed_window / none / model 策略切片，供知识库入库与编辑器预览。
- **兼容端点**：`/v1/chat/respond`、`/v1/chat/stream`、`/v1/rag/search`、`/v1/embeddings`、`/v1/documents/*`、`/v1/leads/clean`、`/v1/faq/*`、`/v1/copilot/suggest`、`/v1/analyze/conversation`、`/v1/prompts/test`、`/v1/runtime/*`、`/internal/reload`（供旧客户端/运维脚本与诊断使用，内部调用均为本地直调，不存在跨进程 HTTP 跳）。

---

## 5. 数据架构

### 5.1 PostgreSQL 数据域（32 张表）

数据库 schema 在迁移期间保持不变，Rust 启动时执行幂等迁移链（`rust/migrations/002..014` + `infra/postgres/init/01-extensions-and-schema.sql` 基础结构）：

| 数据域 | 主要表 |
| --- | --- |
| 租户/账号/鉴权 | `tenants`、`admin_users`、`cli_devices`、`cli_pairing_codes` |
| 站点与域名 | `sites`、`site_chat_domains`、`site_faq_domains` |
| 会话/访客/消息 | `visitors`、`conversations`、`messages` |
| 线索 | `leads`、`lead_activities` |
| 知识库/检索 | `knowledge_sources`、`knowledge_chunks`（pgvector `vector(1536)` + tsvector） |
| FAQ 与内容运营 | `faq_documents`、`faq_revisions`、`faq_candidates`、`faq_generation_jobs`、`business_keywords` |
| AI 配置与审计 | `ai_providers`、`ai_scene_routes`、`ai_usage_logs`、`agent_prompts`、`agent_prompt_revisions`、`procedures`、`connectors` |
| 质量与任务 | `qa_evaluations`、`async_jobs`、`audit_logs` |
| 热发布元数据 | `web_releases`、`schema_migrations` |

要点：
- 迁移通过 `schema_migrations(version, name)` 记录，已应用版本跳过；基础 SQL 可重复执行；二进制内嵌 SQL（`include_str!`），不依赖外部迁移文件路径。
- 启动 bootstrap 还会确保默认管理员（`ADMIN_INIT_*`）、默认 AI 场景路由与基础配置存在。
- JSONB 字段保留旧服务结构（如 `theme_json`、`marketing_config_json`、`faq_config_json`、`chat_page_config_json`、`payload_json`、`result_json` 等）。

### 5.2 Redis 键空间与用途

| Key / Channel | 类型 | TTL | 用途 |
| --- | --- | --- | --- |
| `ratelimit:{key}` | String(INT) | 窗口秒数 | 固定窗口限流：登录 `login:{ip}:{username}` 12/300s；公开 ticket 30/60s；挂件 ping 60/60s；chat stream 35/60s；lead 10/60s；sync 40/60s 等 |
| `od:chat_ticket:{token}` | String(JSON) | 60s | 浮窗→独立页接力票据；`GETDEL` 原子一次性消费 |
| `faq:domain:{clean_host}` | String | 30s（`__NONE__` 10s） | FAQ 自定义域名 → siteId 缓存 |
| `chat:domain:{clean_host}` | String | 30s（`__NONE__` 10s） | 独立客服域名 → siteId/站点信息缓存 |
| `cli:revoked:{token_hash}` | String | 30 天/按实现 | CLI 设备令牌吊销快速标记（配合 DB status） |
| `smart:realtime` | Pub/Sub channel | - | 所有 serve 实例实时事件扇出信封 |
| `job` / `audit` 等临时键 | - | - | 任务与登录限流辅助状态 |

原则：Redis 只存**可丢失/可重建的协调态**（缓存、计数、短期票据、广播、吊销快标记）；事实数据与任务状态全部落 PostgreSQL，因此 Redis 重启或短暂不可用时不影响数据正确性（实时事件降级本地广播、限流/票据需要 Redis 才能跨实例安全）。

### 5.3 本地存储与发布目录

```text
STORAGE_DIR/                         # 业务文件（配置 STORAGE_DIR；生产 /data/storage）
  brand-assets/<siteId>/...          # 品牌素材（上传校验 Magic Bytes，禁 SVG）
  knowledge/...                      # 知识库原件/解析件（按记录键）
  releases/                          # 发布包归档（作为本地归档与回滚来源）
    console/<releaseNo>.tar.gz
    widget/<releaseNo>.tar.gz
    faq-portal/<themeKey>/<releaseNo>.tar.gz
    system/<releaseNo>.tar.gz
    system/bin/<releaseNo>/smart-server

RELEASES_DIR/                        # 静态热发布与系统产物（生产 /data/releases，Nginx 只读挂载）
  console/
    current/                         # 当前生效，原子覆盖（assets 先、入口文件后）
    WEB-INIT-000/ ...                # 历史版本目录（保留最近 10 个）
  widget/
    current/ · WIDGET-INIT-000/ ...
  faq-portal/<themeKey>/
    current/ · FAQ-INIT-000/ ...
  system/
    SYS-INIT-000.tar.gz · SYS-<date>-NNN.tar.gz   # 源码快照
    bin/<releaseNo>/smart-server               # 已安装二进制（回滚复用）
    slots.json                                    # supervisor 蓝绿状态
    .slots/blue.<releaseNo>.ready / green.<...>.ready
```

---

## 6. 认证、加密与安全

### 6.1 密码学格式（与旧栈字节级兼容）

| 能力 | 格式/算法 |
| --- | --- |
| 密文 | `v1:{iv_b64}:{tag_b64}:{data_b64}`；AES-256-GCM，key = `SHA-256(APP_MASTER_KEY)`，12-byte IV，16-byte tag |
| 管理员 JWT | Header `{"alg":"HS256","typ":"JWT"}`，payload `{sub,username,name,role,tenantId,iat,exp}`，base64url 无 padding，HMAC-SHA256(`JWT_SECRET`)；会话 7 天；同时下发 HttpOnly 同源 Cookie `smart_session` |
| 密码 | `scrypt:{salt_hex}:{derived_hex}`，N=16384,r=8,p=1,dklen=64，salt 16 字节 hex；校验常量时间 |
| syncToken | `HMAC-SHA256(syncSecret, "sync:{siteKey}:{conversationId}:{visitorUid}")` hex；`syncSecret` 取 `JWT_SECRET`（为空时 fallback `smart-widget-sync-fallback-key`） |
| Handoff auth | `{exp}.{hex(HMAC-SHA256("hauth:{siteKey}:{externalUserId}:{exp}"))}` |
| 解密降级 | 非 `v1:` 前缀密文原样返回（兼容明文历史数据与本地开发） |

### 6.2 认证体系

- **管理员登录**：`POST /api/v1/auth/login`，Zod 风格校验、5 分钟 12 次/账号+IP 限流、成功返回 `{token,user}` + Cookie、审计 `auth.login`/`auth.login_failed`；`/auth/logout` 清 Cookie/审计；`/auth/me` 返回当前 actor；`PATCH /auth/password` 校验旧密码（兼容旧 CLI `currentPassword` 别名）、换发新 token、使旧会话失效。
- **CLI 设备令牌**：
  1. `POST /api/v1/cli/pair/start` 生成 `OMD-XXXXXX` 短码与 `pollSecret`，存 `cli_pairing_codes`（10 分钟过期）；
  2. 管理员 `GET /api/v1/cli/pair/pending` 查看、`POST /api/v1/cli/pair/:code/approve|reject` 审批（可裁剪 scopes）；
  3. CLI `POST /cli/pair/poll` 取回一次性 AES 加密 token，明文只在批准后返回一次；
  4. 设备表仅存 `token_prefix` 与 `token_hash`；请求携带 `Authorization: Bearer <cli token>`，每次鉴权校验 DB status + Redis 吊销标记；
  5. `GET /cli/devices`、`POST /cli/devices/:id/revoke` 支持随时吊销（秒级生效）。
- **权限域**：`read`、`ops:write`、`web:deploy`、`auth:admin`；各控制器按需组合（例如 release deploy 需 `web:deploy`，system deploy/rollback 需 `auth:admin + web:deploy`）。
- **角色**：`super_admin`、`ops`、`agent`；用户管理、CLI 发布页等仅非 agent 可见；后端按 scopes/role 强制。

### 6.3 输入安全与防护

- **Origin/域名校验**：`site_origin.rs` 解析 `Host`/`Origin`/`Referer`/`X-Forwarded-*`；白名单支持精确域名、通配子域、`localhost/127.0.0.1` 任意端口；挂件/对话/FAQ 域名严格隔离。
- **SSRF**：AI provider/webhook URL 默认禁止私网/回环/云元数据 `169.254.169.254`；`ALLOW_PRIVATE_AI_ENDPOINTS=true` 才允许本地 Ollama/vLLM（云元数据始终拒绝）。
- **上传**：品牌图片校验 Magic Bytes（PNG/JPEG/WebP/GIF/ICO），禁止 SVG，返回 `X-Content-Type-Options: nosniff`；知识库上传限制体积与安全解析；发布包/源码包校验扩展名、路径穿越、软硬链接、文件数/解压体积上限；保存一律落 `STORAGE_DIR` 并返回 `local://` 键。
- **XSS/模板**：FAQ 主题 `.hbs` 在受限 Handlebars 环境中编译渲染（禁用原型链访问、白名单 Helpers、CSS/URL 消毒）；聊天页富文本转义；自定义 CSS 过滤。
- **错误与日志**：生产弱密钥启动直接失败；错误体不泄漏堆栈；`tracing` 记录请求 ID 与延迟；审计日志记录登录、配置、发布、回滚、用户与设备操作。

---

## 7. 部署架构与运维

### 7.1 生产 Docker Compose 拓扑

执行：`docker compose -f docker-compose.yml -f docker-compose.prod.yml up -d --build`

| 服务 | 镜像/构建 | 端口 | 关键挂载/环境 | 健康检查 |
| --- | --- | --- | --- | --- |
| `postgres` | `pgvector/pgvector:pg16` | host `127.0.0.1:54388→5432` | `smart_postgres_data`；`./infra/postgres/init:/docker-entrypoint-initdb.d:ro` | `pg_isready` |
| `redis` | `redis:7-alpine` | host `127.0.0.1:6388→6379` | AOF 持久化；密码认证 | `redis-cli ping` |
| `rust-api` | `rust/Dockerfile`（builder + runtime 带 cargo） | 容器内 `3100`；supervisor 控制 `3101` | `command: --mode supervisor`；`./data/releases:/data/releases` rw；`./data/storage`；`./rust:/app/rust` + `rust_target` 缓存；`infra/postgres/init`、前端 dist/themes 只读 | `/api/health` |
| `rust-worker` | 同一镜像 | 无 | `command: --mode worker`；`JOB_QUEUE_CONSUMER_ENABLED=true`；共享 PG/Redis/storage，releases 只读 | 依赖 rust-api 健康 |
| `gateway` | `nginx:1.27-alpine`（来自 base compose） | host `${GATEWAY_PORT:-8788}→80`（prod 默认 `127.0.0.1:18788`） | Nginx 模板；`./data/releases:ro`；console dist/prototype；环境 `API_UPSTREAM/RUST_UPSTREAM/AI_UPSTREAM` 默认 `rust-api:3100` | `/healthz` |

> 终态生产编排仅包含以上 5 个服务，无 `api`（NestJS）与 `ai-engine`（FastAPI）服务；`docker compose config` 验证无旧服务/挂载/环境变量残留。

### 7.2 Nginx 边缘路由

`infra/nginx/default.conf.template` 核心分流：

| 路径 | 上游/动作 | 说明 |
| --- | --- | --- |
| `/healthz` | 直接返回 JSON | 网关自身健康 |
| `/api/v1/widget/chat/stream` | `RUST_UPSTREAM` | SSE 零缓冲（`proxy_buffering off` / `proxy_read_timeout 120s`） |
| `/api/v1/widget/`、`/api/v1/public/`、`/chat/` | `RUST_UPSTREAM` | C 端公开接口与独立页 SSR（自定义域名与平台域名均放行） |
| `/api/`、`/api/v1/releases/deploy`、`/api/v1/system/deploy`、知识上传/解析 | `API_UPSTREAM`（prod=`rust-api:3100`，dev 可覆盖） | 管理台业务/上传/热发布，仅管理台域名可访问 |
| `/ws` | `RUST_UPSTREAM` | 原生 WebSocket（Upgrade 头、86400s 读超时，仅管理台域名） |
| `/socket.io/` | `API_UPSTREAM` | 保留旧 console bundle 回滚兼容（当前同样落到 Rust，返回 404） |
| `/ai-engine/health` | `${AI_UPSTREAM}/health` | 兼容旧探活路径，默认 `rust-api:3100` |
| `/widget/` | 静态 alias `/data/releases/widget/current/` | 挂件与独立页静态产物（CORS `*`、Cache-Control 300s revalidate） |
| `/faq-assets/<theme>/...` | 静态 alias `/data/releases/faq-portal/<theme>/current/assets/...` | FAQ 主题资源；`release-meta.json` 禁缓存 |
| `/faq`、`/faq/*`、`/sitemap-faq.xml` | 管理台域名走 `RUST_UPSTREAM`，其他域名内部重写到 `/_portal` 后走 `RUST_UPSTREAM` | 平台 FAQ 与自定义 FAQ 域名分流 |
| `/`、`/assets/`、`/index.html`、`/release-meta.json` | 管理台根 `/data/releases/console/current`；非管理台域名 404 | Console SPA 与静态资源 |
| 其他未知路径 | Console fallback `try_files /index.html` | 仅管理台域名 |

### 7.3 环境变量清单

| 变量 | 默认/示例 | 说明 |
| --- | --- | --- |
| `NODE_ENV` | `development` / `production` | production 下强密钥校验与 Cookie Secure |
| `DATABASE_URL` | `postgresql://smart:...@postgres:5432/smart` | PG 连接串 |
| `REDIS_URL` | `redis://:...@redis:6379/0` | Redis 连接串 |
| `APP_MASTER_KEY` / `JWT_SECRET` / `INTERNAL_API_TOKEN` | 生产必须强随机 | AES 主密钥 / JWT 签名 / 内部端点 token |
| `API_HOST` / `API_PORT` | `0.0.0.0` / `3100` | serve 监听地址 |
| `SMART_SUPERVISOR_PORT` | `API_PORT+1` (3101) | supervisor 控制端口（容器内） |
| `SMART_DRAIN_TIMEOUT_SEC` | `120` | 优雅排空上限 |
| `SMART_ROLLOUT_TIMEOUT_SEC` | `45` | 新槽位 ready 等待上限 |
| `STORAGE_DIR` | `./data/storage` / `/data/storage` | 本地存储根目录 |
| `RELEASES_DIR` | `./data/releases` / `/data/releases` | 静态/系统发布根目录 |
| `RELEASES_SYNC_INTERVAL_SEC` | `2` | 多实例 active 发布同步周期（0 关闭） |
| `JOB_QUEUE_CONSUMER_ENABLED` | worker 默认 true | worker 消费开关 |
| `ASYNC_JOB_STALE_SEC` / `HEARTBEAT_SEC` / `SWEEP_SEC` / `POLL_MS` | `120` / `15` / `5` / `250` | 任务队列租约/心跳/清扫/轮询 |
| `ADMIN_INIT_USERNAME` / `ADMIN_INIT_PASSWORD` / `ADMIN_INIT_NAME` | `admin` / 强密码 / 名称 | 首次 bootstrap 管理员 |
| `TENANT_NAME` | `客服系统 · 生产工作空间` | 默认租户名 |
| `SEED_DEMO_DATA` | `false` | 是否自动写入演示数据 |
| `PUBLIC_API_URL` / `PUBLIC_WEB_URL` / `PUBLIC_CHAT_URL` / `FAQ_CNAME_TARGET` / `CHAT_CNAME_TARGET` | 域名配置 | 对外 URL 与 CNAME 指引 |
| `CONSOLE_HOST_REGEX` / `CONSOLE_HOSTS` | 正则/列表 | 管理台域名白名单（Nginx/后端协作） |
| `ALLOW_PRIVATE_AI_ENDPOINTS` | `false`（生产） | 是否允许私网/回环 AI 端点（云元数据始终禁止） |
| `LLM_API_KEY` / `LLM_BASE_URL` / `LLM_MODEL` | 可选 | 无数据库 provider 时的环境兜底 |
| `API_UPSTREAM` / `RUST_UPSTREAM` / `AI_UPSTREAM` | `rust-api:3100`（生产） | Nginx 上游（可灰度/回滚配置） |
| `GATEWAY_BIND_IP` / `GATEWAY_PORT` | `127.0.0.1` / `8788`（prod 默认 `18788`） | 宿主机网关绑定 |
| `SMART_SYSTEM_BUILD_CMD` / `SMART_BUILT_BINARY_PATH` / `SMART_SYSTEM_BUILD_TIMEOUT_SEC` | 可选 | Rust 在线发布构建钩子（默认 `cargo build --release --bin smart-server`） |

### 7.4 宿主机 systemd 与宝塔部署

- `infra/systemd/smart-api.service`：`WorkingDirectory=/opt/smart`，`ExecStart=/opt/smart/smart-server --mode supervisor`，`Restart=always`。
- `infra/systemd/smart-worker.service`：`ExecStart=/opt/smart/smart-server --mode worker`，默认开启队列消费。
- `infra/baota/bootstrap-baota.sh`：零冲突高位端口（Gateway/PG/Redis）、自动生成强密钥 `.env`、执行 `docker compose -p smart -f docker-compose.yml -f docker-compose.prod.yml up -d --build` 并通过网关 `/api/health` 验收。
- 同机水平扩展：可额外启动多个 `smart-server --mode serve` 进程（不同 `API_PORT`）或容器副本 + 多个 `--mode worker`，共享同一 `DATABASE_URL`、`REDIS_URL`、`STORAGE_DIR`、`RELEASES_DIR`；Nginx 通过多实例 upstream / `RUST_UPSTREAM` 分发。跨实例依赖已全部落在 PG/Redis/共享卷，无需进程内共享。

---

## 8. 热发布体系（前端三端 + 服务端系统）

### 8.1 两类发布

| 类型 | 目标 | 链路 | 生效/回滚 |
| --- | --- | --- | --- |
| 前端静态发布 | `console`、`widget`、`faq-portal`（按 `themeKey`） | CLI/API 上传 tar.gz → 校验入口与安全 → 解压到 `RELEASES_DIR/<target>/<releaseNo>/` → 存储归档 → `sync_release_to_active_dir` 原子刷新 `current`（先 assets 后入口/模板）→ `web_releases` 记录 active | Nginx 静态即时生效（shared volume）；回滚只需重新切换 `current` 到历史 release；多实例被 `sync_active_web_releases` 启动+周期同步保持一致 |
| 服务端系统发布 | `system` | CLI/API 上传源码 tar.gz → 校验/解压 → 备份当前源码 → 应用源码 → `cargo build --release --bin smart-server`（或构建钩子）→ 安装 `RELEASES_DIR/system/bin/<releaseNo>/` + 归档 `STORAGE_DIR/releases/system/` → `web_releases(target=system)` 记录 → supervisor `/rollout` 蓝绿切换 | 新槽位就绪接收流量、旧槽位 SIGTERM 排空；回滚直接复用历史已安装二进制调用 `/rollout`（无需编译，~0.1s 级） |

### 8.2 多实例一致性与在途状态

- 共享 `./data/releases` 卷保证同机多实例与 Nginx 看到同一份静态产物；独立磁盘实例启动时从 `STORAGE_DIR` 归档回填，并每 `RELEASES_SYNC_INTERVAL_SEC` 比对 active 版本自动收敛。
- 发布切换期间：
  - **新连接**由新槽位/新实例接收；
  - **在途 SSE 长连接**由旧槽位完成排空（graceful shutdown 不中断已在处理的请求）；
  - **在途后台任务**在 PostgreSQL `async_jobs` 中，由 worker 独立消费并有心跳/重领兜底，不受 serve 重启影响；
  - **一次性票据/限流**在 Redis 原子操作，跨实例一致。

### 8.3 CLI 热发布命令

```bash
# 前端三端
smart web build --target console --dir ./apps/console/dist --json
smart web deploy --target console --dir ./apps/console/dist --note "运营看板更新" --json
smart web deploy --target widget --dir ./apps/widget/dist --note "挂件更新" --json
smart web deploy --target faq-portal --theme default --dir ./apps/faq-portal/themes/default --note "帮助中心改版" --json
smart web rollback <WEB-YYYYMMDD-NNN> --json

# 服务端二进制蓝绿发布 / 秒级回滚
smart system deploy --dir . --note "Rust 后端升级" --json
smart system status --json
smart system releases --json
smart system rollback <SYS-YYYYMMDD-NNN> --json
```

---

## 9. 可观测性、健康检查与运维接口

| 能力 | 路径/组件 | 说明 |
| --- | --- | --- |
| 网关存活 | `GET /healthz`（Nginx） | 返回 gateway JSON |
| Rust 健康 | `GET /api/health` | 返回 `status/service/timestamp/dependencies{postgres,redis,storage,aiEngine,aiEngineMode}`；Console 顶部健康指示使用 |
| 内部 AI 探活 | `GET /health`（Rust 内部路径）/ Nginx `/ai-engine/health` | 兼容旧探活路径 |
| 系统状态 | `GET /api/v1/system/status` | pid、nodeVersion（运行环境版本标识）、uptimeSec、nodeEnv、restartStrategy（`supervisor_blue_green`）、activeSystemRelease、activeWebReleases、gitCommit、repoRootAvailable |
| 运行日志 | stdout/stderr（tracing） | 每请求含 `request_id`、method、path、latency、status；支持 `x-request-id` 注入 |
| 审计 | `audit_logs` + `/api/v1/audit` | 登录/设备/发布/回滚/管理操作全记录 |
| 任务观测 | `async_jobs` + `/api/v1/jobs` + WS `job:updated` | 状态、进度、错误、结果 JSON |
| 发布观测 | `web_releases` + `RELEASES_DIR/system/slots.json` | active/previous 槽位、PID、releaseNo |
| 用量与预算 | `ai_usage_logs` + `/api/v1/ai/usage` | 调用次数/tokens/延迟/降级/成本与日预算熔断 |

---

## 10. 测试与验收体系

| 验收域 | 脚本 | 覆盖要点 |
| --- | --- | --- |
| 跨语言加密互操作 | `bash rust/scripts/crypto_interop_gate.sh` | Node ↔ Python ↔ Rust 的 AES-GCM、JWT HS256、HMAC、handoff 字节级一致 |
| C 端与边缘回归 | `test_widget_stream.py`、`test_nginx_gray.py`、`test_ai_offline_docs.py` 等 Rust 独立 E2E；`rust/scripts/parity_*` / `test_faq_portal.py` / `test_chat_page.py` 等为迁移期 Node/Python 对拍脚本（旧栈下线后保留作历史参考） | SSE、留电、检索、FAQ/独立页 SSR、Nginx 路由与回滚；迁移期逐项对拍已全部通过 |
| 实时 WS | `python3 rust/scripts/test_realtime_ws.py` | 双实例跨进程 Pub/Sub、鉴权变体、workspace 事件 |
| 持久化队列 | `python3 rust/scripts/test_async_worker.py` | 入队/消费分离、SKIP LOCKED、心跳防抢占、崩溃重领不重复 |
| 热发布 | `python3 rust/scripts/test_hot_release.py` | 三端多实例一致、冷实例回填、supervisor 蓝绿、在途 SSE/任务、秒级二进制回滚 |
| CLI 全命令 | `python3 rust/scripts/test_cli_full.py` | 168 次 CLI 调用覆盖全部子命令分支（auth 配对/设备/改密/升级技能、业务 CRUD、web/faq-portal/system 发布等） |
| Console 全页面 | `python3 rust/scripts/test_console_pages.py` | 无头 Chrome CDP：真实登录、14 个页面 + 二级页签，无 JS/控制台/HTTP 错误，Inbox+WS |
| 生产编排清理 | `python3 rust/scripts/test_prod_compose.py` | Compose 仅 5 服务、无旧栈残留、workspace/脚本/文档终态核对 |
| 1→N 扩容压测 | `python3 rust/scripts/test_scale_multi_instance.py` | 1→3 serve + 2 workers：广播/队列恰好一次/跨实例限流/一次性票据 12 并发仅 1 胜者 |
| 公开契约快照 | `python3 rust/scripts/test_public_contract_snapshot.py` | 35 个 HTTP 契约 + 23 个 CLI 输出 schema 对比 `fixtures/old_stack_contract_snapshot.json` |
| 单元测试 | `cargo test --manifest-path rust/Cargo.toml` | 48 项（配置、工具、Crypto、Redis、Origin、解析、AI 规则、队列等） |
| 构建/类型 | `cargo build --release --manifest-path rust/Cargo.toml`、`npm run typecheck`、`npm run build` | Rust release、前端 workspace 类型与打包 |

验收结果：OpenSpec 33/33 任务完成；迁移期间各阶段 parity/E2E 全部通过；最终下线后编排、文档、CLI、Console、扩缩容与公开契约回归均通过。

---

## 11. 演进历程与边界说明

### 11.1 从旧栈到新栈的迁移路径

```text
P0 基线与硬门禁：Cargo 工作区、DB 连接、加密互操作 gate（Node/Python/Rust 字节级一致）
P1 公开热路径：Rust 接管 C 端 SSE、留电、FAQ/独立页 SSR、Nginx RUST_UPSTREAM 灰度
P2 AI 运行时：LLM 网关、Hybrid RAG、人设/话术、线索清洗、FAQ/QA 管线、文档解析；下线 FastAPI
P3a 管理台 24 控制器：按域移植到 admin_* 模块；POST 201/错误体/字段兼容；CLI 对拍
P3b 实时：原生 WS /ws + Redis Pub/Sub 扇出；Console 移除 socket.io-client
P3c 持久化队列：async_jobs + worker + 心跳/stale 清扫 + 崩溃重领
P3d 热发布：静态三端多实例一致；system deploy supervisor 蓝绿 + 秒级回滚
P3e CLI/Console 全量回归：168 CLI 调用 + 14 页面浏览器回归
P3f 终态清理：移除 apps/api 与 apps/ai-engine，迁移 SQL 至 rust/migrations，清理 npm workspace/脚本/CI/文档
P4 验收：1→N 扩容压测、公开 URL/JSON 契约快照、文档与构建门禁
```

### 11.2 已知边界与运维注意

1. **WebSocket 与共享存储前提**：跨实例广播依赖 Redis；静态热发布依赖共享 `RELEASES_DIR` 卷，或通过 `STORAGE_DIR` 归档+周期同步收敛；不共享卷且无 storage 的独立节点无法看到其他节点新发布。
2. **本地存储**：项目保持本地磁盘存储（`local://`），多节点部署时 `STORAGE_DIR` 必须是共享网络/NFS 或同机挂载；对象存储抽象不是当前范围。
3. **supervisor 定位**：面向单机 Docker Compose/systemd 蓝绿；若未来迁移 Kubernetes，可由外部 Deployment 滚动更新替代 supervisor，`serve`/`worker` 本身无状态可直接作为 Deployment 多副本。
4. **迁移不改 schema**：`async_jobs` 复用 `started_at` 作为心跳租约列，不新增列；旧数据与表结构兼容。
5. **SQL/内存规模**：迁移以单实例性能与 1k 并发 SSE 为基线；若需更大规模，可独立拆分 worker 副本、增加 serve 副本并使用 PgBouncer/连接池参数调优。
6. **旧 Nginx `/socket.io/` 与 `/ai-engine/health`**：仅为旧前端 bundle/探活兼容保留路径，均路由至 Rust 上游，不再指向已删除的 Node/Python 服务。

---

## 12. 附录：管理台控制器与路由总览

| 模块文件 | 主要路由 |
| --- | --- |
| `main.rs` | `/healthz`、`/health`、`/api/health`、`/ws`、`/api/v1/auth/*`、`/api/v1/cli/pair/*`、`/api/v1/cli/devices*`、`/api/v1/widget/chat/stream`、`/api/v1/widget/lead`、`/api/v1/widget/handoff-ticket`、`/api/v1/widget/conversations/{id}/messages`、`/faq/**`、`/_portal/**`、`/chat/{site_key}`、`/api/v1/public/**`、`/v1/**` 兼容 AI 端点 |
| `admin_core.rs` | `/api/v1/audit`、`/api/v1/jobs*`、`/api/v1/analytics/{qa,gaps,run-batch}`、`/api/v1/keywords*`、`/api/v1/users*` |
| `admin_aiops.rs` | `/api/v1/ai/{policy,providers,routes,usage}*`、`/api/v1/procedures*`、`/api/v1/connectors*`、`/api/v1/cli/{skill-meta,skill-package}` |
| `admin_sites.rs` | `/api/v1/sites*`、`platform-chat-settings`、`demo/init|demo`、`diagnostics`、`faq-config`、`faq-domains*`、`chat-domains*`、`rotate-secret` |
| `admin_dashboard.rs` | `/api/v1/dashboard/overview` |
| `admin_knowledge.rs` | `/api/v1/knowledge/*`（embedding-config、sources、upload、sync、scope、reindex、parse-file、chunk-preview）、`/api/v1/prompts*` |
| `admin_faq.rs` | `/api/v1/faqs*`（设置、预览数据、reviews、jobs、generate、revisions、export、publish/archive）、`/api/v1/faq/candidates*`、`/api/v1/faq/{generate-from-source,mine-from-conversations}` |
| `admin_conversations.rs` | `/api/v1/conversations*`（messages、takeover、handback、resolve、analyze、copilot）、`/api/v1/leads*`（export、parse-preview、ingest、batch-clean、clean） |
| `admin_releases.rs` | `/api/v1/releases*`（current、faq-portal/themes、export、deploy、rollback）、`/api/v1/system*`（status、source-export、deploy、rollback） |
| `admin_misc.rs` | `/api/v1/widget/{bootstrap,ping,chat,feedback}`、`/api/v1/sites/{id}/assets/upload` |
| `supervisor.rs` | 控制面（仅 `127.0.0.1:SMART_SUPERVISOR_PORT` + token）：`POST /rollout`、`GET /state` |

---

> 本文档随 `rust-backend-migration` 终态代码维护；涉及新增路由、Redis 键、环境变量、发布流程或部署拓扑变更时，请同步更新本文件、`rust/README.md` 与 `docker-compose.prod.yml`。

---

## SaaS 扩展：租户、账期与服务状态（saas-multi-tenant-platform）

- **账本与投影**：`billing_periods`（试用 / 正式账期，同租户不重叠，试用期每租户唯一）决定权益，`billing_usage`（`conversation_id` 主键、不可变、不引用可级联删除的站点/会话）决定已用；`subscriptions` 的用量/状态字段与 `sites.service_status` 只是投影，由 `billing::recompute_service_status` 同步。
- **统一判定规则**（`billing::evaluate_service_status`，使用数据库 `NOW()`）：平台租户站点免计费；租户非 active → `suspended`；无覆盖当前时刻的账期 → `expired`；有限额度且本期流水数 ≥ 额度 → `quota_exhausted`；客户缺少订阅行视为数据异常（拒绝模型请求并告警）；否则 `ok`。每次会话准入都重新评估，不依赖请求开始时的站点投影。
- **会话准入**（`billing::assert_chat_available`，在 `prepare_chat_session` 中调用）：平台暂停 → 新旧会话一律 403 `TENANT_SUSPENDED`；`quota_exhausted` / `expired` → 新建或未记账会话 403 `QUOTA_EXHAUSTED` / `SUBSCRIPTION_EXPIRED`，已记账旧会话放行且不再记账但受 `ai_turn_count ≥ maxAiTurnsWhenSuspended`（默认 50）限制；新会话且配置了每日上限 → `DAILY_LIMIT_REACHED`。
- **按会话记账**（`billing::record_usage`）：仅在模型成功回复（`engineMode` 以 `llm(` 开头）后写入一条流水，`INSERT ... ON CONFLICT (conversation_id) DO NOTHING` 幂等，归入准入时记录的账期；平台、沙盒、降级、非模型回复不计；删站不删流水。
- **沙盒边界**：`/api/v1/sandbox/chat[/stream]` 需登录且站点属登录者租户，服务端写 `is_sandbox = true`；公开对话入口拒绝接续沙盒会话，预览入口拒绝普通会话，且沙盒不享受旧会话续聊豁免。
- **后台 AI 闸门**（`billing::assert_ai_features_available`）：在知识向量化/重建、FAQ 生成/挖掘/发布、线索清洗、副驾、质检、提示词联调等入口与 worker 执行前调用；手动暂停始终拒绝，计费到期/耗尽在 `blockBackendAiWhenSuspended` 开启时拒绝（403 `SUBSCRIPTION_REQUIRED`），不阻止普通留电落库。
- **按会话恢复**：`GET /api/v1/widget/conversations/{id}/messages` 校验站点、会话与 `syncToken` 后返回 `canContinue` 与 `serviceStatus`；`bootstrap.aiEnabled` 只表示可否新开对话；挂件与独立对话页（`smart.js` / `chat-page.js`）只在 `canContinue=true` 时恢复旧会话输入，发布 403 时禁用输入并展示留电。
- **平台客户运营**（`saas.rs`）：平台设置（收款码上传、默认定价、文案、官网申请表单）、开通申请队列与一键开通（租户 + 订阅 + 首个试用账期 + 站点 + 内置提示词副本 + 客户管理员强制改密，`SAAS_ACTIVATION_ENABLED` 控制）、客户列表/详情、暂停/恢复、按账期调整额度、按流水对账、订单（续费快照 / 加购 / 延期）与确认到账（首次转正式结转未用试用次数、提前续费排到已付期限之后、加购只改绑定账期、手动暂停不因到账解除）、客户侧账单汇总与自助续费订单/报告付款。
- **验证脚本**：`test_billing_gate.py`、`test_saas_flow.py`、`test_tenant_isolation.py`、`test_permission_matrix.py` 与 `check-tenant-constant.sh` 均在 CI 中运行。


## 会话进化闭环（conversation-evolution）

- **模块**：`evolution_coach.rs` 承载脱敏、字段护栏、三类留资归因与提案确定性基线 + `ProviderGateway` 模型精炼（场景先 `auto_analysis`，失败回退 `chat_reply`）；`evolution.rs` 承载 `/api/v1/evolution/*` 路由、巡检编排、提案生成 / A/B 回测 / 采纳派生与字段级回滚 / 拒绝、7 日转化窗口与 worker 定时循环；共享「本会话直接转化」SQL 判定位于 `unconverted.rs::build_direct_conv_converted_sql`。
- **数据**：迁移 `016_conversation_evolution_flywheel.sql` 新建 `lead_conversation_insights`（同租户同会话唯一）与 `prompt_optimization_proposals`，`conversations` 增加 `evolution_analyzed_at / evolution_analyzed_turn`，`leads` 增加直接归属与访客时间窗索引，`faq_generation_jobs.trigger_type` 扩展 `auto_idle_sweep` / `auto_on_lead`（`FAQ_SCHEMA_SQL` 同步）。`buyerSourced` 查询时推导，`buyerConverted` 复用 `faq_revisions.diff_meta_json`。
- **worker**：`run_worker` 并行启动 `evolution::watchtower_loop`（`EVOLUTION_WATCHTOWER_ENABLED` 默认开、`EVOLUTION_SWEEP_INTERVAL_SEC=300`、`EVOLUTION_SWEEP_INITIAL_DELAY_SEC=45`）；全局巡检单飞与会话互斥使用 PostgreSQL session advisory lock；每轮按租户过计费闸门并限制处理条数；单会话 / 单站点错误隔离，瞬时失败不推进游标；自动提案阈值 3 条未用教学洞察、每日站点上限 3 条、AI 失败退避 30 分钟（Redis 可用时）。
- **权限与闸门**：读接口 `read`、写接口 `ops:write`；所有查询绑定 `tenant_of(actor)`，跨租户 `siteId` / 资源 ID 返回 404；AI 入口（sweep / extract / generate / ab-test）与后台 / resolve 触发路径调用 `billing::assert_ai_features_available` 后才调用模型；非 AI 的 summary / list / apply / reject / rollback 不受闸门影响。
- **FAQ / 详情 / 看板联动**：`admin_faq::analyze_conversation_with_options` 支持新触发类型与买家权重，无人值守触发强制待审；FAQ 列表返回 `buyerSourced`，待审修订按 `buyerConverted` 优先并返回标记；会话与线索详情返回 `leadInsight`；线索状态变更 / 删除时清理不再满足直接转化的洞察；总览计数增加 `pendingPromptProposals / leadInsightsCount`。
- **路由**：`main.rs` 合并 `evolution::router()`：`GET /api/v1/evolution/summary|insights|proposals`，`POST /api/v1/evolution/sweep`，`POST .../conversations/{id}/extract`，`POST .../proposals/generate`，`POST .../proposals/{id}/ab-test|apply|reject|rollback`。
- **验证**：`cargo test`（脱敏 / 护栏 / 确定性基线单元测试）、`rust/scripts/test_evolution.py`、更新后的 `test_tenant_isolation.py` / `test_permission_matrix.py` / `test_billing_gate.py` / `test_console_pages.py` 与 `check-tenant-constant.sh`。
