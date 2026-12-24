# Rust 后端收敛与水平扩展设计

> 日期：2026-12-24
> 状态：待批准
> 关联请求：将现有架构从前端 + NestJS(Node) + FastAPI(Python) 收敛为「前端 + 单门 Rust 后端」，天然支持分布式高并发；数据库（PostgreSQL 16 + pgvector）与 Redis 不变。
> 分支：`feat/rust-backend-migration`
> 迁移策略：绞杀者式（Strangler），公开热路径先行。方案 A / B 已在前置讨论中对比，本设计按选定的 **B** 展开。

---

## 意图与为什么

当前系统有三块后端在跑：**NestJS**(`apps/api`)、**FastAPI**(`apps/ai-engine`)、**Nginx**(`infra/nginx`)。访客对话的热路径是：挂件 → Nginx → NestJS →（内部 HTTP 双跳）→ FastAPI → 外部 LLM，一次流式回复在 NestJS 与 FastAPI 各占一条长连接。

本次改动的驱动力不是抢救某个眼前瓶颈，而是两个长期目标：

1. **一门后端语言**：把 Node(TS) 与 Python 两套运行时、两套依赖、两套部署、两套错误模型，收敛为一个 Rust 二进制，减少认知/运维/CI 成本。
2. **天然可水平扩展**：让「加机器就能扩容」成为默认能力，而不是每次都要专门改造。

换 Rust 不改变一个物理事实：系统的耗时大头是外部 LLM 调用。Rust 的收益在于**便宜地扛住大量并发 SSE/长连接**、**更低的 CPU/内存开销**，以及单一静态二进制带来的部署简洁性。

---

## 目标 / 非目标 / 反目标

### 目标

- 终态后端为一个 Rust 服务（含可选 worker 模式），完全下线 NestJS 与 FastAPI。
- C 端热路径（SSE 对话、独立对话页、FAQ 公开读取、线索采集、RAG）**最先切到 Rust**，先拿到「对外的后端只剩 Rust」与并发长连接红利。
- 服务无状态化：每轮上下文从 PG 重取；会话接力票据、限流、锁继续走 Redis；异步任务走持久化队列。任一实例可被无差别扩容。
- 后台实时从 Socket.IO 收敛为原生 WebSocket（Redis Pub/Sub 做多实例扇出）。

### 非目标（明确不做）

- **不改数据库。** PG 16 + pgvector 的 schema、迁移脚本、种子数据全部原样复用。
- **不改公共 API 契约与 URL。** 三个前端、`omnidesk` CLI、外部 Webhook、独立域名行为均不改变。迁移期内 Nginx 按路径灰度把 `/api` 请求路由到 Rust，对外语义不变。
- **不引入新数据存储/消息中间件。** 任务队列用现有 `async_jobs` 表 + `FOR UPDATE SKIP LOCKED`；扇出用现有 Redis Pub/Sub。
- **不做本地模型推理 / 不换 LLM 供应商网关。** AI 运行时继续是「外部 HTTP + SQL」。

### 反目标（做成这样就算失败）

- 破坏对外契约：CLI、三端前端、公开 URL、数据结构任一不兼容。
- 破坏现有安全护栏：AES-256-GCM / JWT / HMAC 验签跨语言字节级不一致；SSRF 防护、Magic Bytes 校验、SVG 禁令、路径穿越防护回退。
- 破坏数据库既有迁移链（与已上线环境不兼容）。
- 迁移无限期拖成「双后端永久并存」，最终关不掉 Node/Python。
- 一次到位式重写（Big-bang）——本设计以里程碑可验证、可回滚为硬约束。

---

## 约束

- 技术栈：Rust（稳定版）+ `tokio`；不追求 `no_std`，不引入 unsafe 之外的复杂度。
- 数据库/Redis 连接语义、多租户隔离（`tenant_id` + `DEFAULT_TENANT_ID`）与现有实现一致。
- **加密互操作是正确性红线**：与现有 Node `crypto.service.ts`、Python `crypto_utils.py` 保持字节级一致（见「已定决策」第 5 条）。
- 后端保持 `apps/`、`packages/` 现有 TypeScript 工程不动，直到对应里程碑完成切换后再删除；迁移期新增独立 Cargo 工作区，与 npm workspaces 并存。
- **边缘层 Nginx（`infra/nginx`）保持现状、不做任何替换、不收敛进 Rust**；仅在其配置中新增 `RUST_UPSTREAM` 灰度分流前置（属配置新增，非组件替换）。TLS 终止维持由宿主外层 Nginx/Caddy 承担，不在本设计范围内。Nginx 同时是灰度切流的唯一结算点（seam）。

---

## 现状（关键事实，均在代码核实）

1. **C 端对话已是 SSE 且无状态**：`widget.controller.ts` `chatStream` 直接输出 `text/event-stream`；每轮 `prepareChatSession` 从 PG 重取站点配置、历史、流程、策略、话术与轮次，不依赖进程内会话。
2. **AI 运行时全是外部 HTTP + SQL**：`gateway.py` 用 `httpx` 调 OpenAI 兼容 / DeepSeek / Claude / Embedding；RAG 是 pgvector 余弦 + 全文检索；`normalize_embedding_1536` 为纯数学。⇒ 无本地 ML 需移植，但 `main.py` 内含一整套精细的人设/话术/留电话术状态机（`_build_persona_system_prompt`、`_build_deterministic_reply`、`_strip_frontstage_jargon`、`scrub_pii`）——这不是一个 `reqwest` 调用能覆盖的。
3. **后台实时面很小**：Socket.IO 仅 `InboxPage`、`LeadsPage` 两处使用，且**实际只消费 `conversation:updated` 与 `lead:captured`**（`job:updated` 服务端有发，但页面走 `/api/jobs` 轮询；`message:new`/`conversation:join` 前端未用）。
4. **会话接力票据与验签的真实机制**（README 描述不精确，以代码为准）：一次性接力票据是 `od:chat_ticket:{token}` 的 Redis 短 TTL（`SET EX` + `GET` + `DEL`，非 `GETDEL`）；`syncToken` 与 handoff 鉴权是**无状态 HMAC-SHA256**（`syncSecret` 由 `JWT_SECRET`/`SESSION_SECRET`/`ENCRYPTION_KEY` 派生），不落 Redis。
5. **进程内异步任务**：`common/jobs.service.ts` 用 `setImmediate` 在 api 实例内跑重建/质检/FAQ 挖掘，重启即丢；`async_jobs` 状态仅有 `queued/running/succeeded/failed`，无「重试」状态。
6. **schema 的真相**：`db/schema.ts`（drizzle）仅约 14 张基础表，且**缺 `embedding vector(1536)`/`tsv` 等列**，已陈旧。真实 schema 由**三套机制**共同产出：
   - `infra/postgres/init/01-extensions-and-schema.sql`：Docker 首次挂卷才执行的 initdb 脚本，建 `pgcrypto`/`vector`/`pg_trgm` 扩展与基础表（含 `knowledge_chunks.embedding`、`faq_documents.embedding`、`tsv` 与 HNSW/GIN 索引）；
   - `db/migrations/002_*.sql` ~ `014_*.sql`（**无 001**）：带 `schema_migrations` 版本链，多为在 init 表上的 `ALTER ... ADD COLUMN`；
   - `db/faq-migrations.ts`：**无版本**、幂等的 `CREATE TABLE IF NOT EXISTS`，建 FAQ 四表并重复声明 `embedding`/`tsv`。
   - 另有三条种子路径：`ensureDefaultAdminAndRoutes`、`seed.ts`、`seedFaqDefaults`。
7. **AI 引擎端点清单**（来自 `infra/ai-client.service.ts`，迁移期需逐一对齐）：`/health`、`/v1/chat/respond`、`/v1/chat/stream`、`/v1/rag/search`、`/v1/embeddings`、`/v1/documents/{parse,chunk}`、`/v1/runtime/{cache/invalidate,test-provider,fetch-models,test-embedding}`、`/v1/copilot/suggest`、`/v1/analyze/conversation`、`/v1/faq/{generate-from-source,mine-from-conversations,analyze}`、`/v1/leads/clean`、`/v1/prompts/test`。
8. **NestJS 业务面**：24 个控制器（`app.module.ts`）＋ 自研幂等迁移器 ＋ 种子 ＋ `packages/faq-engine`（Handlebars）＋ `lib/`（Markdown/TOC/Origin 校验）＋ CLI 设备令牌/热发布子系统。
9. **FAQ 门户与独立对话页不是静态产物**：`faq-portal-render.service.ts` / `chat-page.service.ts` 是**服务端渲染**数据驱动 HTML——编译 `data/releases/faq-portal/{theme}/current/*.hbs`（CLI 热发布产出）渲染主题，独立页 `/chat/:siteKey` 由 `chat-page.service.ts` 内联 SSR，并从发布挂载提供 `/widget/chat-page.js/.css`。

---

## 方案（Approaches）

| 方案 | 说明 | 取舍 | 结论 |
|---|---|---|---|
| **A. 一次到位全量重写（Big-bang）** | 新建 Rust 服务一次性重写全部，一次切流量下线 Node/Python | 终态最干净，但工期最长、全程无中间产出、风险集中到最后一次切换 | 否决 |
| **B. 绞杀者式迁移（Strangler）** | Rust 先接管 C 端公开热路径，再吸收 AI 运行时与管理台 CRUD，最后收尾重任务/实时/热发布，逐步下线 | 里程碑可验证可回滚；并发红利最先拿到；最大风险压到最后 | ✅ 选中 |

**P1 内的关键取舍（已与需求方确认）**：P1 **先只替换 NestJS 那一层**，Python ai-engine 保留为「内部一跳」；AI 运行时整块移植（LLM 网关 + RAG + 人设/话术状态机 + 线索清洗 + FAQ 管线）推迟到 P2。理由：让「对外的后端只剩 Rust」与并发长连接红利最快落地，把体积最大、最需加密互操作的 AI 运行时移植与 CRUD 迁移解耦，贴合方案 B「小步可退」。代价：内部 Rust→Python 这一跳要到 P2 才消失。

---

## 目标架构（终态）

```mermaid
flowchart TB
  subgraph Frontend["三端前端（不变）"]
    W["挂件 omnidesk.js / 独立页 chat-page.js（SSE）"]
    C["React 管理台 console（原生 WS）"]
    F["FAQ 门户 faq-portal（SSR，静态资产走 Nginx）"]
    CLI["omnidesk CLI（HTTP，契约不变）"]
  end

  subgraph LB["Nginx 边缘网关（不变，唯一结算点）"]
    GW["多域名分流 / SSE 零缓冲 / 静态资源 / 灰度路由"]
  end

  subgraph Rust["Rust 后端（单二进制 + 可选 worker 模式）"]
    HTTP["axum 路由层（原 24 控制器 + AI 运行时全端点）"]
    CHAT["SSE 对话引擎（无状态）"]
    AI["AI 运行时（LLM 网关 / Hybrid RAG / 人设话术状态机 / 线索清洗 / FAQ 管线 / 质检）"]
    WS["原生 WebSocket 后台实时（Redis Pub/Sub 扇出）"]
    Q["持久化任务队列（PG SKIP LOCKED，worker 模式消费）"]
    SSR["handlebars 服务端渲染（FAQ 门户 / 独立对话页，复用现有 .hbs）"]
  end

  subgraph Data["数据与存储基座（不变）"]
    PG[("PostgreSQL 16 + pgvector")]
    RD[("Redis 7")]
    FS[("本地磁盘 data/storage 与 data/releases")]
  end

  W --> GW
  C --> GW
  F --> GW
  CLI --> GW
  GW --> HTTP
  GW --> CHAT
  GW --> SSR
  HTTP --> AI
  CHAT --> AI
  HTTP --> WS
  HTTP --> Q
  HTTP --> PG
  AI --> PG
  AI --> RD
  CHAT --> RD
  Q --> PG
  WS --> RD
  HTTP --> FS
  SSR --> FS
```

关键变化（相对现状，按里程碑达成）：

1. NestJS 与 FastAPI 之间、以及「NestJS → 外部」之间的多跳消失，SSE 在 Rust 内直连 AI 运行时（P2 后）。
2. Socket.IO 换成原生 WebSocket；多实例用 **Redis Pub/Sub** 扇出。
3. 进程内 `setImmediate` job 换成 **PG 持久化队列**（`async_jobs` + `SKIP LOCKED`，多 worker 安全并行领任务）。
4. 每实例无状态，可无差别扩容；接力票据沿用 `od:chat_ticket` Redis 短 TTL，syncToken 沿用无状态 HMAC。

---

## 绞杀者迁移里程碑

> 每个里程碑产出一个可部署、可回滚的中间态；Nginx 按 URL 前缀把请求从旧栈切到 Rust。

- **P0 · 脚手架 + 硬 gate**：Cargo 工作区、复用同一 `DATABASE_URL`/`REDIS_URL`/密钥环境变量、PG 连接池、Redis 客户端（含 Pub/Sub）、tracing、`/healthz` 与 `/api/health` 兼容、CI 编译。
  - **迁移器**：按「收敛到目标态」方式实现——依次幂等执行 `01-extensions-and-schema.sql` → `002~014*.sql`（沿用 `schema_migrations` 版本链）→ FAQ DDL → 三条种子路径，顺序与现有 `main.ts` 启动一致；不假设生产库的建库方式。
  - **加密互操作 gate**：以固定样例对 Node/Python/Rust 三方做 AES-GCM round-trip 与 JWT/HMAC 字节级奇偶校验（见「已定决策」第 5 条），通过才允许推进。
  - 验收：`cargo build --release` 产物可与现网 PG/Redis 互通；对一份现网 schema 快照跑完迁移后结构一致；加密三方互检全绿。

- **P1 · 公开热路径（Python 内部一跳）**：Rust 接管 C 端 HTTP/SSE 连接层——`/widget/chat/stream`（含 `prepareChatSession` 全套逻辑、限流、HMAC 验签、syncToken）、`/chat/:siteKey` SSR、FAQ 公开读取与门户 SSR（`_portal`、`/faq/*`、`sitemap-faq.xml`）、线索采集；AI 决策继续内部 HTTP 调 Python `/v1/chat/stream`（沿用 `X-Internal-Token`）。
  - FAQ 门户与独立页 SSR 用 `handlebars` crate 渲染**现有 `.hbs` 主题文件**，主题热发布管线不变；公开静态资源（js/css/img）仍由 Nginx 挂载提供。
  - 验收：关闭旧 api 实例后，C 端挂件/独立页/FAQ 门户功能与现网对齐；Nginx 已无需再把 C 端前缀指向旧 api。

- **P2 · AI 运行时移植，下线 FastAPI**：把 `main.py`（人设/话术状态机、SSE 流式、确定性兜底）、`gateway.py`（多供应商 chat/embedding、`normalize_embedding_1536`）、`rag_and_docs.py`（Hybrid RAG）、`lead_cleaner.py`、`faq_pipeline.py` 移植进 Rust；`ai_providers.*_enc` 的解密走 P0 已验证的 AES 实现。
  - 验收：`/v1/*` 全端点行为对齐；背后不再有 Python；「一门语言」在 AI 侧达成。

- **P3 · 管理台 CRUD + 实时 + 热发布收敛，下线 NestJS**：
  - 24 个控制器按域分批迁到 Rust（Console 前端**零改动**，同 `/api` 契约）；`omnidesk` CLI 全量回归。
  - 异步任务（`kb_reindex`/`qa_batch`/FAQ 生成挖掘）迁到 PG 队列 + worker；后台实时换原生 WS（Console 2 个页面改 client）。
  - **零停机热发布重设计**：前端三端静态产物（console/widget/faq-portal 的 js/css/img）热发布保持现状（Nginx 静态挂载，天然多实例一致）；`system deploy`（服务端代码）从「单节点写卷 + 重启」改为「构建新二进制 → 编排器滚动/蓝绿重启」（方向见「已定决策」第 7 条）。
  - 下线 `apps/api`；移除旧编排；保留 `packages/faq-engine` 仅作为 `.hbs` 模板资产。

---

## 已定决策（其中 ①–③ 为需求方拍板，其余为本人调用，请一并审阅）

1. **Rust 技术栈**：`axum` + `tokio` + `sqlx`（PG，`PgPool`）+ `reqwest` + `serde`/`serde_json` + `handlebars`（服务端模板，渲染现有 `.hbs`）+ `tracing` + `tokio-tungstenite`（原生 WS）+ `redis`/`fred`（含 Pub/Sub）。（我的调用）
2. **仓库布局**：新增顶级 `rust/` Cargo 工作区，与 npm workspaces 并存；初始二进制 crate `omnidesk-server`（默认 `serve`，`--mode worker` 进入队列消费模式），后续可拆 lib crate（`omni-db`/`omni-runtime`/`omni-ai`/`omni-ssr`）。（我的调用）
3. **灰度结算点**：Nginx 增加基于 URL 前缀的 `RUST_UPSTREAM` 分流；公开域（`/chat`、`/faq`、`/_portal`）P1 切，`/api` 下按控制器域分批在 P2/P3 切，CLI 与 Console 全程不感知。（我的调用）
4. **任务队列（不动 DB、无新中间件）**：沿用 `async_jobs` 表；因现无「重试」状态，新增一个租约/领取列（如 `claimed_by`/`lease_until`），用 `FOR UPDATE SKIP LOCKED` 领取，多 worker 并行安全，崩溃按租期自动重领；**切换期禁止旧进程内 runner 与新 worker 同时消费**（由 Nginx 切流或特性开关 gate）。（我的调用）
5. **加密与验签互操作（正确性红线，字节级）**：
   - AES-256-GCM：密钥 = `sha256(APP_MASTER_KEY as utf8)`，12 字节随机 IV，密文格式 `v1:{iv_b64}:{tag_b64}:{data_b64}`；**仅当 `v1:` 前缀才解密，否则原样返回**（与 `crypto.service.decrypt` 一致）。
   - **`sites.hmac_secret_enc` 与 `connectors.auth_config_enc` 是明文/原始串，绝不解密**（代码内 `createHmac('sha256', String(site.hmac_secret_enc))` 直接作密钥使用）；仅 `ai_providers.api_key_enc`/`extra_headers_enc` 走 AES。
   - JWT：HS256，`jsonwebtoken`，claims/过期语义与 `verifyJwt` 对齐。
   - `syncToken`/handoff 鉴权：无状态 `HMAC-SHA256`，`syncSecret` 派生来源与输入串、hex/base64 编码逐字段对齐。
   - P0 的 round-trip 测试为硬 gate，不过不开工。（我的调用）
6. **后台实时协议**：原生 WebSocket，endpoint `/ws`；`InboxPage`/`LeadsPage` 由 `socket.io-client` 改为约 40 行原生 WS client；事件名与 payload 保持 `conversation:updated`/`lead:captured` 不变；多实例经 Redis Pub/Sub 扇出到本地连接；鉴权沿用 JWT。（我的调用）
7. **零停机热发布的分野**：前端三类静态资产（js/css/img）热发布走现有「构建→归档→Nginx 静态挂载」链路，**不收敛进 Rust**；SSR 的 `.hbs` 主题仍由现有管线产出到 `data/releases`，Rust 只读渲染；`system deploy`（Rust 二进制自身）方向改为滚动/蓝绿重启（迁移期保留旧语义并列，最终承载环境留待 P3 部署侧定夺）。（我的调用）
8. **服务端渲染**：`handlebars` crate（非 minijinja）以保持对现有 `.hbs` 主题的**逐字兼容**（变量/循环/条件 1:1）；`faq-portal-render.service.ts` 与独立页 SSR 的 HTML 输出与现网做关键字段抽检对齐。（我的调用）
9. **文件上传/存储**：Rust `multer` crate 或 axum multipart；保留 Magic Bytes 真图校验、禁 SVG、`nosniff`、路径穿越防护；存储仍走本地 `STORAGE_DIR`（沿用既有「本地磁盘存储」决策）。（我的调用）
10. **安全护栏**：SSRF 防护（禁 `169.254.169.254`/`metadata.google.internal`/私网 IP，`ALLOW_PRIVATE_AI_ENDPOINTS` 语义一致）在 Rust 重实现；`lib/` 的 Markdown/TOC 消毒、Origin 校验、富文本转义保持一致行为。（我的调用）

> 已确认的①：采用方案 B（绞杀者）。②：后端语言 Rust、DB/Redis 不变。③：P1 先替换 NestJS 层、Python ai-engine 保留为内部一跳。

---

## 关键风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| 加密/验签三语言字节级不一致 | 已存密文、票据、访客验签全部失效，线上事故 | P0 硬 gate：固定样例三方 round-trip + 对齐测试；不过不开工 |
| 迁移器漏掉 init SQL / FAQ DDL | 新库缺 `embedding`/`tsv` 列与 FAQ 表 | 迁移器「收敛到目标态」按 4 步顺序幂等执行；对现网快照演练 |
| FAQ/独立页 SSR 输出漂移 | SEO/视觉回退 | 用 `handlebars` 逐字渲染现有 `.hbs`；P1 现网 vs Rust 关键字段抽检 |
| 重写拖成永久双后端 | 目标落空 | P1/P2/P3 各有明确「下线旧组件」退出条件；每阶段 review 是否仍在收敛 |
| 热发布语义变化导致线上失联 | 运维事故 | P3 前保留旧语义并列；滚动/蓝绿上线前单实例灰度 |
| Socket.IO 换 WS 断后台实时 | 坐席漏接 | P3 短窗口双写（旧 Socket.IO 与新 WS 并列）过渡 |
| 旧进程内 job runner 与新 worker 抢任务 | 任务重复/丢失 | 领取加租约列；切换期 gate 单侧消费 |

---

## 改动清单（落地范围概览；细节留实施者按里程碑展开）

- **新增**：`rust/` Cargo 工作区（`omnidesk-server` + 未来 lib crates）；Rust 迁移器；CI 编译 job。
- **修改**：`infra/nginx/default.conf.template`（`RUST_UPSTREAM` 灰度分流）；`docker-compose.prod.yml`（P1 增 rust 服务，P2/P3 依次移除 ai-engine/api）；`apps/console`（仅 P3 的 2 个页面 WS client）；`README.md` 与 `skills/omnidesk-admin/SKILL.md`（架构图与运维说明，终态）。
- **不变（迁移期冻结）**：`apps/api`、`apps/ai-engine` 业务代码；`db` 迁移与 schema；三端前端公开契约；CLI 契约；数据库与 Redis。

---

## 验证方式

- **P0**：CI 编译通过；加密三方 round-trip + JWT/HMAC 对齐全绿；迁移器对现网 schema 快照跑完结构一致。
- **P1**：关闭旧 api 实例后，C 端挂件/独立页/FAQ 门户全流程跑通；SSE 事件序列与现网一致；1k 并发 SSE 长连接下单机资源明显优于旧栈。
- **P2**：`/v1/*` 全端点行为对齐，下线 ai-engine 后无回归；`ai_providers.*_enc` 解密正确。
- **P3**：`omnidesk` CLI 全命令 + Console 全页面回归；有状态（承接中任务/在途会话）在滚动升级期间零丢失；节点 1→N 后广播/队列/限流无跨实例错乱；旧 api/ai-engine 从编排移除且 `docker compose config` 无残留。
- **回归红线（贯穿全程）**：旧栈 `npm run typecheck`/`build` 仍绿；对外 URL 与 JSON 结构不回退。

---

## 留给实施者

- 各里程碑的具体任务拆分与实施顺序（进入 `writing-plans` 阶段产出正式计划）。
- Rust 侧模块边界与 crate 命名（`omni-db`/`omni-runtime`/`omni-ai`/`omni-ssr`）。
- `sqlx` 与既有动态 SQL（drizzle 语义 + 自研幂等迁移）的映射；是否引入 `sqlx offline`（`.sqlx`）以便 CI 无 DB 编译。
- Nginx 灰度路由精确表与首批切换的控制器域/前缀清单。
- Console 原生 WS client 封装；`async_jobs` 租约列的具体 schema 增量（属「不改库」例外，仅加领取列，不迁数据）。
- `system deploy` 滚动/蓝绿在当前 Docker Compose 部署下的具体落地（P3）。
- 压测基线与目标 SLI（SSE 并发、P95 延迟、单实例内存上限）。