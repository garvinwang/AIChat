# omnidesk-server (Rust backend)

P0 scaffold of the Rust backend for the strangler migration described in
`docs/superpowers/specs/2026-12-24-rust-backend-migration-design.md` and
`openspec/changes/rust-backend-migration/`.

## Commands

Run from the repo root:

```bash
# HTTP server (runs the idempotent DB bootstrap on startup, like apps/api main.ts)
cargo run --manifest-path rust/Cargo.toml -- --mode serve

# Durable async_jobs worker (FOR UPDATE SKIP LOCKED + heartbeat/stale sweep)
cargo run --manifest-path rust/Cargo.toml -- --mode worker

# Run the four-step DB convergence and exit
cargo run --manifest-path rust/Cargo.toml -- --mode migrate

# Tests
cargo test --manifest-path rust/Cargo.toml

# Cross-language crypto interop gate (Node <-> Python <-> Rust)
bash rust/scripts/crypto_interop_gate.sh

# Parity check for prepareChatSession vs the Node WidgetController (needs cloned DBs)
python3 rust/scripts/parity_prepare_session_check.py
```

## Endpoints (P0)

- `GET /healthz`
- `GET /api/health` — same JSON shape as the legacy NestJS `/api/health`

## Database bootstrap

`--mode serve` / `--mode migrate` run `migrate::run_migrate`, a four-step
idempotent convergence (identical schema to the existing production DB):

1. `infra/postgres/init/01-extensions-and-schema.sql`
2. `apps/api/src/db/migrations/002..014` latched by `schema_migrations`
3. FAQ DDL (port of `ensureFaqSchema`)
4. default admin / scene routes / built-in prompts (+ when `SEED_DEMO_DATA=true`:
   `runSeed` + `seedFaqDefaults`, ported 1:1 in `migrate/demo.rs`)

`SEED_DEMO_DATA=true` runs the demo seed before creating the default tenant so
the demo dataset (`sites/visitors/conversations/knowledge/faq/...`) actually
lands on a fresh database.

## Crypto interop

`crypto.rs` is byte-compatible with `apps/api/src/common/crypto.service.ts` and
`apps/ai-engine/app/crypto_utils.py`: AES-256-GCM `v1:...` (key =
sha256(APP_MASTER_KEY)), JWT HS256, HMAC-SHA256 `syncToken` / handoff auth, and
scrypt password hashes.

## P1 widget chat stream

- `POST /api/v1/widget/chat/stream` — SSE (`meta` → optional `status` → `delta`* → `done`),
  calls the Python AI engine's `/v1/chat/stream` (streamed passthrough) and falls back to
  `/v1/chat/respond` + `api-fallback` when unreachable.
- E2E test: `python3 rust/scripts/test_widget_stream.py` (needs docker PG/Redis + `omnidesk_demo_rust` template DB).

## P1 handoff ticket + message sync (task 2.4)

- `POST /api/v1/widget/handoff-ticket` — one-time ticket stored at Redis `od:chat_ticket:{token}` (EX 60)
- `GET /api/v1/widget/conversations/:id/messages` — stateless HMAC `syncToken` verification + incremental messages
- E2E test: `python3 rust/scripts/test_handoff_sync.py`

## P1 lead capture (task 2.5)

- `POST /api/v1/widget/lead` — public lead capture (captureChannel 6 types, dedup merge, confirm message)
- Background AI cleaning: `POST {AI_ENGINE_URL}/v1/leads/clean` with local fallback (`api-local-fallback`)
- E2E test: `python3 rust/scripts/test_widget_lead.py`

## P1 knowledge search (task 2.6)

- `POST /api/v1/knowledge/search` (requires `read` scope) — delegates to Python `/v1/rag/search`,
  SQL fallback (`postgres-fallback`) mirrors Node (site isolation, topK, audience, scores)
- Auth guard port: `auth.rs` (admin JWT bearer/cookie, CLI device token + scopes, dev bypass)
- E2E test: `python3 rust/scripts/test_knowledge_search.py`

## P1 FAQ portal SSR (task 2.7)

- `GET /faq*`, `/_portal*`, `/sitemap-faq.xml` — Handlebars SSR of existing `.hbs` themes
  (`handlebars` crate, JS-compatible escaping & helpers; `faq_markdown.rs` for answerHtml/TOC)
- `GET /api/v1/public/faqs`, `POST /api/v1/public/faqs/:slug/feedback`,
  `GET /api/v1/public/{faq-domain,custom-domain}/allow-tls`
- E2E + Node HTML parity: `python3 rust/scripts/test_faq_portal.py` (requires template DB `omnidesk_demo_rust`)

## P1 standalone chat page SSR (task 2.8)

- `GET /chat/:siteKey` (+ `/_portal*` chat-domain host branch) — SSR standalone chat page
  with `window.__OMNIDESK_CHAT_BOOT__` payload, ticket consumption, handoff user/conversation,
  disabled/paused pages, platform-path redirect rules
- E2E + Node parity: `python3 rust/scripts/test_chat_page.py`

## P1 Nginx gray routing (task 2.9)

- `infra/nginx/default.conf.template` proxies public prefixes (`/chat/`, `/faq`, `/faq/`,
  `/sitemap-faq.xml`, `@faq_portal`, `/api/v1/widget/`, `/api/v1/public/`) to `${RUST_UPSTREAM}`;
  admin `/api/`, `/socket.io/`, knowledge/system deploy remain on `${API_UPSTREAM}`.
- Dev: `RUST_UPSTREAM` defaults to `host.docker.internal:3101` (run Rust with `API_PORT=3101`).
- Prod: `rust-api` service (see `rust/Dockerfile`), default `RUST_UPSTREAM=rust-api:3100`.
- Rollback without touching template/code: set `RUST_UPSTREAM=api:3100` (prod) or
  `RUST_UPSTREAM=host.docker.internal:3100` (dev) and restart gateway.
- E2E: `python3 rust/scripts/test_nginx_gray.py`

## P1 full regression + 1k SSE load test (task 2.10)

- Regression: `bash rust/scripts/run_p1_e2e_all.sh` (session parity, widget stream, handoff/sync,
  widget lead, knowledge search, FAQ portal, chat page, nginx gray routing)
- Load: `python3 rust/scripts/load_test_sse.py --target rust|node --concurrency 1000 --hold 2.5`
  - Result on this machine: Rust 1000/1000 ok, peak RSS 135.7 MB, elapsed 5.22 s;
    Node (apps/api dist) 1000/1000 ok, peak RSS 255.9 MB, elapsed 9.98 s.

## P2 AI gateway (task 3.1)

- `ai_gateway.rs` — port of `apps/ai-engine/app/gateway.py`: tenant/site scene routing
  (30s resolver cache + invalidate), `ai_providers.api_key_enc` / `extra_headers_enc` AES decrypt
  (P0 implementation), OpenAI-compatible / Anthropic / Gemini chat + streaming + embeddings,
  `normalize_embedding_1536`, rerank, provider/embedding probes, fetch-models, daily token budget,
  and `ai_usage_logs` accounting.
- HTTP endpoints: `POST /v1/runtime/cache/invalidate|test-provider|fetch-models|test-embedding`
  and `POST /v1/embeddings` (guarded by `X-Internal-Token`).
- Parity probe: `--mode gateway-probe` (Rust) vs `rust/scripts/parity_ai_gateway.py` (Python).
- E2E: `python3 rust/scripts/test_ai_gateway.py` (outputs, outbound requests, usage logs, HTTP endpoints).

## P2 Hybrid RAG (task 3.2)

- `ai_rag.rs` — port of `rag_and_docs.py` `hybrid_search_chunks` / `find_duplicate_chunk` /
  tokenizer / vector literal + Python-compatible rounding: pgvector cosine Top-20 scoped to
  `embedding_model`, BM25 + pg_trgm Top-60, published FAQ direct retrieval (+ duplicate source
  skip), RRF fusion, site/audience isolation, optional rerank (`+rerank` engine labels).
- `normalize_embedding_1536` parity covered by probe action (`normalize`).
- HTTP endpoint: `POST /v1/rag/search` (`{"query","engine","items"}`).
- E2E: `python3 rust/scripts/test_hybrid_rag.py`

## P2 persona / conversation state machine (task 3.3)

- `ai_chat.rs` — port of the persona & script state machine from `apps/ai-engine/app/main.py`:
  prompt profile / marketing config normalization, lead contact detection (phone, Chinese digits,
  WeChat), `scrub_pii`, frontstage jargon stripping, persona system prompt, deterministic reply
  state machine (lead capture, handoff, billing guardrail, order, objection, KB hit, no-hit),
  lead-card timing, followups, LLM message building and `_finalize_chat_payload`.
- HTTP endpoints: `POST /v1/chat/respond`, `POST /v1/chat/stream` (SSE status/delta/done).
- Probe actions: `scrub_pii`, `strip_jargon`, `detect_lead`, `persona_prompt`, `persona_respond`,
  `persona_stream` (parity with Python main.py).
- E2E: `python3 rust/scripts/test_ai_chat.py`

## P2 lead cleaning, FAQ pipeline, QA & copilot (task 3.4)

- `ai_lead_cleaner.rs` — `lead_cleaner.py` port (deterministic rules + AI structured clean with
  guardrail merge) and `POST /v1/leads/clean`.
- `ai_faq.rs` — `faq_pipeline.py` port (`analyze_for_faq`: topics/keywords/similar FAQ/grounding/
  LLM/deterministic create-update-skip) + `POST /v1/faq/analyze`, `POST /v1/faq/generate-from-source`,
  `POST /v1/faq/mine-from-conversations` (PII scrubbing).
- `ai_tools.rs` — `POST /v1/copilot/suggest`, `POST /v1/analyze/conversation` (AI JSON + deterministic QA).
- `POST /v1/prompts/test` — prompt playground dry-run / LLM / fallback parity.
- E2E: `python3 rust/scripts/test_ai_tools.py` (outputs, LLM requests, usage logs, HTTP endpoints,
  LLM_API_KEY env fallback).

## P2 full /v1/* parity + decoupling ai-engine (task 3.5)

- Added the remaining AI runtime endpoints in Rust: `GET /health`, `POST /internal/reload`,
  `POST /v1/documents/parse` (txt/md/json/csv/html/docx/pdf), `POST /v1/documents/chunk`
  (program/delimiter/fixed_window/none + model semantic chunking).
- Removed the internal Python HTTP hop: widget stream/respond, lead cleaning, knowledge RAG and
  health now call the Rust AI runtime directly (`ai_gateway`, `ai_rag`, `ai_chat`,
  `ai_lead_cleaner`, `ai_faq`, `ai_tools`). `AI_ENGINE_URL` is no longer used by Rust.
- Nginx `/ai-engine/health` now proxies to `${AI_UPSTREAM}` (defaults: dev `host.docker.internal:3101`,
  prod `rust-api:3100`); rollback is config-only by setting `AI_UPSTREAM` to the legacy ai-engine
  upstream. `rust-api` no longer depends on `ai-engine`.
- E2E: `python3 rust/scripts/test_ai_offline_docs.py` (documents parity, health/reload, Nginx AI
  prefix switch, and full `/v1/*` + C-end smoke with `omnidesk-ai-engine` container stopped).

## P3 auth + CLI pairing (task 4.1)

- Ported `apps/api/src/modules/auth.controller.ts`: `POST /api/v1/auth/login`, `POST /api/v1/auth/logout`,
  `GET /api/v1/auth/me`, `PATCH /api/v1/auth/password` with Zod-compatible validation messages,
  Redis login rate limiting (12/5min), scrypt password verification, `auth.login_failed` /
  `auth.login` / `auth.logout` / `auth.change_password` audit rows, HttpOnly/SameSite=Lax session
  cookie (Secure in production, 7-day Max-Age) and password-change session invalidation.
- Ported CLI device pairing/management: `POST /api/v1/cli/pair/start|poll`,
  `GET /api/v1/cli/pair/pending`, `GET /api/v1/cli/pair/:code`,
  `POST /api/v1/cli/pair/:code/approve|reject`, `GET /api/v1/cli/devices`,
  `POST /api/v1/cli/devices/:id/revoke` with `OMD-XXXXXX` short codes, 10-minute expiry,
  one-time AES-encrypted token retrieval, `auth:admin`/`read` scope enforcement, 30-day Redis
  revocation flag plus DB status fallback.
- Shared `audit.rs` (audit_logs writer) and NestJS-compatible error bodies (`error` field on
  built-in BadRequest/Unauthorized/Forbidden/NotFound exceptions; raw Zod flattened bodies).
- E2E: `python3 rust/scripts/test_auth_cli.py` — runs the same 82-step scenario against Node
  controllers and Rust (cloned DBs + separate Redis DBs) and compares responses, cookies, rate
  limits, audit logs, DB snapshots and Redis state.

## P3 admin console controllers (task 4.2)

- Ported the remaining admin console controllers into Rust axum modules:
  - `admin_core.rs`: audit, jobs, analytics (QA/gaps/run-batch), keywords, users.
  - `admin_aiops.rs`: AI policy/procedures/connectors, AI providers/routes/usage, CLI skill-meta/skill-package.
  - `admin_sites.rs`: sites CRUD, platform chat settings, diagnostics, demo init/clear,
    FAQ/chat domains, rotate-secret.
  - `admin_dashboard.rs`: `/api/v1/dashboard/overview` aggregations/health/funnel/trends.
  - `admin_knowledge.rs`: knowledge embedding config/sources/upload/sync/scope/reindex/parse/chunk-preview + prompts CRUD/duplicate/bind/rollback/preview-and-test.
  - `admin_faq.rs`: FAQ candidates generate/mine/review/publish + FAQ docs CRUD/export/settings/revisions/generate.
  - `admin_conversations.rs`: conversations list/detail/messages/takeover/handback/resolve/analyze/copilot + leads CRUD/ingest/parse-preview/clean/export/search.
  - `admin_releases.rs`: releases/themes/export/deploy/rollback + system status/source-export/deploy/rollback.
  - `admin_misc.rs`: widget bootstrap/ping/chat/feedback + brand asset upload.
- Matched NestJS HTTP semantics: POST `/api/**` successes return 201 (except the explicit 200
  `widget/chat/stream`), built-in error bodies include `error`, unknown internal errors render the
  generic Nest `Internal server error` body, Zod `.flatten()` bodies are returned raw.
- `Conversations.resolve` now runs the same background QA analysis + `auto_on_resolve` FAQ evolution
  as NestJS; server startup seeds default release directories like `ReleasesController.onModuleInit`.
- E2E/regression:
  - `python3 rust/scripts/test_admin_e2e.py` — 239 HTTP↔HTTP Node(dist)+Python-engine vs Rust
    comparisons across all admin controllers (CRUD, async jobs, AI pipelines, uploads, releases,
    source export, ZIP skill package, widget misc, demo init/clear).
  - `python3 rust/scripts/test_cli_admin.py` — 115 unchanged `omnidesk` CLI commands against Rust.

## P3 realtime WebSocket + Redis Pub/Sub (task 4.3)

- Added native WebSocket endpoint `GET /ws` (`realtime.rs`): JWT auth via `Authorization: Bearer`,
  `?token=`/`?access_token=`, or `omnidesk_session` cookie (plus dev bypass), heartbeat ping/pong,
  and `conversation:join` room subscription.
- JSON frames mirror Socket.IO event names: `{ "event": "...", "payload": {...} }` for
  `conversation:updated`, `message:new` (only to connections that joined the conversation),
  `lead:captured`, and `job:updated`.
- Every Rust instance publishes envelopes to Redis channel `omnidesk:realtime` and subscribes to fan
  out to local WS clients; `lead:captured` is emitted both on initial upsert and after AI cleaning
  (same payload flags as Nest `LeadsService`).
- Console `InboxPage` / `LeadsPage` now use `apps/console/src/lib/realtime.ts` (native WebSocket,
  auto-reconnect, heartbeat) instead of `socket.io-client`; dependency removed.
- Nginx adds `location = /ws` → `${RUST_UPSTREAM}` (console hosts only, Upgrade headers, 86400s
  read timeout); legacy `/socket.io/` remains for rollback. Vite proxies `/ws`.
- E2E: `python3 rust/scripts/test_realtime_ws.py` — dual Rust instances sharing Redis: auth
  rejection (401), cookie/query/bearer handshake, ping/pong, cross-instance `conversation:updated`,
  joined-only `message:new`, and initial+cleaned `lead:captured` fan-out.


## P3 durable async job queue (task 4.4)

- `--mode worker` now consumes `async_jobs` from PostgreSQL (no in-memory runner in serve mode):
  - claim with `FOR UPDATE SKIP LOCKED` (safe across multiple worker instances)
  - progress updates (`processed_items`/`total_items`/`progress_pct`) refresh `started_at` as lease
    heartbeat; a background heartbeat keeps long jobs alive without schema changes
  - sweeper requeues `running` rows whose last heartbeat is older than `ASYNC_JOB_STALE_SEC`
    (default 120s), then a worker re-claims exactly once
  - job status transitions emit realtime `job:updated` events; success stores `result_json` /
    `finished_at`, failures store `error_message` (1000 chars) / `finished_at`
- Job executors extracted to worker-callable functions for all 4 types: `qa_batch`
  (analytics run-batch), `kb_reindex` (knowledge reindex), `faq_generate`, `faq_mine`.
  HTTP endpoints now only enqueue queued rows and return immediately.
- Tunables: `ASYNC_JOB_STALE_SEC`, `ASYNC_JOB_HEARTBEAT_SEC`, `ASYNC_JOB_SWEEP_SEC`,
  `ASYNC_JOB_POLL_MS`; migration gate `JOB_QUEUE_CONSUMER_ENABLED` (default true; prod compose
  worker sets false by default while legacy api still owns `/api`).
- `docker-compose.prod.yml` adds `rust-worker` (same Rust image, `--mode worker`).
- E2E: `python3 rust/scripts/test_async_worker.py` — enqueue-only serve, SKIP LOCKED row lock,
  heartbeat preventing stale takeover by a second worker, and hard-kill crash → stale requeue →
  single retry with no duplicate candidates.

## P3 zero-downtime hot release (task 4.5)

- Frontend static releases (`console` / `widget` / `faq-portal` themes) keep the
  “build → archive → shared `./data/releases` volume → Nginx static mount” pipeline:
  - `deploy_release_core` / `rollback_release` write the release archive to local storage
    and atomically refresh `current` (assets first, entry files/templates last).
  - `sync_active_web_releases` materializes active releases from `STORAGE_DIR` on startup, and
    serve instances poll active `web_releases` every `RELEASES_SYNC_INTERVAL_SEC` (default 2s)
    so instances with independent release directories converge without restarting.
  - Prod Compose mounts `./data/releases` read-write into `rust-api` (shared with blue/green
    children and the gateway), while the gateway remains read-only.
- `system deploy` for Rust source payloads builds a new server binary and rolls it out:
  - `rust/Cargo.toml` in the uploaded bundle triggers `cargo build --release --bin omnidesk-server`
    (or `OMNIDESK_SYSTEM_BUILD_CMD` / `OMNIDESK_BUILT_BINARY_PATH` build hook; timeout
    `OMNIDESK_SYSTEM_BUILD_TIMEOUT_SEC`).
  - The built binary is installed to `RELEASES_DIR/system/bin/<releaseNo>/omnidesk-server`
    (and mirrored to storage) alongside the source archive, so rollback reuses the binary
    directly without rebuilding.
  - Legacy Node source bundles (no `rust/Cargo.toml`) keep the original `npm run build` path.
- New `--mode supervisor` PID1 process (`supervisor.rs`):
  - runs the active `serve` child on port `API_PORT`, listening with `SO_REUSEPORT` so the
    opposite slot (`blue`/`green`) can start on the same port, wait for its ready file, then
    signal the old child `SIGTERM` to drain in-flight connections (`OMNIDESK_DRAIN_TIMEOUT_SEC`,
    default 120s) while new connections are accepted by both slots during the overlap.
  - control API on `127.0.0.1:${OMNIDESK_SUPERVISOR_PORT}` (default `API_PORT+1`), protected by
    `OMNIDESK_SUPERVISOR_TOKEN`: `POST /rollout`, `GET /state`; active slot state persisted in
    `RELEASES_DIR/system/slots.json` and restored on restart.
  - `restartStrategy` reports `supervisor_blue_green`; rollback to a release with an installed
    binary switches slots directly (sub-second, no build); `restart=false` keeps `skipped`.
- Graceful shutdown hook in `serve` writes `OMNIDESK_READY_FILE` after listener bind, reacts to
  `SIGTERM`/`SIGINT` with axum graceful shutdown and a hard-exit drain deadline.
- E2E: `python3 rust/scripts/test_hot_release.py` — two live + one cold instance consistency for
  all three static targets, FAQ SSR theme switch, fast rollback, supervisor blue/green deploy
  with an in-flight SSE chat stream and an in-flight async worker job surviving the switch,
  second deploy and sub-second binary rollback without rebuild.

## P3 full CLI + Console regression (task 4.6)

- `python3 rust/scripts/test_cli_full.py` — 168 CLI invocations covering every command and
  branch of the unchanged `apps/cli/src/index.ts` against the Rust backend:
  - global `--version` / `--help`; auth profiles, device pairing login (approve + reject),
    `pair-pending`/`pair-approve`/`pair-reject`, `auth use`, `auth status`, `auth password`,
    device revoke, logout, `upgrade-skill`
  - health, dashboard, sites (CRUD/diagnostics/rotate-secret/demo/faq-config rich fields/domains
    add-verify-set-primary-delete), conversations (all actions), leads (all fields + batch/export),
    keywords (`--lines`/`--file`), knowledge (create/upload/scope/sync/reindex/search/delete)
  - FAQs (create/update/export/generate from question|conversation|keyword/batch-generate/reviews/
    revision approve+reject+rollback/publish/archive/delete/config rich fields), FAQ candidates
    (generate/mine/update/approve/reject/publish/batch-publish/delete)
  - AI providers/routes/policy/usage, procedures, connectors, QA (`list`/`summary`/`gaps`/`run`),
    jobs (`list`/`get`/`watch`), audit, users CRUD/reset/logs
  - web `pull`/`build`/`deploy --dry-run`/`deploy`/`releases`/`current`/`rollback` for
    console/widget/faq-portal themes; `faq-portal preview` both remote-data and `--mock` modes
  - system `status`/`pull`/`deploy`/`releases`/`rollback` (build hook + installed-binary rollback
    without rebuild, `restart=false` mode)
- `python3 rust/scripts/test_console_pages.py` — drives the unchanged Console app in headless
  Google Chrome over CDP against the Rust API + Vite proxy:
  - real `/login` form submit -> token storage -> authenticated overview
  - all 14 Console routes render real API data with zero uncaught JS exceptions, console errors,
    or failed HTTP requests; unauthenticated API access redirects to `/login`
  - Inbox detail panel + native `/ws` handshake through the dev proxy
  - secondary tabs exercised: AI routes/usage, AI guardrails/connectors, knowledge FAQ/search,
    FAQ reviews/decision logs, CLI devices/releases/audit, user login/operation logs
- Compatibility shim in `auth_api.rs`: `PATCH /api/v1/auth/password` also accepts the existing
  CLI's `currentPassword` alias (mapping to legacy `oldPassword`) so `omnidesk auth password`
  works without modifying the CLI; legacy validation/parity cases remain unchanged.
- Frontend typecheck/build (`npm run build -w apps/console`, `npm run build -w apps/cli`) passes
  without frontend source changes.

## P3 terminal orchestration cleanup (task 4.7)

- Removed legacy `apps/api` (NestJS) and `apps/ai-engine` (FastAPI) from source, Docker Compose,
  npm workspaces/scripts, CI, systemd units and Baota bootstrap; production is now only
  `rust-api` (supervisor) + `rust-worker` + `gateway` (Nginx) + `postgres` + `redis`.
- Moved versioned SQL migrations to `rust/migrations/` (embedded via `include_str!`); the Rust
  build context now contains everything needed for image builds and online `system deploy`
  (`rust/` + `infra/postgres/init` mount).
- `docker-compose.prod.yml`: gateway `API_UPSTREAM`/`RUST_UPSTREAM`/`AI_UPSTREAM` all default to
  `rust-api:3100`; worker `JOB_QUEUE_CONSUMER_ENABLED` defaults to `true`; shared
  `./data/releases` volume is rw for the supervisor.
- `docker-compose.yml` dev gateway upstreams default to local Rust `host.docker.internal:3100`.
- Root `package.json`: explicit frontend workspaces, removed `db:migrate`/`db:seed`/`dev:api`/
  `build:api`, added `dev:rust` / `dev:worker` / `build:rust` / `test:rust`; lockfile regenerated
  without NestJS/Drizzle/Socket.IO deps.
- `apps/cli` + tracked `skills/omnidesk-admin/cli/omnidesk.mjs`: repo detection and `system deploy`
  accept the new `rust/Cargo.toml` layout (while still accepting legacy pulled source);
  `system_repo_root()` in Rust detects the repo via `rust/Cargo.toml`.
- `infra/systemd/omnidesk-api.service` runs `omnidesk-server --mode supervisor`; new
  `omnidesk-worker.service`; removed `omnidesk-ai-engine.service`. Updated `.env.example`,
  `.env.production.example`, Baota bootstrap, README architecture/quick-start and skill docs.
- Crypto interop gate scripts (`crypto_interop_node.ts` / `crypto_interop_py.py`) are standalone
  (no imports from removed backend apps) and still pass Node ↔ Python ↔ Rust parity.
- E2E: `python3 rust/scripts/test_prod_compose.py` — verifies compose config has only the five
  terminal services with zero `ai-engine` / `apps/api` / `API_UPSTREAM=api` residue, supervisor /
  worker / gateway upstream defaults, npm workspace/script cleanup and removed legacy paths.

## Integration acceptance (tasks 5.1–5.3)

- **5.1 horizontal scale stress** — `python3 rust/scripts/test_scale_multi_instance.py`
  - starts 1 serve + 1 worker baseline, then scales to 3 serve instances + 2 workers sharing
    PostgreSQL/Redis; 9 total FAQ generation jobs enqueued across 3 instances execute exactly
    once (LLM call count + candidate count), `job:updated` fanned out to all WS instances
  - WebSocket fan-out across 3 instances: `conversation:updated`, joined-only `message:new`,
    `lead:captured`; cross-instance login rate limit (12 split across instances, 13th on third
    instance → 429, Redis counter = 13)
  - one-time handoff ticket: 12 concurrent consumes across 3 instances → exactly 1 winner;
    `consume_handoff_ticket` switched from GET+DEL to atomic Redis `GETDEL` to close the
    cross-instance race
- **5.2 public URL + JSON contract snapshot** —
  `python3 rust/scripts/test_public_contract_snapshot.py`
  - compares 35 public/admin HTTP endpoint schemas + HTML/SSE URL contracts and 23 unchanged
    CLI JSON output schemas against
    `rust/scripts/fixtures/old_stack_contract_snapshot.json` (normalized schema snapshot from
    the legacy NestJS/FastAPI parity gate): health, widget bootstrap/ping/chat stream, FAQ
    JSON/SSR/sitemap/custom-domain, chat page SSR, auth/sites/dashboard/conversations/leads/
    keywords/knowledge/FAQ/AI/QA/jobs/releases/system admin APIs, and CLI health/dashboard/
    sites/conversations/leads/knowledge/faqs/faqs candidates/ai/procedures/connectors/qa/jobs/
    audit/web/system/faq-portal/auth outputs
- **5.3 terminal docs & build gate**
  - `npm run typecheck` and `npm run build` pass on the cleaned frontend workspace
  - `python3 rust/scripts/test_prod_compose.py` also asserts `README.md`,
    `skills/omnidesk-admin/SKILL.md` and workflow reference contain no legacy NestJS/FastAPI/
    `apps/api`/`apps/ai-engine`/`uvicorn`/Socket.IO/8100 residue
