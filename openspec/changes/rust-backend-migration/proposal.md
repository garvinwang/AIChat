# Proposal

## Why

当前后端横跨 Node（NestJS `apps/api`）与 Python（FastAPI `apps/ai-engine`）两套运行时：两套依赖、两套部署、两套错误模型；且 `api` 为单实例——Socket.IO 网关是进程内内存态、异步任务用 `setImmediate` 跑在进程内、重启即丢，无法「加机器就扩容」。本次将后端收敛为一个 Rust 服务，在不改数据库（PostgreSQL 16 + pgvector）、Redis、本地存储与对外契约的前提下，把「一门后端语言 + 天然可水平扩展」落地，压降长期维护与扩容成本。

## What Changes

- 新增 Rust 后端（`axum`/`tokio`/`sqlx`/`reqwest`/`handlebars`/`tracing`/WebSocket），含可选 worker 模式，落于独立 `rust/` Cargo 工作区。
- 绞杀者式迁移 P0–P3，公开热路径先行；边缘层 Nginx（`infra/nginx`）**保持不变**，仅新增 `RUST_UPSTREAM` 灰度分流前置，作为切流结算点。
- 数据库（PG 16 + pgvector）、Redis、本地磁盘存储**均不改变**；三端前端与 `omnidesk` CLI 的对外契约与 URL **不改变**。
- P1：Rust 接管 C 端公开热路径（SSE 对话、`/chat` 独立页 SSR、FAQ 公开读取与门户 SSR、线索采集、RAG），AI 决策短期内仍内部调 Python；P2：AI 运行时（LLM 网关 / Hybrid RAG / 人设话术 / 线索清洗 / FAQ 管线）整块迁入 Rust，下线 FastAPI；P3：管理台 CRUD + 后台实时 + 持久化任务队列 + 零停机发布收敛，下线 NestJS。
- 后台实时由 Socket.IO 收敛为原生 WebSocket（Redis Pub/Sub 扇出）。**BREAKING（内部）**：`/socket.io` 迁移为 `/ws`，受累仅 `console` 两个页面。
- 进程内异步任务收敛为 PG 持久化队列（`async_jobs` + `SKIP LOCKED`，复用现有列，不加列）。**BREAKING（内部）**：`system deploy`（服务端代码热更）从「单节点写卷重启」改为「滚动/蓝绿重启」。
- 新增**横向可扩展**这一新的运行时能力（当前系统不具备）。

## Capabilities

### New Capabilities

- `visitor-chat`: 访客端 AI 客服会话——SSE 流式对话、独立对话页、会话准备/转人工、跨端接力票据。
- `ai-runtime`: AI 运行时——多供应商 LLM 网关、Hybrid RAG、双模式人设/留电话术状态机、线索清洗、FAQ 生成与质检、确定性兜底。
- `faq-portal`: 多站点 FAQ 门户——公开读取、Handlebars 服务端渲染、自定义域名分发、SEO。
- `admin-console`: 管理台与 CLI 后端——鉴权、站点/知识库/FAQ/提示词/线索/分析/发布接口、后台实时。
- `backend-platform`: 后端运行时与运维基座——无状态水平扩展、持久化任务队列、零停机发布、schema 引导与迁移、加密互操作。

### Modified Capabilities

（无——仓库当前无既有 specs，全部为新增能力。）

## Impact

- **代码/结构**：新增 `rust/` Cargo 工作区；`infra/nginx/default.conf.template`、`docker-compose.prod.yml` 增量修改；`apps/console`（仅 P3 两个页面换 WS client）；最终移除 `apps/api`、`apps/ai-engine` 的运行时（保留 `packages/faq-engine` 的 `.hbs` 模板资产）。
- **API**：对外 `/api`、`/chat`、`/faq`、`/_portal`、`/widget` 契约与 URL 不变；`/socket.io` → `/ws`（内部）；CLI 契约不变。
- **依赖/运行**：新增 Rust 工具链与 CI 编译 job；移除 Node/Python 生产部署（迁移完成后）。
- **数据/鉴权**：AES-256-GCM、JWT(HS256)、HMAC 验签必须在 Rust 中与 Node/Python 字节级互通（正确性红线）；`hmac_secret_enc`/`auth_config_enc` 保持明文、仅 `ai_providers.*_enc` 走 AES。
- **文档**：`README.md` 架构图与运维说明、`skills/omnidesk-admin/SKILL.md`（终态）。