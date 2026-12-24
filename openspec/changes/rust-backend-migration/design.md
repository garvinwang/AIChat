# Design

## Context

现有后端分两套运行时：NestJS（`apps/api`，24 个控制器 + Socket.IO + 自研迁移器 + 热发布）与 FastAPI（`apps/ai-engine`，LLM 网关 + Hybrid RAG + 人设/话术状态机）。访客热路径为「Nginx → NestJS →（内部 HTTP）→ FastAPI → 外部 LLM」，一次流式回复两处各占长连接。C 端对话已是无状态 SSE；后台实时仅 `InboxPage`/`LeadsPage` 两页消费 Socket.IO。动机与范围见 proposal.md，详细设计见 `docs/superpowers/specs/2026-12-24-rust-backend-migration-design.md`，本文件聚焦技术决策与迁移顺序。

## Goals / Non-Goals

**Goals:**
- 单一 Rust 后端，天然可水平扩展；每步产出可部署、可回滚的中间态。
- 对外契约（三端前端、CLI、公开 URL、数据结构）逐字节不变。
- 数据库/Redis/本地存储/边缘 Nginx 不替换。

**Non-Goals:**
- 不引入本地模型推理、不换 LLM 供应商网关。
- 不引入新数据存储或消息中间件（队列用现有 `async_jobs`，扇出用 Redis Pub/Sub）。
- 不改数据库 schema（连任务队列都不加列）。
- 不做一次性全量重写。

## Decisions

**1. 语言栈：`axum` + `tokio` + `sqlx` + `reqwest` + `handlebars` + `tracing` + `tokio-tungstenite` + `redis`**
- 理由：`axum` 生态成熟、`sqlx` 内置连接池且支持动态 SQL（贴合现有 drizzle 语义）；`reqwest` 覆盖 AI 引擎的外部 HTTP；`handlebars` crate 对现有 `.hbs` 主题逐字兼容。
- 备选：`actix-web`（生态略分裂，弃用）；`diesel`/`sea-orm`（对既有动态/发散 SQL 迁移成本更高，暂选 `sqlx`）；`minijinja`（语法非 Handlebars 全兼容，弃用于 SSR）。

**2. 仓库布局：新增 `rust/` Cargo 工作区，单二进制 `omnidesk-server`（`--mode worker` 进入队列消费），后续拆 lib crate**
- 理由：与 npm workspaces 并存、互不干扰；单二进制利于部署与滚动升级。
- 备选：单一 crate（后续业务扩张会膨胀）；多二进制（现阶段过度拆分）。

**3. 迁移策略：绞杀者 + Nginx 灰度为流结算点，P1 先替换 NestJS 层、Python ai-engine 暂留内部一跳**
- 理由：把「换语言」的并发/维护收益与「AI 运行时移植 + 热发布重设计」两大风险解耦；Nginx 按 URL 前缀切流是天然 seam。
- 备选：Big-bang（风险集中到最后），否决；P1 即吞 AI 引擎（P1 过大、红利延后），经确认否决。
- Nginx（`infra/nginx`）保持不变，仅新增 `RUST_UPSTREAM` 灰度前置；TLS 由宿主外层 Nginx/Caddy 承担。

**4. 后台实时：Socket.IO → 原生 WebSocket（`/ws`），Redis Pub/Sub 扇出**
- 理由：Rust 无成熟 Socket.IO 服务端 crate；原生 WS 是「一门语言」下的自然选择；扇出复用现有 Redis。
- 备选：继续 Socket.IO（需自研 Rust 端口，成本高）；纯轮询/SSE（实时性弱）。

**5. 任务队列：`async_jobs` + `FOR UPDATE SKIP LOCKED`，复用现有 `status`/`started_at` 做领取与心跳，不加列**
- 理由：严守「不改库」；无「重试」状态，用「running 超时无心跳 → 重新 queued」的清扫器替代，心跳复用 setProgress 时刷新 `started_at`。
- 备选：加 `claimed_by` 租约列（违背不改库，否决为默认）；新中间件（违反非目标）。

**6. 加密互操作：字节级奇偶，P0 硬 gate**
- 理由：三语言必须互通是正确性红线。密钥= `sha256(APP_MASTER_KEY)`；密文 `v1:{iv}:{tag}:{data}`；`v1:` 前缀才解密，`hmac_secret_enc`/`auth_config_enc` 明文使用；JWT HS256；`syncToken` 无状态 HMAC。
- 落地：P0 用固定样例做 Node/Python/Rust 三方 round-trip，全绿才推进。

**7. SSR：`handlebars` crate 渲染现有 `.hbs` 主题，热发布管线不变**
- 理由：保住客户已热发布的主题资产与硬件级安全消毒语义；静态资源仍由 Nginx 挂载。

**8. schema 引导：收敛到目标态，幂等**
- 理由：真实库由「init DDL + 002~014 迁移 + FAQ DDL + 三种子」四步产生，不能只回放 `.sql`。用「四步幂等 + 版本 latch」收敛，对空库与存量库等价；P0 对现网快照演练。

**9. 热发布：前端静态产物走现行链路不动；`system deploy` 改滚动/蓝绿**
- 理由：前端三端静态热发布天然多实例一致；服务端代码热更在分布式下必然从「单节点写卷重启」改为「构建→滚动/蓝绿」，否则多实例失效。

## Risks / Trade-offs

- [加密三语言不一致 → 密文/票据/验签全线失效] → P0 三方 round-trip 硬 gate，不过不开工。
- [迁移器漏 init DDL/FAQ DDL → 新库缺 `embedding`/`tsv` 列] → 四步幂等收敛 + 现网快照演练。
- [SSR 输出漂移 → SEO/视觉回退] → `handlebars` 逐字渲染 + 关键字段抽检。
- [迁移拖成永久双后端] → 每里程碑有明确下线退出条件。
- [Socket.IO→WS 断座席实时] → P3 短窗口双写并列过渡。
- [旧进程内 runner 与新 worker 抢 `async_jobs`] → 切流 gate 单侧消费。

## Migration Plan

- **P0 脚手架 + 硬 gate**：Cargo 工作区、PG/Redis 连接、`/healthz`+`/api/health` 兼容、CI；迁移器 + 加密三方奇偶 gate。
- **P1 公开热路径（Python 内部一跳）**：Rust 接管 SSE 对话/`/chat` SSR/FAQ 公开与门户 SSR/线索采集/RAG 检索；AI 决策仍内调 Python；Nginx 只把公开前缀切到 Rust。回滚：Nginx 前缀切回旧 api 即可。
- **P2 AI 运行时移植**：LLM 网关/RAG/人设话术/线索清洗/FAQ 管线迁入 Rust，下线 FastAPI。回滚：Nginx 指回 ai-engine 对应前缀（迁移期双栈并存）。
- **P3 管理台 CRUD + 实时 + 热发布收敛**：迁移 24 控制器、WS 扇出、任务队列 worker、热发布重设计，下线 NestJS。每域分批切换，Console/CLI 零改动回归。

## Open Questions

- `sqlx` 是否启用 offline `.sqlx` 缓存以支持 CI 无库编译（不影响 spec/任务拆分）。
- Nginx 灰度精确路由表与首批切换的控制器域清单（P2/P3 落地时按域增量确定）。
- `system deploy` 滚动/蓝绿在当前 Docker Compose 部署下的具体承载机制（P3 部署侧定夺）。