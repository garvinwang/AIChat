# 官网文案通俗化 + 转化优化 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 重写官网（`apps/site/index.html`）全部面向访客的文案为无技术背景可懂的客户结果语言，并加入转化优化（装前装后对比、担心→安心、承诺前置），SEO 数据同步。

**Architecture:** 单页静态营销站（Vite 构建）。改写仅涉及 `index.html` 的文案节点与 `src/styles.css` 的新增对比板块样式；所有动态占位（价格、电话、备案、表单）与锚点结构保持不变。

**Tech Stack:** HTML + CSS（Vite 静态站，无测试框架；验证 = 构建 + ripgrep 断言）

**Spec:** `docs/superpowers/specs/2026-12-31-site-copy-plain-language-design.md`

## Global Constraints

- 保留不动（误删即事故）：所有 `data-pricing-*`、`data-service-phone*`、`data-legal-entity`、`data-icp`、`data-admin-login`、`data-open-chat` 属性节点；表单全部 `name` 属性与 `id`（`apply-form`、`apply-status`、`apply-submit`、`apply-success`、`apply-again`）；页面锚点 id（`top`、`features`、`touchpoints`、`advantages`、`scenarios`、`onboarding`、`pricing`、`faq`、`apply`）；JSON-LD 的 `@context`/`@type` 结构字段；`<meta name="keywords">` 整行原样保留。
- 面向访客的正文与 FAQ/JSON-LD 文案中禁用词：Shadow DOM、SSR、SSE、Hybrid RAG、多租户、HMAC、验签、pgvector、WebSocket、CNAME、TLS、Sitemap、流式、JSON-LD。（`<script type="application/ld+json">` 的技术字段除外。）
- 不编造客户案例、不虚构效果数字；现有真实数字（7×24、3 触点、7 渠道、4 步）保留。
- 措辞自由度：每个任务给出"必须传达的要点"，具体句子实现者按"非技术客户一遍读懂"撰写。
- 文案事实基准（不得写超出范围）：免费试用次数存在但具体数目由后台下发；AI 回复成功才计次；欢迎语/留电卡/人工回复不计次；顾问 1 个工作日内回电；一行代码接入、不改网站；可转人工；数据按客户隔离；密钥加密存储；后台可查余量与续费。

## Review Focus

1. 动态占位被误删 → 页面价格/电话/备案不再显示。检查：Task 6 grep `data-pricing-`、`data-service-phone` 计数不变。
2. 锚点断链 → 导航点击失效。检查：Task 6 grep 每个 `href="#x"` 均有对应 `id="x"`。
3. JSON-LD 与页面 FAQ 不同步 → SEO 数据与页面内容矛盾。检查：Task 6 比对六问标题一致。
4. 术语残留 → 访客仍看不懂。检查：Task 6 grep 禁用词清单为 0 命中（ld+json 技术字段除外）。
5. 表单被改坏 → 申请提交失败。检查：Task 6 grep 表单 name 属性清单与改前一致。

---

### Task 1: 首屏 + 数字条 + 新增"装之前 vs 装之后"对比板块

**Files:**
- Modify: `apps/site/index.html`（hero 区约 158-243 行、stats-strip 约 224-243 行；在 stats-strip 之后、`#features` 之前插入新 section）
- Modify: `apps/site/src/styles.css`（文件末尾追加对比板块样式）

**Interfaces:**
- Produces: 新 section `<section class="section compare-section" id="compare">`，含两栏卡片；导航后续任务不链接它（首屏下方自然可见即可）。

- [ ] **Step 1: 改写 hero 文案**

必须传达：装到官网上，AI 替你 7×24 接待；有问必答、答得专业；识别有意向的客户请他留电话；忙不过来随时转人工。保留 `h1`「让每一次咨询，都成为可跟进的客户」或同水平的通俗标题；`hero-tags` 四个标签改为客户语言（如：不用改网站 / 不懂技术也能上线 / 照着资料答、不瞎编 / 随时转人工客服）。两个 CTA 按钮保留 `data-open-chat` 与 `href="#apply"`，文案强化免费试用与零门槛（如「免费体验 AI 客服」「申请免费试用」）。hero 对话演示气泡（`chat-demo-body` 内）同步改为通俗场景（客户问价 → AI 照资料答对 → 弹留电话卡）。

- [ ] **Step 2: 改写数字条标签**

四个数字保留，`span` 标签改人话：7×24 全天接待不休息 / 3 种接入方式（弹窗、独立页、帮助中心）/ 7 个留电话的入口 / 4 步搞定上线。

- [ ] **Step 3: 新增对比板块**

在 stats-strip 后插入 `<section class="section compare-section" id="compare">`：section-head 标题如「没装 vs 装了，客服的区别有多大」，两栏卡片（`compare-card before` / `compare-card after`）：左栏"现在你可能这样"（深夜咨询没人理、周末线索流失、广告点进来没人接、客服下班就断线），右栏"装上小海之后"（秒回、全天在线、主动请意向客户留电话、忙不过来人工顶上）。每栏 4 条以内，用访客视角短句。

- [ ] **Step 4: 追加对比板块样式**

在 `apps/site/src/styles.css` 末尾追加 `.compare-section`、`.compare-grid`、`.compare-card`、`.compare-card.before`、`.compare-card.after` 样式，跟随现有风格（卡片圆角、边框、间距参考 `.scenario-card`），`before` 弱化（灰调）、`after` 强化（品牌绿 `#0E9F6E` 调），移动端单列（参考现有 `@media` 断点写法）。

- [ ] **Step 5: 构建验证**

Run: `npm run build:site`
Expected: 构建成功无报错。

- [ ] **Step 6: Commit**

```bash
git add apps/site/index.html apps/site/src/styles.css
git commit -m "feat(site): 首屏文案通俗化并新增装前装后对比板块"
```

### Task 2: 核心功能 6 卡 + 三大访客触点改写

**Files:**
- Modify: `apps/site/index.html`（`#features` 约 245-297 行、`#touchpoints` 约 299-395 行）

**Interfaces:**
- Consumes: 无。
- Produces: 无（纯文案）。

- [ ] **Step 1: 改写 6 张功能卡**

`h3` 与 `p` 全部改为结果语言，必须传达：①AI 有三种工作方式：只答疑 / 只收客户电话 / 两者一起（按业务阶段切换）；②把公司资料交给它，它照着资料答、不瞎编（Word、PDF、网页、常见问答都行）；③一个后台管多个网站，每个网站可单独设置；④7 个地方都能收集客户电话，AI 自动整理成客户名单；⑤AI 忙不过来时人工一键接手，聊天记录都在；⑥AI 自动检查回答质量，发现答不了的问题会提醒补充。

- [ ] **Step 2: 改写三大触点**

三个板块结构保留（tag-pill、h3、p、ul），删除 Shadow DOM、SSR、SSE 等术语。必须传达：①悬浮挂件：一行代码装到任何网站，不改网站原样、不影响速度，访客边看边问；②独立对话页：一个专属网址，微信、广告、名片都能用，打开就能聊，手机电脑都好看；③帮助中心：常见问题自助查找，搜索引擎也收录，客户自己就能找到答案，和 AI 客服用同一套资料。

- [ ] **Step 3: 构建验证**

Run: `npm run build:site`
Expected: 构建成功。

- [ ] **Step 4: Commit**

```bash
git add apps/site/index.html
git commit -m "feat(site): 核心功能与访客触点文案通俗化"
```

### Task 3: "技术优势" → "你可能担心的问题"

**Files:**
- Modify: `apps/site/index.html`（导航约 130-138 行、`#advantages` 约 397-437 行）

**Interfaces:**
- Consumes: 锚点 `id="advantages"` 不变。
- Produces: 该区 6 个 item 改为"担心 → 安心"问答结构。

- [ ] **Step 1: 改导航文字**

导航第 3 项文字「技术优势」改「安全省心」，`href="#advantages"` 保留。

- [ ] **Step 2: 改写该区为担心→安心**

section-head 改为「你可能担心的问题，我们都想好了」。6 个 item 改为一问一答，必须传达：①我的客户数据安全吗 → 每家客户数据独立存放互相看不见，像独立保险柜；②AI 会不会乱说 → 只照公司资料回答，答不准就注明出处，拿不准自动转人工；③我不懂技术，装不了吧 → 一行代码复制粘贴，或顾问远程帮你装，不用改网站；④会不会乱扣费 → AI 答成功一次算一次，欢迎语和人工回复不收钱，后台随时看余额；⑤要不要专人维护 → 不用，上传资料后自动工作，有更新随时补充；⑥AI 和人工怎么配合 → AI 先接待，搞不定或客户点名要人时无缝转人工，聊过什么都知道。

- [ ] **Step 3: 构建验证**

Run: `npm run build:site`
Expected: 构建成功。

- [ ] **Step 4: Commit**

```bash
git add apps/site/index.html
git commit -m "feat(site): 技术优势区改写为担心安心问答"
```

### Task 4: 接入流程 + 价格区改写

**Files:**
- Modify: `apps/site/index.html`（`#onboarding` 约 471-500 行、`#pricing` 约 502-556 行）

**Interfaces:**
- Consumes: `data-pricing-*` 动态占位结构不变。
- Produces: 无。

- [ ] **Step 1: 改写 4 步流程**

必须传达：①留下你的信息（企业名、手机号）；②顾问回电确认，帮你开好账号（1 个工作日内）；③把资料给 AI：上传产品手册、价格表、常见问答，顾问帮你弄；④复制一行代码装到官网，开始接待（不懂技术顾问远程帮装）。突出"每一步都有顾问帮"。

- [ ] **Step 2: 改写价格区文案**

`data-pricing-*` 行结构与 hidden 逻辑不动，周边文案改人话：标题如「先免费试，好用再订阅」；计费原则三条改为：先体验再决定（开通就送试用次数）/ AI 答成功一次才计一次（欢迎语、留电话卡片、人工回复都不算）/ 用了多少、还剩多少，后台随时查，快用完自动提醒。pricing-features 四条同步通俗化。

- [ ] **Step 3: 构建验证**

Run: `npm run build:site`
Expected: 构建成功；产物 HTML 含 `data-pricing-trial` 等占位。

- [ ] **Step 4: Commit**

```bash
git add apps/site/index.html
git commit -m "feat(site): 接入流程与价格文案通俗化"
```

### Task 5: FAQ 三处同步改写

**Files:**
- Modify: `apps/site/index.html`（`<head>` 内 meta description 约 7-10 行、og:description 约 22-25 行、JSON-LD FAQ 约 48-100 行、`#faq` 区约 558-591 行）

**Interfaces:**
- Consumes: Global Constraints 禁用词清单。
- Produces: 页面 FAQ 六问与 JSON-LD 六问一一对应。

- [ ] **Step 1: 改写页面 FAQ 六问**

问题与答案全部人话化，问题本身用客户的话问（是什么 / 要不要改我网站 / 会不会乱说 / 怎么收费 / 怎么申请 / 能接多个网站吗），答案与 Global Constraints 事实基准一致且无禁用词。

- [ ] **Step 2: 同步 JSON-LD 与 meta**

JSON-LD 六个 Question 的 name/acceptedAnswer.text 与 Step 1 改后内容一致；`<meta name="description">` 与 og:description 改为通俗版（保留"AI 智能客服""7×24"等关键词）；keywords 整行不动。

- [ ] **Step 3: 构建验证 + 一致性检查**

Run: `npm run build:site`
Expected: 构建成功。
Run: `rg -o '"@type": "Question"' apps/site/index.html | wc -l` 与 `rg -c '<details' apps/site/index.html`
Expected: 两者均为 6。

- [ ] **Step 4: Commit**

```bash
git add apps/site/index.html
git commit -m "feat(site): FAQ、JSON-LD 与 meta 描述通俗化同步"
```

### Task 6: 申请板块 + footer + 全站校验

**Files:**
- Modify: `apps/site/index.html`（`#apply` 约 593-650 行、footer 约 653-694 行）

**Interfaces:**
- Consumes: 全部前序任务的锚点与结构。
- Produces: 全站改写完成，通过最终校验清单。

- [ ] **Step 1: 改写申请板块**

`apply-form` 表单字段、id、name 全部不动。周边文案强化行动冲动：标题与引导语突出「先免费试用，试了再决定」「顾问 1 个工作日内回电，帮你从头到尾弄好」；apply-points 三条改客户利益（不用改网站、不用懂技术 / 顾问全程帮你配置 / 不满意随时不继续）。提交按钮文案加强（如「免费申请试用」）。

- [ ] **Step 2: 改写 footer 品牌描述与链接文字**

footer 品牌描述一句人话版；「技术优势」链接文字改「安全省心」；其余链接锚点不变。

- [ ] **Step 3: 最终校验**

Run: `npm run build:site`
Expected: 构建成功。

Run: 动态占位完整性——改前记录基线后比对：
```bash
rg -c 'data-pricing-|data-service-phone|data-legal-entity|data-icp|data-admin-login|data-open-chat' apps/site/index.html
rg -c 'name="(company|siteName|contactName|phone)"' apps/site/index.html
```
Expected: 与改前计数一致（name= 4 个）。

Run: 锚点完整性：
```bash
for a in top features touchpoints advantages scenarios onboarding pricing faq apply compare; do rg -c "id=\"$a\"" apps/site/index.html >/dev/null && echo "$a ok"; done
```
Expected: 全部 ok（compare 为 Task 1 新增）。

Run: 禁用词清零（排除 ld+json 技术字段与 keywords meta）：
```bash
rg -n 'Shadow DOM|SSR|SSE|Hybrid RAG|多租户|HMAC|验签|pgvector|WebSocket|CNAME|TLS|Sitemap|流式' apps/site/index.html
```
Expected: 仅 `name="keywords"` 行（如含 FAQ帮助中心/人机协同不算命中，若 keywords 行无这些词则 0 命中）与 ld+json 技术字段内无命中；正文 0 命中。

Run: FAQ 一致性：
```bash
rg -o '"name": "[^"]+"' apps/site/index.html
```
Expected: 六问与页面 `<summary>` 标题逐条一致。

- [ ] **Step 4: Commit**

```bash
git add apps/site/index.html
git commit -m "feat(site): 申请板块与 footer 通俗化，完成全站文案校验"
```
