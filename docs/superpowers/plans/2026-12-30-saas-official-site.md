# 小海智能客服 SaaS 正式官网 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 `ics.mychat.online` 上线独立静态官网「小海智能客服」，完整展示功能/优势/场景/价格/接入流程，并通过真实客服挂件与申请表单打通体验、咨询和申请开通闭环。

**Architecture:** 新增零框架 Vite 静态站 `apps/site`，构建产物作为新的 `site` 静态发布目标由 Nginx 按官方域名 Host 直接托管；页面同源调用现有 `/api/v1/public/saas/apply-config` 与 `/api/v1/widget/lead`，并动态加载 `/widget/smart.js` 真实挂件。后端只补 3 个营销展示字段与申请表单配置时自动维护官网域名白名单；不新增独立服务。

**Tech Stack:** Vite 6 + 原生 TypeScript/CSS/HTML、Nginx 1.27 模板、Rust/axum/sqlx、现有 `stage-artifacts.sh` 发布脚本、Python 验证脚本。

**Spec:** `docs/superpowers/specs/2026-12-30-saas-official-site-design.md`

## Global Constraints

- 官网域名固定 `ics.mychat.online`；管理台域名仍为现有 `CONSOLE_HOST_REGEX` 命中域名（当前 `aichat.mychat.online` / localhost）。
- 品牌名「小海智能客服」；主色 `#0E9F6E`、悬停 `#0B8A5F`、深墨绿 `#0B3B2E`、浅绿 `#F0FDF7`。
- 官网静态资源目录必须为 `site-assets`（不得使用 Console 专用的 `/assets/`）。
- 申请表单走 `POST /api/v1/widget/lead`，`captureChannel: "saas_apply"`，仅使用 `apply-config.applySiteKey`，不得写死站点 Key。
- 官网域名下 `/api/`（非公开前缀）、`/assets/`、`/ws` 必须保持不可访问；未知 Host 仍走原 `@faq_portal` 行为。
- 不编造客户 Logo、客户评价、转化率数字；不引入 React/Vue 或其他前端框架、不加载外部 CDN/字体。
- 公开接口只增不改：`/api/v1/public/saas/apply-config` 仅新增 `trialQuota`、`annualPriceCents`、`trialDays`，保留已有字段语义。
- 发布仅用仓库内 `stage-artifacts.sh` / `rollback-artifacts.sh`，不依赖已退役的 `smart` CLI。

## Review Focus

- 官网域名访问管理台静态资源或管理 API 必须 404，不能被 `location /` 或 `/assets/` 规则意外放行。（Task 4/5 测试）
- 平台后台重新选择 `applySiteId` 后，官网挂件与表单仍能通过 Origin 校验，不被 `ORIGIN_NOT_ALLOWED` 拦截。（Task 1/5 测试）
- `apply-config` 不可用（开关关闭 / 未配置官网站点 / 站点暂停 / 请求失败）时官网仍可浏览，聊天按钮降级到 `#apply`，表单展示明确中文提示而不是报错崩溃或空白。（Task 3/5 测试）
- 申请表单重复手机号限流 429、网络错误、手机号非法时展示后端中文提示且不重复创建申请。（Task 5 测试）
- 挂件脚本加载失败不影响官网首屏、表单与移动端布局；`window.Smart.open()` 不存在时聊天 CTA 不报错并降级。（Task 3/5 测试）

---

### Task 1: 后端 apply-config 字段与官网域名自动白名单

**Files:**
- Modify: `rust/crates/smart-server/src/saas.rs`（`public_apply_config`、`apply_lead_form`）
- Test: `rust/scripts/test_saas_flow.py`

**Interfaces:**
- Consumes: 现有 `activation_enabled()`、`billing::platform_settings`、`billing::setting_str`、`platform_tenant_id()`
- Produces: `GET /api/v1/public/saas/apply-config` 响应新增 `trialQuota: i64`、`annualPriceCents: i64`、`trialDays: i64 | null`；`POST /api/v1/platform/settings/apply-lead-form` 读取 `OFFICIAL_SITE_HOST`（默认 `ics.mychat.online`，逗号分隔），将域名规范化后去重追加到所选站点 `allowed_domains`

- [ ] **Step 1: 写失败测试（扩展 `rust/scripts/test_saas_flow.py`）**

在 `run()` 的 `env.update` 中增加：
```python
env["OFFICIAL_SITE_HOST"] = "ics.mychat.online"
```
在 `"=== platform settings & apply form config ==="` 段，PATCH settings 后增加 apply-config 断言：
```python
st, body = http("GET", "/api/v1/public/saas/apply-config", base=base)
check("apply config exposes pricing fields",
      st == 200 and body.get("trialQuota") == 5 and body.get("annualPriceCents") == 980000,
      f"{st} {body}")
```
在 `apply recommended lead form` 断言后增加：
```python
domains = psql(f"SELECT array_to_string(allowed_domains, ',') FROM sites WHERE id='{OFFICIAL_SITE}'")
check("official host auto-whitelisted", "ics.mychat.online" in domains, domains)
```
（测试种子中 `OFFICIAL_SITE` 原 allowed_domains 为 `127.0.0.1,localhost`，断言新域名被追加并保留原值。）

- [ ] **Step 2: 运行测试确认失败**

Run: `cd rust && cargo build --bin smart-server && cd .. && python3 rust/scripts/test_saas_flow.py`
Expected: FAIL at `apply config exposes pricing fields`（字段缺失）与 `official host auto-whitelisted`（域名不在 `allowed_domains`）。

- [ ] **Step 3: 实现后端改动**

`public_apply_config` 响应追加：
```rust
"trialQuota": s.get("defaultTrialQuota").and_then(|v| v.as_i64()).unwrap_or(0),
"annualPriceCents": s.get("defaultAnnualPriceCents").and_then(|v| v.as_i64()).unwrap_or(0),
"trialDays": s.get("defaultTrialDays").and_then(|v| v.as_i64()),
```
（`trialDays` 为 `null` 时序列化为 JSON null；若 settings 值为 null 同样为 null。）

`apply_lead_form` 在 `UPDATE sites ... marketing_config_json = $2::jsonb` 之前：
- 定义辅助函数 `fn official_site_hosts() -> Vec<String>`：读取 `OFFICIAL_SITE_HOST`，为空时用 `"ics.mychat.online"`；按逗号分隔、trim、小写、去协议/路径/末尾点/默认端口，使用 `crate::site_origin::normalize_allowed_domain_entry` 规范化并保留非空项。
- 读取当前站点 `allowed_domains`（`SELECT ... allowed_domains` 一并取出，或单独查询），将 `official_site_hosts()` 中不在现有数组里的值追加，保持顺序，更新 SQL 中 `allowed_domains = $3::text[]`。
- 不删除既有域名；重复调用保持幂等。

- [ ] **Step 4: 运行测试确认通过**

Run: `cd rust && cargo build --bin smart-server && cd .. && python3 rust/scripts/test_saas_flow.py`
Expected: `ALL SAAS FLOW CHECKS PASSED`，且新增两条 `ok`。

- [ ] **Step 5: Commit**

```bash
git add rust/crates/smart-server/src/saas.rs rust/scripts/test_saas_flow.py
git commit -m "feat(saas): expose marketing fields and auto-whitelist official site host"
```

---

### Task 2: 独立静态站 `apps/site` 脚手架、内容与视觉

**Files:**
- Create: `apps/site/package.json`
- Create: `apps/site/tsconfig.json`
- Create: `apps/site/vite.config.ts`
- Create: `apps/site/index.html`
- Create: `apps/site/src/styles.css`
- Create: `apps/site/src/main.ts`
- Create: `apps/site/public/favicon.svg`
- Create: `apps/site/public/robots.txt`
- Create: `apps/site/public/sitemap.xml`
- Modify: `package.json`、`package-lock.json`

**Interfaces:**
- Consumes: 无（本任务先产出完整静态页面与品牌样式）
- Produces: `npm run build:site` 输出 `apps/site/dist/index.html` 与 `apps/site/dist/site-assets/*`；页面含 `#features` `#touchpoints` `#advantages` `#scenarios` `#onboarding` `#pricing` `#faq` `#apply` 锚点，表单 `#apply-form`，聊天 CTA `[data-open-chat]`

- [ ] **Step 1: 注册 workspace 与脚本**

`package.json`：workspaces 增加 `"apps/site"`；scripts 增加 `"dev:site": "vite --config apps/site/vite.config.ts dev"`、`"build:site": "npm run build --workspace=@smart/site"`；`build` 末尾加入 `&& npm run build:site`；`typecheck` 末尾加入 `&& npm run typecheck --workspace=@smart/site`。

`apps/site/package.json`：
```json
{
  "name": "@smart/site",
  "version": "1.0.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "vite --host 127.0.0.1 --port 5179",
    "build": "tsc -p tsconfig.json --noEmit && vite build",
    "typecheck": "tsc -p tsconfig.json --noEmit"
  },
  "devDependencies": { "vite": "^6.3.5", "typescript": "^5.8.3" }
}
```
`apps/site/tsconfig.json` 复用 `apps/console/tsconfig.json` 的 strict/ES2022/DOM 配置，`include: ["src/**/*"]`。

`apps/site/vite.config.ts`：
```ts
import { defineConfig } from 'vite';
export default defineConfig({
  root: __dirname,
  base: '/',
  build: { outDir: 'dist', emptyOutDir: true, assetsDir: 'site-assets' },
  server: { port: 5179, proxy: { '/api': 'http://127.0.0.1:3100', '/widget': 'http://127.0.0.1:3100' } },
});
```
运行 `npm install` 更新 lockfile。

- [ ] **Step 2: 编写完整静态内容与样式**

`index.html`：`lang="zh-CN"`；`<title>小海智能客服 - 企业级 AI 智能客服与获客系统</title>`；meta description/keywords/theme-color `#0E9F6E`；`<link rel="canonical" href="https://ics.mychat.online/">`；Open Graph 标签；JSON-LD `Organization` + `SoftwareApplication` + `FAQPage`（与页面 FAQ 文案一致）；`<script type="module" src="/src/main.ts"></script>`；内联 SVG 品牌标 + 文字「小海智能客服」。

页面区块严格按设计文档 §6 全部实现（导航、Hero、价值数据条、核心功能 6 卡、三大触点、技术优势与安全、适用场景 5 卡、4 步接入流程、价格与试用、FAQ 6 条 `<details>`、`#apply` 表单（企业名称/站点名称/联系人/手机号 + 隐私说明同意文案 + 状态区）、页脚含可选 ICP/版权主体占位元素 `[data-icp]`/`[data-legal-entity]` 默认隐藏、挂件脚本由 JS 加载）。所有文案为正式中文营销文案，不得编造客户案例或转化率。聊天按钮带 `data-open-chat`；表单带 `id="apply-form"`，输入 `name="company" | "siteName" | "contactName" | "phone"`。

`src/styles.css`：使用设计文档 §5 色值变量；实现 sticky header、移动端菜单按钮/展开态、Hero 双栏与聊天气泡示意、卡片/网格、FAQ 手风琴样式、表单、页脚；响应式断点 1024/768；`prefers-reduced-motion`；`:focus-visible` 可见。

`public/favicon.svg` 绿色品牌 SVG、`public/robots.txt`（`User-agent: *\nAllow: /\nSitemap: https://ics.mychat.online/sitemap.xml`）、`public/sitemap.xml`（单页 URL）。

- [ ] **Step 3: 构建验证**

Run: `npm run typecheck && npm run build:site`
Expected: 成功，`apps/site/dist/index.html`、`apps/site/dist/site-assets/` 产物存在；`dist/index.html` 引用路径以 `/site-assets/` 开头而非 `/assets/`。

Run: `python3 - <<'PY'` 断言关键内容：
```python
from pathlib import Path
html = Path('apps/site/dist/index.html').read_text()
for needle in ['小海智能客服', 'id="features"', 'id="apply-form"', 'data-open-chat', 'https://ics.mychat.online/']:
    assert needle in html, needle
print('site html ok')
PY
```
Expected: `site html ok`。

- [ ] **Step 4: Commit**

```bash
git add apps/site package.json package-lock.json
git commit -m "feat(site): add standalone official site shell and content"
```

---

### Task 3: 官网交互：apply-config、申请表单、真实挂件与页面行为

**Files:**
- Create: `apps/site/src/api.ts`
- Create: `apps/site/src/apply-form.ts`
- Create: `apps/site/src/widget-loader.ts`
- Create: `apps/site/src/ui.ts`
- Modify: `apps/site/src/main.ts`

**Interfaces:**
- Consumes: `/api/v1/public/saas/apply-config`（Task 1）、`/api/v1/widget/lead`、`window.Smart.open()`、DOM 锚点/表单选择器（Task 2）
- Produces: `interface ApplyConfig { serviceName: string; servicePhone: string; activationEnabled: boolean; applySiteKey: string | null; applySitePaused: boolean; available: boolean; applyConfirmText: string; trialQuota: number; annualPriceCents: number; trialDays: number | null }`；`loadApplyConfig(): Promise<ApplyConfig>`；`submitApplication(input: { siteKey: string; company: string; siteName: string; contactName: string; phone: string; sourceUrl: string }): Promise<{ confirmText: string }>`；`loadWidget(siteKey: string): Promise<boolean>`；`initUi(): void`；`initApplyForm(config: ApplyConfig): void`

- [ ] **Step 1: 实现 API 与表单模块**

`src/api.ts`：
- `loadApplyConfig` 使用 `fetch('/api/v1/public/saas/apply-config')`，非 2xx 抛 `Error('HTTP ' + status)`。
- `normalizePhone(raw)` 去空格/`-`/`+`，去前导 `86`；`isValidChinaPhone` 使用 `/^1[3-9]\d{9}$/`。
- `submitApplication` 校验必填和手机号（抛中文错误），POST body 固定：
```ts
{
  siteKey: input.siteKey,
  phone,
  name: input.contactName.trim(),
  company: input.company.trim(),
  customFields: { company: input.company.trim(), siteName: input.siteName.trim() },
  captureChannel: 'saas_apply',
  entryChannel: 'standalone_direct',
  sourceUrl: input.sourceUrl,
}
```
非 2xx 读取 `message` 抛中文错误；成功返回 `confirmText`（回退 `'申请已提交，我们将尽快与您联系。'`）。

`src/apply-form.ts`：绑定 `#apply-form`；可用时启用并提交，提交中禁用按钮；成功显示确认文案面板并隐藏表单，可再次提交；不可用时禁用并展示原因：加载失败/激活关闭/未配置官网站点/站点暂停；展示 `servicePhone` 到 `[data-service-phone]`；展示 `trialQuota`/`annualPriceCents`/`trialDays` 到 `[data-pricing-trial]`/`[data-pricing-price]` 等占位（缺失或 0 隐藏）；`VITE_ICP_NUMBER`/`VITE_LEGAL_ENTITY` 非空时显示页脚对应元素。

- [ ] **Step 2: 实现挂件加载与页面交互**

`src/widget-loader.ts`：
- `loadWidget(siteKey)` 创建 `<script src="/widget/smart.js" data-site-key="<siteKey>" async>`；等待 `onload` 且 `window.Smart` 存在返回 true；`onerror` 或 5s 超时返回 false，不抛异常。
- 不重复插入脚本。

`src/ui.ts`：移动端菜单开关（点击链接关闭、Escape 关闭、`aria-expanded` 同步）、IntersectionObserver 导航高亮（不支持时跳过）、FAQ 点击手风琴可选（`<details>` 原生即可）、聊天 CTA 委托：`window.Smart?.open()` 存在则调用，否则滚动 `#apply` 并聚焦企业名称输入框；跨域外链安全属性。

`src/main.ts`：启动 `initUi()` → `loadApplyConfig()` 捕获失败 → `initApplyForm(config)`；若 `config.available && config.applySiteKey` 则 `loadWidget`，失败仅记录不阻塞。

- [ ] **Step 3: 构建与静态行为检查**

Run: `npm run typecheck && npm run build:site`
Expected: 通过；`dist/site-assets/*.js` 不含 React；包含 `saas_apply` 与 `data-site-key` 逻辑。

- [ ] **Step 4: Commit**

```bash
git add apps/site/src
git commit -m "feat(site): wire apply form, pricing config and live chat widget"
```

---

### Task 4: 网关域名分流、发布流水线与部署配置

**Files:**
- Modify: `infra/nginx/default.conf.template`
- Modify: `docker-compose.yml`
- Modify: `docker-compose.prod.yml`
- Modify: `infra/scripts/stage-artifacts.sh`
- Modify: `infra/scripts/rollback-artifacts.sh`
- Modify: `rust/crates/smart-server/src/release_assets.rs`
- Test: `rust/scripts/test_nginx_gray.py`（补充官网 Host 断言）

**Interfaces:**
- Consumes: `apps/site/dist`（Task 2/3）、`stage-artifacts.sh` 现有 stage/verify/activate 协议
- Produces: 环境变量 `OFFICIAL_SITE_HOST_REGEX`（默认 `^(ics\.mychat\.online)(:[0-9]+)?$`）与 Nginx map `$is_official_site_host`；发布目录 `data/releases/site/current`；`stage-artifacts.sh` 支持 `site` target

- [ ] **Step 1: 写失败验证（扩展 `rust/scripts/test_nginx_gray.py`）**

在 `start_nginx` 的 docker run 参数增加：
- 测试脚本用 `tempfile.mkdtemp(prefix="smart-nginx-releases-")` 创建临时发布目录，写入 `site/current/index.html`（内容含 `小海智能客服`），并以 `-v <tmp_releases>:/data/releases:ro` 挂载，测试结束清理临时目录
- `-e OFFICIAL_SITE_HOST_REGEX=^(ics\.mychat\.online)(:[0-9]+)?$`
增加断言函数/用例：
```python
# 官网域名返回静态站
st, hdrs, data = req("GET", "/", {"Host": "ics.mychat.online"})
assert st == 200 and "小海智能客服".encode() in data
st, _, _ = req("GET", "/api/v1/dashboard/overview", {"Host": "ics.mychat.online"})
assert st == 404
st, _, _ = req("GET", "/assets/index.js", {"Host": "ics.mychat.online"})
assert st == 404
# 管理台域名不变
st, _, _ = req("GET", "/", {"Host": "localhost:8788"})
assert st == 200
# 未知域名仍走原 FAQ 门户逻辑（当前返回上游 mock 或门户响应，不得返回官网 HTML）
st, _, data = req("GET", "/", {"Host": "unknown.example"})
assert b"小海智能客服" not in data
```
Run: `python3 rust/scripts/test_nginx_gray.py`
Expected: FAIL（官网 Host 当前返回 FAQ 门户/404）。

- [ ] **Step 2: 实现 Nginx 模板与 compose 环境变量**

`default.conf.template` 顶部增加：
```nginx
map $http_host $is_official_site_host {
    default 0;
    "~*${OFFICIAL_SITE_HOST_REGEX}" 1;
}
```
`location /`：
```nginx
location / {
    error_page 418 = @faq_portal;
    error_page 419 = @official_site;
    if ($is_official_site_host = 1) { return 419; }
    if ($is_console_host = 0) { return 418; }
    add_header Cache-Control "no-cache" always;
    try_files $uri $uri/ /index.html;
}
location @official_site {
    root /data/releases/site/current;
    try_files $uri $uri/ /index.html;
    add_header Cache-Control "no-cache" always;
}
location ^~ /site-assets/ {
    root /data/releases/site/current;
    add_header Cache-Control "public, max-age=31536000, immutable" always;
    try_files $uri =404;
}
```
确保 `location /assets/`、`/api/`、`/ws` 保持 `$is_console_host = 0 -> 404`；`/widget/`、`/api/v1/widget/`、`/api/v1/public/`、`/chat/` 仍全 Host 放行。

`docker-compose.yml` 与 `docker-compose.prod.yml` 的 gateway environment 增加：
```yaml
OFFICIAL_SITE_HOST_REGEX: ${OFFICIAL_SITE_HOST_REGEX:-^(ics\.mychat\.online)(:[0-9]+)?$}
```
`docker-compose.prod.yml` rust-api volumes 增加 `- ./apps/site/dist:/app/apps/site/dist:ro`；rust-api/worker environment 增加 `OFFICIAL_SITE_HOST: ${OFFICIAL_SITE_HOST:-ics.mychat.online}`。

- [ ] **Step 3: 实现发布流水线与默认物化**

`infra/scripts/stage-artifacts.sh`：
- stage：`stage_one "$RELEASES" site default "$ROOT/apps/site/dist" "$VERSION"`
- verify：`verify_one "$RELEASES" site default "$VERSION"`，`site` 的 required 为 `index.html`
- activate：`activate_one "$RELEASES" site default "$VERSION"`
- 脚本顶部注释更新。

`infra/scripts/rollback-artifacts.sh`：增加 `swap "$RELEASES/site"`（目录不存在时沿用现有 `no previous artifact` 失败语义即可，或先判断存在再 swap）。

`release_assets.rs` 的 `ensure_default_release_dirs_sync` 增加：
```rust
ensure_default_release_dir_sync(
    releases_root,
    repo_root,
    "site",
    "default",
    "apps/site/dist",
    "SITE-INIT-000",
    &["index.html"],
)?;
```

- [ ] **Step 4: 运行验证**

Run: `python3 rust/scripts/test_nginx_gray.py`
Expected: 原有用例全部通过 + 官网 Host 断言通过。

Run: `cd rust && cargo build --bin smart-server && cd .. && npm run build:site && VER="v$(date +%Y%m%d%H%M%S)" && bash infra/scripts/stage-artifacts.sh stage ./data/releases "$VER" && bash infra/scripts/stage-artifacts.sh verify ./data/releases "$VER" && bash infra/scripts/stage-artifacts.sh activate ./data/releases "$VER"`
Expected: 三个 target staged/verified/activated，`data/releases/site/current/index.html` 存在。

- [ ] **Step 5: Commit**

```bash
git add infra/nginx/default.conf.template docker-compose.yml docker-compose.prod.yml infra/scripts/stage-artifacts.sh infra/scripts/rollback-artifacts.sh rust/crates/smart-server/src/release_assets.rs rust/scripts/test_nginx_gray.py
git commit -m "feat(site): route official domain and add site release target"
```

---

### Task 5: 文档、当前环境部署与端到端验证

**Files:**
- Modify: `docs/13-系统运行使用手册.md`
- Modify: `docs/15-本地开发与运行指南.md`
- Modify: `.env`（本地运行配置，gitignored；补充 `OFFICIAL_SITE_HOST`、`OFFICIAL_SITE_HOST_REGEX`）
- Test: 手动/脚本化端到端验证（不新增仓库测试文件，除非需要固化）

**Interfaces:**
- Consumes: Task 1–4 全部能力
- Produces: `https://ics.mychat.online/` 可访问正式官网；`aichat.mychat.online` 管理台不变；官网表单/挂件可真实提交申请

- [ ] **Step 1: 更新运行文档**

`docs/13-系统运行使用手册.md` 增加「小海智能客服官方静态官网」小节：`apps/site` 构建命令、`stage-artifacts.sh` 发布 `site` target、Nginx 域名分流与 `OFFICIAL_SITE_HOST_REGEX` / `OFFICIAL_SITE_HOST` 说明、DNS/Caddy/frp 将 `ics.mychat.online` 指向网关的示例、Host 头本地验证命令、官网域名不暴露管理台 `/api/` 与 `/assets/`。

`docs/15-本地开发与运行指南.md`：补充 `npm run build:site`、`npm run dev:site`、发布 site target 命令、`curl -H 'Host: ics.mychat.online' http://127.0.0.1:8788/` 验证。

- [ ] **Step 2: 更新本地 `.env` 并部署当前环境**

`.env` 增加：
```dotenv
OFFICIAL_SITE_HOST=ics.mychat.online
OFFICIAL_SITE_HOST_REGEX=^(ics\.mychat\.online)(:[0-9]+)?$
```
重建并发布：
```bash
npm run build:site
VER="v$(date +%Y%m%d%H%M%S)"
bash infra/scripts/stage-artifacts.sh stage ./data/releases "$VER"
bash infra/scripts/stage-artifacts.sh verify ./data/releases "$VER"
bash infra/scripts/stage-artifacts.sh activate ./data/releases "$VER"
# 重新编译 Linux 二进制并更新 smart-rust-api/worker 镜像（沿用本仓库 Docker 构建流程）
docker compose -f docker-compose.yml -f docker-compose.prod.yml up -d --force-recreate rust-api rust-worker gateway
```
用平台管理员/签名 JWT 调用 `POST /api/v1/platform/settings/apply-lead-form`（`siteId=22222222-2222-4222-8222-222222222299`）确保 `sk_demo_zhiyun_01` 的 `allowed_domains` 含 `ics.mychat.online`。

- [ ] **Step 3: Host 级与浏览器端到端验证**

命令验证：
```bash
curl -s -o /dev/null -w 'site=%{http_code}\n' -H 'Host: ics.mychat.online' http://127.0.0.1:8788/
curl -s -H 'Host: ics.mychat.online' http://127.0.0.1:8788/ | grep -q '小海智能客服'
curl -s -o /dev/null -w 'cfg=%{http_code}\n' -H 'Host: ics.mychat.online' http://127.0.0.1:8788/api/v1/public/saas/apply-config
curl -s -o /dev/null -w 'admin_api_blocked=%{http_code}\n' -H 'Host: ics.mychat.online' http://127.0.0.1:8788/api/v1/dashboard/overview
curl -s -o /dev/null -w 'console=%{http_code}\n' -H 'Host: aichat.mychat.online' http://127.0.0.1:8788/
```
Expected: `site=200`、含品牌文案、`cfg=200`、`admin_api_blocked=404`、`console=200`。

浏览器验证（桌面 + 移动宽度）：官网渲染、导航锚点/移动菜单/FAQ 展开；`GET /api/v1/public/saas/apply-config` 200 且页面显示试用/年费信息；挂件 `/widget/smart.js` 加载并可点击聊天按钮打开真实聊天；`#apply-form` 用测试手机号提交成功显示确认文案并在 `saas_applications` 产生 `pending` 记录（之后清理测试申请/线索/Redis 限流键）；重复提交同手机号提示限流文案；`apply-config.available=false` 时（可临时停用或模拟响应）表单显示不可用说明且聊天 CTA 滚动到 `#apply`。

- [ ] **Step 4: 回归验证**

Run: `python3 rust/scripts/test_saas_flow.py && python3 rust/scripts/test_nginx_gray.py`
Expected: 全部通过；Console `/apply` 仍可访问（`Host: aichat.mychat.online` 返回 200）。

- [ ] **Step 5: Commit**

```bash
git add docs/13-系统运行使用手册.md docs/15-本地开发与运行指南.md
git commit -m "docs(site): document official site build, release and domain routing"
```
