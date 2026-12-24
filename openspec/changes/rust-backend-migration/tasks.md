# Tasks

## 1. P0 — Rust 脚手架与硬 gate

- [x] 1.1 创建 `rust/` Cargo 工作区（workspace `Cargo.toml`）与 `omnidesk-server` 二进制 crate，实现 `--mode serve|worker` 参数骨架；验证 `cargo build`/`cargo run -- --mode serve` 可启动
- [x] 1.2 接入与现网一致的 env（`DATABASE_URL`/`REDIS_URL`/`APP_MASTER_KEY`/`JWT_SECRET`/`INTERNAL_API_TOKEN`/`STORAGE_DIR` 等），支持读取根 `.env`；验证缺失弱密钥在 `NODE_ENV=production` 时按现状拒绝启动
- [x] 1.3 建立 `sqlx` PG 连接池与 Redis 客户端（含 Pub/Sub）；实现 `/healthz` 与 `/api/health`，返回依赖状态字段与旧版 `/api/health` 一致；验证 `curl /api/health` 输出字段与现网对齐
- [x] 1.4 接入 `tracing` 结构化日志与统一错误体；验证请求带 request-id 与分级日志
- [x] 1.5 实现迁移器「四步幂等收敛」（`01-extensions-and-schema.sql` → `002~014` 版本化迁移链 → FAQ DDL → `ensureDefaultAdminAndRoutes`/`seed`/`seedFaqDefaults`）；验证对空库运行后 `information_schema` 表/列与现网一致（含 `embedding`/`tsv` 列与 HNSW/GIN 索引）
- [x] 1.6 迁移器对现网 schema 快照运行，验证结构一致且 `schema_migrations` 历史版本未被重放/破坏
- [x] 1.7 加密互操作 gate：固定样例做 Node/Python/Rust 三方 AES-256-GCM round-trip、JWT(HS256) 互验、HMAC `syncToken` 对齐测试；验证三方结果逐字节一致（此时禁写任何业务逻辑）
- [x] 1.8 在 CI 增加 `cargo build --release` 与 `cargo test`；验证 CI 全绿

## 2. P1 — 公开热路径（Rust 替换 NestJS 层，Python 内部一跳）

- [x] 2.1 复刻 `prepareChatSession`：站点配置、历史、procedures、policy、promptProfile、轮次、限流、HMAC 验签全部按现网逻辑实现；验证对同一输入产物与 Node `WidgetController` 输出一致
- [x] 2.2 实现 SSE 端点 `/api/v1/widget/chat/stream`：`meta`/`delta`/`done` 事件序、`X-Accel-Buffering: no`、`human_active` 短路；验证 `curl -N` 看到逐字流式输出与正确事件序
- [x] 2.3 实现内部 HTTP 调 Python `/v1/chat/stream`（`X-Internal-Token`）并流式透传 + 不可达时 `generateReply` 兜底；验证关闭线上 ai-engine 时仍返回降级兜底
- [x] 2.4 复刻跨端接力票据（`od:chat_ticket:*` 短 TTL + `GET`+`DEL` 消费）与无状态 `syncToken` 签发/校验；验证票据二次消费被拒、syncToken 篡改被拒
- [x] 2.5 实现公开线索采集端点，内部转 Python `/v1/leads/clean`；验证留电入库且 `internal_note` 不下发
- [x] 2.6 实现公开 RAG 检索（转 Python `/v1/rag/search`），验证站点隔离与 top-K 排序与现网一致
- [x] 2.7 实现 FAQ 公开读取与门户 SSR（`handlebars` 渲染现有 `.hbs` 主题）及 `/_portal`/`/faq`/`/sitemap-faq.xml` 路由；验证与 Node 现网输出的关键字段（TOC/JSON-LD/answerHtml）抽检一致
- [x] 2.8 实现 `/chat/:siteKey` 独立对话页 SSR；验证三种打开模式与参数透传与现网一致
- [x] 2.9 在 `infra/nginx/default.conf.template` 新增 `RUST_UPSTREAM`，将公开前缀切到 Rust；验证切回 `API_UPSTREAM` 可无感回滚
- [x] 2.10 关闭旧 api 实例做 C 端全流程回归，并跑 1k 并发 SSE 长连接压测；验证功能等价且单机资源（内存/CPU）优于旧栈

## 3. P2 — AI 运行时移植（下线 FastAPI）

- [x] 3.1 移植多供应商 LLM 网关：chat/stream/embedding + 场景路由 + `ai_providers.*_enc` 解密（复用 P0 AES）；验证主备降级与模型标识返回与 Python 一致
- [x] 3.2 移植 `normalize_embedding_1536` 与 Hybrid RAG（pgvector 余弦 + 全文 + FAQ，站点隔离）；验证检索结果与 Python `hybrid_search_chunks` 对齐
- [x] 3.3 移植人设/话术状态机：system prompt 构建、`chatMode` 三态、留电卡片时机、术语清洗、确定性兜底；验证典型对话 JSON 与 Python `_finalize_chat_payload` 对齐
- [ ] 3.4 移植线索清洗、FAQ 生成/挖掘、会话质检管线；验证关键字段与 Python 一致
- [ ] 3.5 全量 `/v1/*` 端点行为对齐（behavior parity），Nginx 将 AI 前缀切到 Rust 并下线 ai-engine；验证切回可回滚

## 4. P3 — 管理台 + 实时 + 热发布收敛（下线 NestJS）

- [ ] 4.1 移植鉴权：JWT(HS256) + CLI 设备令牌（`OMD-XXXXXX` 短码配对）+ 权限域 + 吊销；验证未授权 401、越权被拒、吊销即失效
- [ ] 4.2 管理台 24 控制器按域分批迁移（sites/auth/users/dashboard/knowledge/faq/prompts/keywords/leads/ai-providers/audit/analytics/cli/releases/system/jobs）；每批用 `omnidesk` CLI 与 Console 单页回归验证
- [ ] 4.3 后台实时：原生 WS `/ws` + Redis Pub/Sub 扇出 `conversation:updated`/`lead:captured`；`InboxPage`/`LeadsPage` 由 `socket.io-client` 改为原生 WS client；验证双实例下跨实例事件可达
- [ ] 4.4 持久化任务队列：`async_jobs` + `FOR UPDATE SKIP LOCKED` worker + 「running 超时无心跳→重回 queued」清扫器 + 进度上报；验证 worker 崩溃后任务被重领且不重复
- [ ] 4.5 热发布：验证前端三端静态热发布链路多实例一致 + `system deploy` 滚动/蓝绿 + 秒级回滚；验证升级期间在途会话/任务无丢失
- [ ] 4.6 `omnidesk` CLI 全命令回归 + Console 全页面回归；验证无需改 CLI/前端即可全量通过
- [ ] 4.7 从编排移除 api/ai-engine，清理 npm workspace 与脚本；验证 `docker compose config` 无残留、生产仅剩 Rust + Nginx + PG + Redis

## 5. 集成验收（滚动红线）

- [ ] 5.1 节点 1→N 扩容压测：验证广播/队列/限流/一次性票据跨实例无错乱、无重复消费
- [ ] 5.2 对外 URL 与 JSON 结构回归：对比旧栈快照，验证三端公开契约与 CLI 输出零回退
- [ ] 5.3 迁移期旧栈 `npm run typecheck`/`build` 保持通过；最终下线后核对文档（`README.md`、`skills/omnidesk-admin/SKILL.md`）不含旧栈残留