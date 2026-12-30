# 小海智能客服 SaaS 正式官网设计

> 日期：2026-12-30
> 状态：待批准
> 关联请求：创建正式的静态网页 SaaS 官网，全面介绍智能客服的功能、优势、申请开通方式，并支持通过聊天方式体验、咨询和申请开通服务。
> 关键决定：独立官网域名 `ics.mychat.online`；品牌名「小海智能客服」；主色环保绿；独立静态站 `apps/site`。

---

## 1. 意图与为什么

当前项目已有管理台、平台内置 `/apply` 申请页、平台官网站点的挂件/独立对话页，但缺少一个可以正式对外展示和获客的官网门面。需要一个独立、正式、可长期维护的静态官网：

1. 向潜在客户完整介绍「小海智能客服」的产品能力、优势、适用场景、价格模式与接入流程。
2. 让访客在官网内直接与真实 AI 客服聊天，体验产品效果、咨询问题。
3. 聊天过程中和官网页面上都能提交开通申请，申请进入现有「客户运营 → 开通申请」队列，完成「官网获客 → 后台开通」闭环。
4. 官网独立部署在 `ics.mychat.online`，与管理台 Console 清晰隔离，但复用同一套网关、后端公开接口和版本化静态发布流程。

---

## 2. 目标 / 非目标 / 反目标

### 目标

- 新增独立静态站 `apps/site`，在 `ics.mychat.online` 提供正式官网。
- 官网内容全面、可信、正式：品牌首屏、核心功能、三大触点、AI 与技术优势、适用场景、接入流程、价格/试用说明、常见问题、申请开通表单、页脚。
- 页面内嵌平台真实客服挂件；主视觉 CTA 可打开聊天窗；聊天窗使用平台配置的官网站点（`applySiteId` 对应站点）。
- 页面内提供申请开通表单，提交后创建 `saas_applications` 记录并进入后台申请队列；沿用手机号限流与确认文案。
- 官网作为新的 `site` 发布目标接入现有版本化发布（stage / verify / activate / rollback），Nginx 按域名分流到 `data/releases/site/current`。
- 保持 `aichat.mychat.online` 管理台现有行为不变；在官网域名下管理台 SPA 与 `/api/` 仍不可访问。
- 静态站首屏快、SEO 语义完整、移动端适配、无外部 CDN 依赖。

### 非目标（本次不做）

- 不做在线支付、多语言、博客/新闻系统、后台可视化 CMS 编辑文案。
- 不新增独立后端服务；不改变现有 SaaS 申请、租户、计费核心逻辑。
- 不使用虚构客户 Logo、虚构客户评价或不可核实的转化率数据。
- 不改变平台内置 `/apply` 页面的既有行为（保留可用）。
- 不在代码中管理 DNS/证书/Caddy/frp 云端配置；官网域名解析到网关作为部署前提。

### 反目标

- 官网站点与管理台 Console 路由冲突，或通过官网域名暴露管理台页面/API。
- 官网只是静态假页面：聊天不能连真实后端、表单不能进入真实申请队列。
- 表单绕过现有申请资格校验/限流直接写库。
- 硬编码只能本地访问的地址，或依赖外部字体、图标、统计脚本。

---

## 3. 约束与现状

1. **单一网关**：`infra/nginx/default.conf.template` 由 `nginx:1.27-alpine` 环境变量渲染；当前用 `map $http_host $is_console_host` 区分管理台域名，非管理台 Host 的 `/` 会转 `@faq_portal`。公开接口 `/api/v1/public/`、`/api/v1/widget/`、`/widget/`、`/chat/` 已对所有域名放行，`/api/` 与 `/assets/` 仅管理台域名可访问。
2. **静态发布**：`infra/scripts/stage-artifacts.sh` / `rollback-artifacts.sh` 管理 `data/releases/<target>/current`；`rust/crates/smart-server/src/release_assets.rs` 负责空数据卷首次启动时物化默认产物。当前 target 只有 `console`、`widget`、`faq-portal`。
3. **公开配置接口**：`GET /api/v1/public/saas/apply-config`（`rust/crates/smart-server/src/saas.rs`）已返回 `serviceName / servicePhone / activationEnabled / applySiteKey / applySitePaused / available / applyConfirmText`，可据此判断申请通道是否可用以及应加载哪个站点的挂件。
4. **申请接口**：`POST /api/v1/widget/lead` 已支持 `captureChannel=saas_apply`，仅 `applySiteId` 指定的平台租户站点创建申请，并带手机号 10 分钟限流、站点+IP 限流、线索落库与 `applyConfirmText`。
5. **挂件 SDK**：`/widget/smart.js` 通过 `data-site-key`（或 `window.SmartSettings.siteKey`）加载；提供 `window.Smart.open()/close()/toggle()` 等公开方法；接口基地址自动取脚本同源 `/api/v1`，同域官网可直接使用。
6. **已有平台站点**：当前「科技官网」`sk_demo_zhiyun_01` 已作为 `applySiteId` 站点并写入申请表单配置；官网上线时使用该站点（或在平台设置中改选其他平台租户站点），并将其允许嵌入域名加入 `ics.mychat.online`。
7. **现有 `/apply` 页面**：Console 内公开路由 `/apply` 已可用；官网申请表单与其共用同一套公开接口与流程，不删除、不迁移。

---

## 4. 方案（Approaches）

| 方案 | 做法 | 取舍 | 结论 |
| :-- | :-- | :-- | :-- |
| **A · 独立零框架 Vite 静态站** | 新增 `apps/site`，语义化 HTML + CSS + 少量原生 TypeScript，Vite 构建为纯静态资源；Nginx 按官网域名直接指向 `data/releases/site/current`；页面内嵌真实挂件并调用公开申请接口 | 首屏快、SEO 好、与 Console 解耦、符合“正式静态官网”；复杂交互需少量原生 JS，官网场景足够 | **选定** |
| B · React + Vite SPA | 复用 Console 的 React 工程 | 组件化强；但客户端渲染、包体大、SEO 弱，且容易与管理台耦合 | 否决 |
| C · Rust 服务端模板渲染 | 类似 FAQ 门户由后端输出 HTML | SSR 利于 SEO；但官网改文案需动后端重新发版，不是独立静态站，增加后端复杂度 | 否决 |

---

## 5. 品牌与视觉规范

- 品牌名：**小海智能客服**（全站统一；`serviceName` 可来自平台配置，但页面主品牌固定展示「小海智能客服」）。
- 主色：环保绿
  - 主色 `#0E9F6E`，悬停 `#0B8A5F`
  - 深墨绿标题 `#0B3B2E`
  - 浅绿背景 `#F0FDF7` / 强调底 `#DCFCE7`
  - 正文墨色 `#13231C`，次要文字 `#5B6B63`，边框 `#DCEBE3`，页面底色 `#FFFFFF` / `#F7FBF9`
- 视觉气质：正式、可信、清爽、有呼吸感；大标题 + 留白 + 卡片化能力展示 + 柔和绿色渐变/光晕；不使用花哨动效或外部图片。
- 字体：系统字体栈（Inter / PingFang SC / Microsoft YaHei 等），不加载外部字体。
- 品牌标识：内联 SVG 图形（聊天气泡 + 海浪/叶片意象，绿色渐变）+ 文字「小海智能客服」；favicon 同款 SVG。
- 响应式断点：桌面 ≥ 1024px，平板 768–1023px，手机 < 768px；移动端顶部导航折叠为菜单，卡片单列。
- 无障碍：语义化标签、焦点可见、表单 label 关联、`prefers-reduced-motion` 降级、对比度达标。

---

## 6. 页面结构与内容

单页长落地页（导航锚点平滑滚动），文件 `apps/site/index.html` + `src/main.ts` + `src/styles.css`。

1. **顶部导航（sticky）**
   - 品牌 Logo + 名称；链接：核心功能、访客触点、技术优势、适用场景、接入流程、价格与试用、常见问题。
   - 右侧按钮：「在线咨询」（打开挂件）、「申请开通」（滚动到 `#apply`）；移动端折叠菜单。
2. **首屏 Hero**
   - 眉标：企业级 AI 智能客服与获客系统
   - 主标题（示例）：让每一次咨询，都成为可跟进的客户
   - 副文案：覆盖官网浮窗、独立对话页与 FAQ 帮助中心，基于企业知识库 7×24 小时解答、识别高意向访客并自然引导留资，人机协同无缝接管。
   - CTA：主按钮「免费体验 AI 客服」（调用 `window.Smart.open()`）；次按钮「申请开通」（到 `#apply`）。
   - 右侧/下方产品示意：用 HTML/CSS 绘制聊天窗口与留资卡片示意（不使用截图文件）。
   - 信任标签：Hybrid RAG 知识库 / 多站点管理 / 留资与线索清洗 / 人机协同。
3. **价值数据条**（只写可核实的产品事实）：3 大访客触点、7 类留资渠道、7×24 小时自动接待、4 步快速上线。
4. **核心功能**（卡片网格 6 项）
   - 双模式 AI 接待：纯客服 / 营销获客 / 客服+营销双模。
   - Hybrid RAG 企业知识库：PDF/DOCX/Markdown 解析、向量+全文+FAQ 联合召回、引用溯源。
   - 多站点与全渠道触点：悬浮挂件、独立双栏对话页、FAQ 帮助中心。
   - 留资与线索管理：内联留电卡、对话自动识别、常驻留资条、AI 线索清洗与跟进状态。
   - 人机协同工作台：实时接管/交还、内部备注、AI Copilot 推荐回复、WebSocket 实时同步。
   - 自进化与质检：会话自动质检、知识缺口发现、从真实对话提炼 FAQ 与话术优化建议。
5. **三大访客触点**（左右交替图文）
   - 页内悬浮挂件（Shadow DOM 隔离、主动迎宾、多打开模式）
   - 独立 AI 客服对话页（SSE 流式、双栏品牌名片、跨端接力）
   - 多站点 FAQ 帮助中心（SSR/SEO、JSON-LD、独立域名）
6. **技术优势与安全**
   - 多租户隔离、AI 密钥密文存储、公开/管理域名隔离、XSS/SSRF 防护、置信度护栏与人工接管、原生流式输出、多模型供应商与按场景路由、持久化任务队列。
7. **适用场景**（卡片）：企业官网 / SaaS 与开发者文档 / 电商零售 / 教育培训 / 工业制造与 B2B。
8. **接入流程（4 步）**
   - 提交开通申请 → 顾问电话确认与开通账号 → 配置站点/上传知识库 → 复制一行脚本嵌入官网上线。
9. **价格与试用**
   - 文案展示模式：免费试用次数 + 按年订阅 + 按会话计次、续费透明（“按会话计次”为固定产品说明文案）。
   - 从 `/api/v1/public/saas/apply-config` 动态读取可选展示字段（见第 7 节）：
     - `trialQuota > 0` 显示「免费试用 X 次」；
     - `trialDays > 0` 显示「试用有效期 N 天」，`trialDays === null` 显示「试用有效期不限」；
     - `annualPriceCents > 0` 显示「标准年费 ¥Y/年」；
     - 对应值缺失或为 0 时该条不显示；若三项均无则显示「申请后由顾问确认专属方案」。
   - 按钮「申请开通」。
10. **常见问题**（手风琴，6 条）：产品是什么/怎么接入/会不会改坏官网/知识库怎么用/怎么收费和续费/如何申请开通。
11. **申请开通区 `#apply`**
    - 表单：企业名称*、站点名称*、联系人*、手机号*；提交到 `POST /api/v1/widget/lead`（`captureChannel=saas_apply`）。
    - 提交成功显示后端返回的 `confirmText`；失败显示接口错误文案；不可用时显示通道未开放/未配置说明。
    - 表单提交期间禁用按钮并防重复提交；手机号前端校验同样为 11 位中国大陆手机号。
12. **页脚**
    - 品牌简介、导航链接、客服电话（来自 `apply-config.servicePhone`，空则隐藏）、平台管理登录链接（默认 `https://aichat.mychat.online/login`，可用 `VITE_ADMIN_LOGIN_URL` 覆盖）、版权信息。
    - 合规信息（可选配置，避免编造）：`VITE_ICP_NUMBER`（ICP 备案号）、`VITE_LEGAL_ENTITY`（主办单位/版权主体）存在时才展示；未配置则页脚仅显示「© 2026 小海智能客服」。不新增独立隐私政策/服务条款页面，表单下方固定展示隐私说明与同意文案「提交即表示同意平台顾问通过该手机号与您联系开通事宜，信息仅用于本次申请回访」。
13. **聊天挂件**
    - 页面加载后请求 `/api/v1/public/saas/apply-config`；若 `available && applySiteKey`，动态插入 `<script src="/widget/smart.js" data-site-key="<applySiteKey>">`。
    - 页面所有聊天 CTA 调用 `window.Smart.open()`；若挂件未就绪/不可用，则滚动到 `#apply` 并提示可提交表单。
    - 挂件在官网站点的 `allowed_domains` 中加入 `ics.mychat.online`，保证来源校验通过。

---

## 7. 接口与配置

### 7.1 后端公开接口扩展
`GET /api/v1/public/saas/apply-config` 增加 3 个非敏感营销字段（只增不改）：
- `trialQuota`: `defaultTrialQuota`（整数）
- `annualPriceCents`: `defaultAnnualPriceCents`（整数）
- `trialDays`: `defaultTrialDays`（整数或 null）
页面仅在值 > 0 时展示对应数字。

### 7.2 前端应用
- 新增 workspace `apps/site`（包名 `@smart/site`），依赖 `vite`；根 `package.json` 增加 `build:site` / `dev:site`，并把 site 纳入 `build` 与 typecheck。
- Vite 配置：`base: '/'`，`build.assetsDir: 'site-assets'`（避开 Console 的 `/assets/` 仅管理台可访问规则），输出 `apps/site/dist`。
- `public/robots.txt`、`public/sitemap.xml`、favicon；`index.html` 含 `title`、`description`、`keywords`、Open Graph、canonical `https://ics.mychat.online/`、JSON-LD（Organization / SoftwareApplication / FAQPage）。
- 不引入 React/Vue 等运行时框架；交互（移动菜单、FAQ 手风琴、表单、滚动高亮、挂件加载）用原生 TS。
- 构建期可选环境变量：`VITE_ADMIN_LOGIN_URL`（默认 `https://aichat.mychat.online/login`）。

### 7.3 Nginx 网关
- 新增环境变量 `OFFICIAL_SITE_HOST_REGEX`，默认 `^(ics\.mychat\.online)(:[0-9]+)?$`；`docker-compose.yml` / `docker-compose.prod.yml` 的 gateway 注入该变量。
- 新增 `map $http_host $is_official_site_host`。
- 在现有 `server` 中：
  - `location /` 增加官网宿主分流：命中官网域名时转到命名 location `@official_site`（使用不同于现有 `@faq_portal` 的内部状态码），保持管理台 Host 行为与未知 Host 走 FAQ 门户的现有行为完全不变。
  - `location @official_site { root /data/releases/site/current; try_files $uri $uri/ /index.html; add_header Cache-Control "no-cache" always; }`
  - 新增 `location ^~ /site-assets/ { root /data/releases/site/current; add_header Cache-Control "public, max-age=31536000, immutable"; try_files $uri =404; }`（官网构建产物引用 `/site-assets/...`）。
  - `/api/v1/public/`、`/api/v1/widget/`、`/widget/`、`/healthz` 保持现有全域名放行，官网同源调用即可。
  - `/api/`、`/ws`、管理台 `/assets/` 对官网域名继续拒绝（返回 404）。
- 部署侧：`ics.mychat.online` 的 DNS / Caddy / frp 需指向本地网关（与 `aichat.mychat.online` 相同端口），属于环境前提，写入运行文档。

### 7.4 发布流水线
- `infra/scripts/stage-artifacts.sh` 增加 `site` target：源 `apps/site/dist`，必需 `index.html`，支持 stage / verify / activate；`rollback-artifacts.sh` 同步支持 site。
- `rust/crates/smart-server/src/release_assets.rs` 默认物化增加 `site`（源 `apps/site/dist`，初始版本 `SITE-INIT-000`，必需 `index.html`）。
- `docker-compose.prod.yml` 的 rust-api 挂载增加 `./apps/site/dist:/app/apps/site/dist:ro`（空卷首次物化用）；gateway 已挂载 `./data/releases:/data/releases:ro`，无需新增。
- 产品 CLI 已退役且不在本仓库，本设计不依赖外部 `smart` CLI；发布一律使用仓库内 `stage-artifacts.sh` / `rollback-artifacts.sh`。
- 文档更新：`docs/13-系统运行使用手册.md` 增加官网站点说明；`docs/15-本地开发与运行指南.md` 增加构建、发布、Host 验证与域名配置说明。

---

## 8. 数据与运行配置（官网域名与站点）

- 官网域名 `ics.mychat.online` 加入 `.env` 的 `OFFICIAL_SITE_HOST_REGEX`（默认已含）；不改 `CONSOLE_HOST_REGEX`（避免官网域名能访问管理台）。
- 官网域名来源校验自动维护：新增后端环境变量 `OFFICIAL_SITE_HOST`（默认 `ics.mychat.online`，支持逗号分隔多个域名）；`POST /api/v1/platform/settings/apply-lead-form` 在写入申请表单配置时，将规范化后的官网域名追加到所选官网站点的 `allowed_domains`（去重、保留原白名单），保证切换 `applySiteId` 后挂件与表单不会因 Origin 校验失败而静默不可用；文档同时说明运维手动添加入口的等价方法。
- 现有 `.env` / 运行环境补齐 `OFFICIAL_SITE_HOST=ics.mychat.online`；当前官网站点（`sk_demo_zhiyun_01`，可在平台设置改选）执行一次「应用推荐表单配置」或由实现侧补写白名单后生效。
- 官网不依赖构建时写死站点 Key：运行时从 `apply-config` 读取 `applySiteKey`。
- 同源 API 走当前页面 origin（`ics.mychat.online`）的 `/api/v1/...`；本地预览使用 `http://127.0.0.1:8788` + Host 头或本地 hosts 映射。

---

## 9. 页面交互细节

- 导航：点击锚点平滑滚动并更新地址 hash；滚动时高亮当前 section（IntersectionObserver）；移动端菜单打开后点击链接自动关闭。
- FAQ：原生 `<details>` 或按钮手风琴，同一时间展开一项（可配置）。
- 申请表单：
  - 校验企业名称/站点名称/联系人非空，手机号 `/^1[3-9]\d{9}$/`（去除空格、`-`、`+` 与 `86` 前缀）。
  - POST `/api/v1/widget/lead`，body 含 `siteKey=applySiteKey`、`phone`、`name`、`company`、`customFields={company,siteName}`、`captureChannel='saas_apply'`、`entryChannel='standalone_direct'`、`sourceUrl=location.href`。
  - 成功展示 `confirmText`（无则使用 `applyConfirmText` 或兜底文案），清空/隐藏表单并显示成功面板；429 等错误原样展示后端中文提示。
- 聊天：页面首次加载后异步加载挂件；加载失败不影响页面浏览与表单提交；提供 `aria-label`。
- 性能：首屏无大图；SVG 内联；CSS 单文件；JS 轻量；字体系统栈；defer module script。

---

## 10. 验证清单

1. `npm run typecheck && npm run build:site` 通过；`apps/site/dist/index.html`、`site-assets/*.js`、`site-assets/*.css` 存在。
2. 本地 `stage-artifacts.sh stage/verify/activate ./data/releases <ver>` 成功，`data/releases/site/current` 生效；回滚脚本可回退。
3. 重建 gateway 后：
   - `curl -H 'Host: ics.mychat.online' http://127.0.0.1:8788/` 返回官网 HTML（含「小海智能客服」）；`/site-assets/...` 200；`/api/v1/public/saas/apply-config` 200；`/widget/smart.js` 200。
   - `Host: aichat.mychat.online` 管理台首页、`/api/health` 仍 200。
   - `Host: ics.mychat.online` 访问 `/api/v1/dashboard/overview`（管理 API）与 `/assets/...`（管理台资源）返回 404。
   - `Host: unknown.example` 仍按原逻辑走 FAQ 门户。
4. 页面浏览器验证（桌面 + 移动宽度）：导航/锚点/菜单、FAQ 展开、表单提交成功进入 `saas_applications` 并在 Console「开通申请」可见、挂件加载并可打开真实聊天、聊天中申请开通卡片可用。
5. 表单错误场景：手机号格式错误、通道未配置/未开放提示、重复提交限流提示均正确展示。
6. 回归：`test_saas_flow.py` 通过（并补充校验 apply-lead-form 自动将 `OFFICIAL_SITE_HOST` 加入站点 `allowed_domains`）；Console 原 `/apply` 仍可用。
7. 清理测试产生的申请与线索数据。

---

## 11. 留给构建者

- 具体文案在保持本设计信息架构、品牌与事实准确性的前提下润色；不得编造客户案例、客户 Logo、具体提升百分比。
- CSS 设计细节（间距、阴影、插画式聊天气泡示意）可自行打磨，保持环保绿主色与正式质感。
- 移动端菜单、滚动高亮等小型交互实现方式由构建者确定。
- 若 `ics.mychat.online` 的 DNS/TLS 暂未接通，先完成网关 Host 级验证，并在文档中给出一行运维配置示例。
