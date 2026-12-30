# 平台功能说明手册 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 编写单文件完整 Markdown 手册 `docs/17-平台功能说明手册.md`，按「系统 → 模块 → 页面 → 功能」覆盖平台运营、客户管理员/坐席和访客端触点，达到即查即用。

**Architecture:** 先建立手册骨架、写作约定与自动核对脚本（从 `apps/console/src/App.tsx` 提取全部路由并校验页面章节及模板小节存在），再按章节分批基于真实源码核对并编写内容，最后统一做角色/状态/排障一致性复核并提交。

**Tech Stack:** Markdown 单文件、Python 核对脚本（临时放在 `.superpowers` 工作区或仓库脚本，按计划执行）、现有 Console/Rust 源码与 `docs/13`、`docs/15`、`openspec/specs/*`。

**Spec:** `docs/superpowers/specs/2026-12-30-platform-feature-manual-design.md`

## Global Constraints

- 产物仅 `docs/17-平台功能说明手册.md`（如需要可加校验脚本），不修改应用代码、不重写 `docs/13-系统运行使用手册.md`。
- 四级组织：系统 → 模块 → 页面 → 功能；每个页面章节必须包含「页面定位与入口、可见角色与权限、页面结构说明、字段与列表项说明、操作步骤、状态与规则、关联功能、常见问题」。
- 角色标签固定：`[平台超管]`、`[平台运营]`、`[平台坐席]`、`[客户管理员]`、`[客户坐席]`、`[访客]`。
- 事实来源以当前代码为准：`apps/console/src/App.tsx`、`components/Layout.tsx`、`pages/*.tsx`、`apps/site/index.html`、`apps/console/src/pages/ApplyPage.tsx`、`rust/crates/smart-server/src/*.rs`。
- 不写已退役 CLI 发布/设备配对/在线部署/源码导出；不编造未实现按钮或功能；不写数据库 Schema/源码实现细节。
- 页面路径必须与 `App.tsx` 路由完全一致（21 条：`/login`、`/apply`、`/`、`/inbox`、`/leads`、`/analytics`、`/sites`、`/sandbox`、`/ai-providers`、`/prompts`、`/ai`、`/knowledge`、`/faqs`、`/keywords`、`/users`、`/customers`、`/customers/:tenantId`、`/applications`、`/platform-settings`、`/billing`、`/team`）。
- 不写死当前环境临时配置值；动态值写“以平台设置/页面当前配置为准”，代码固定默认值可写明。

## Review Focus

- 平台专属页面不能被写成客户管理员可操作；客户坐席不得被描述为可访问知识/站点/团队/计费页面；最后管理员保护、租户隔离等限制要明确写出。（Task 2/3/4/6 校验）
- 已退役的 `CLI 发布`、`/cli`、`smart web deploy` 等不能作为可用功能出现。（Task 1/6 grep 校验）
- 每个路由在手册中有且只有对应页面章节，且都有统一模板的 8 个小节，不能只在目录或索引里出现过。（Task 1 核对脚本）
- 关键状态与错误码（`SITE_PAUSED`、`SUBSCRIPTION_REQUIRED`、`PASSWORD_CHANGE_REQUIRED`、`ACTIVATION_DISABLED`、`ORIGIN_NOT_ALLOWED`、订单/申请/线索状态）必须准确描述触发条件与处理结果。（Task 2/4/5/6 校验）
- 官网、`/apply`、挂件嵌入代码、域名白名单、`data-site-key`/`data-api-base` 的说明必须与实际一致，能直接复制使用。（Task 5/6 校验）

---

### Task 1: 手册骨架、约定与覆盖核对脚本

**Files:**
- Create: `docs/17-平台功能说明手册.md`
- Create: `.superpowers/manual/check_manual.py`（校验脚本，最终可作为内部工具保留或移出提交范围）

**Interfaces:**
- Consumes: `apps/console/src/App.tsx` 路由列表、`docs/superpowers/specs/2026-12-30-platform-feature-manual-design.md`
- Produces: 手册第 0–2 章完整内容；`check_manual.py` 可提取路由并校验页面章节及 8 个模板小节

- [ ] **Step 1: 写核对脚本并让其失败**

`check_manual.py` 逻辑：
- 从 `apps/console/src/App.tsx` 用正则提取 `Route path="..."` 集合（排除 `*`）。
- 读取 `docs/17-平台功能说明手册.md`，先断言文件存在。
- 对每个路由（去掉 `:param` 匹配页面标题中的路由文本，例如 `/customers/:tenantId` 原样匹配），断言存在以 `### ` 开头的页面章节标题包含该路由。
- 每个页面章节到下一个 `##/###` 前的内容必须包含 8 个小节关键字：`页面定位与入口`、`可见角色与权限`、`页面结构说明`、`字段与列表项说明`、`操作步骤`、`状态与规则`、`关联功能`、`常见问题`。
- 断言不存在 `smart web deploy`、`/cli` 作为可用功能标题（允许“当前产品不提供 CLI 发布”说明句）。
Run: `python3 .superpowers/manual/check_manual.py`
Expected: FAIL（文件不存在或缺失路由/小节）。

- [ ] **Step 2: 创建手册第 0–2 章**

`docs/17-平台功能说明手册.md` 包含：
- 文档标题与说明（适用对象、版本日期、事实来源）。
- 完整目录（按设计文档 §5 结构，带锚点链接）。
- 第 0 章：适用对象与阅读方式、文档约定、快速索引（按角色找页面 / 按任务找操作 / 按路径找章节）。
- 第 1 章：系统定位与核心能力；角色与权限矩阵（5 个角色 × 功能模块/页面可见性 + 写权限 + 说明）；入口与域名说明（管理台、官网 `ics.mychat.online`、内置 `/apply`、`/widget/smart.js`、`/chat/:siteKey`、FAQ 门户）；核心概念与术语表；页面路径总索引（21 个路由）；状态字典（站点、订阅/账期、订单、申请、线索、会话、AI 运行状态）。
- 第 2 章：登录页与登录流程；首次登录强制改密；账号安全与密码修改；忘记密码与账号开通说明。

- [ ] **Step 3: 运行脚本检查当前阶段**

Run: `python3 .superpowers/manual/check_manual.py`
Expected: 仍 FAIL，但失败项只剩未编写的第 3–5 章路由章节（无“文件不存在”错误）。

- [ ] **Step 4: Commit**

```bash
git add docs/17-平台功能说明手册.md
git commit -m "docs(manual): add platform manual skeleton and overview chapters"
```

---

### Task 2: 第 3 章 平台运营视角

**Files:**
- Modify: `docs/17-平台功能说明手册.md`

**Interfaces:**
- Consumes: `apps/console/src/pages/CustomersPage.tsx`、`CustomerDetailPage.tsx`、`ApplicationsPage.tsx`、`PlatformSettingsPage.tsx`、`UsersPage.tsx`、`AiProvidersPage.tsx`、`rust/crates/smart-server/src/saas.rs`、`billing.rs`、`auth.rs` 等实现
- Produces: 3.1–3.7 全部页面章节（含 `/customers`、`/customers/:tenantId`、`/applications`、`/platform-settings`、`/users`、`/ai-providers`）及平台运营典型工作流

- [ ] **Step 1: 阅读页面实现并列出控件/字段/接口**

逐页阅读上述 `pages/*.tsx` 与后端对应接口，记录：页面标签/筛选/按钮/弹窗/表格列/分支条件和错误提示，以实际代码为准，不凭旧文档猜测。

- [ ] **Step 2: 编写 3.1–3.4 客户运营页面**

按统一模板写：
- `/customers`：筛选（状态、预警、搜索）、列表字段、15 秒轮询、进入详情、手动录入并开通入口（按实际页面）。
- `/customers/:tenantId`：订阅与账期、订单操作（代登记付款/确认到账/取消）、趋势、遥测、成员与重置密码、暂停/恢复、额度调整、对账、条款修改、审计/备注。
- `/applications`：状态筛选/计数、搜索、列表字段、详情抽屉、沟通记录/标记已联系、确认开通字段与校验、结果一次性弹窗（复制话术）、拒绝。
- `/platform-settings`：基础设置、收款码上传约束、官网申请表单与 `/apply`、暂停策略与文案、`SAAS_ACTIVATION_ENABLED` 提示。

- [ ] **Step 3: 编写 3.5–3.7 平台运维、模型配置与工作流**

写 `/users`、`/ai-providers`（供应商增删改/密钥密文/测试连接/拉取模型/场景路由，以实际页面能力为准）以及平台运营典型工作流：申请开通、手动开通、续费确认到账、暂停恢复、额度调整、对账、密码重置、条款修改。

- [ ] **Step 4: 核对脚本并提交**

Run: `python3 .superpowers/manual/check_manual.py`
Expected: 第 3 章路由章节通过，剩余失败只属于第 4–5 章。

```bash
git add docs/17-平台功能说明手册.md
git commit -m "docs(manual): document platform operations modules"
```

---

### Task 3: 第 4 章 客户管理员与坐席视角（上）

**Files:**
- Modify: `docs/17-平台功能说明手册.md`

**Interfaces:**
- Consumes: `apps/console/src/pages/OverviewPage.tsx`、`AnalyticsPage.tsx`、`InboxPage.tsx`、`LeadsPage.tsx`、`SitesPage.tsx`、`SandboxPage.tsx`
- Produces: 4.1–4.6 页面章节（`/`、`/analytics`、`/inbox`、`/leads`、`/sites`、`/sandbox`）

- [ ] **Step 1: 阅读页面实现并核对角色**

确认客户坐席与客户管理员在总览/质检/会话/线索/站点/沙盒的可见性与可操作项（以 `Layout.tsx` 与页面内角色判断为准）。

- [ ] **Step 2: 编写 4.1–4.4**

- `/` 总览看板：指标、趋势、健康分、未留资诊断、三步上线清单、快捷入口、站点切换影响。
- `/analytics` 质检分析：实际标签/筛选/图表/缺口/洞察能力。
- `/inbox` 会话协同：筛选、会话列表、消息流、接管/交还、回复/内部备注、AI Copilot、引用/置信度、线索卡、FAQ 提炼、历史与质检、实时更新。
- `/leads` 线索管理：筛选、列表、详情编辑、AI 清洗/批量清洗、手动录入、AI 文本解析、导出、删除/合并/状态流转（按实际页面）。

- [ ] **Step 3: 编写 4.5–4.6**

- `/sites` 站点接入：站点列表/切换、模板新增、各配置 Tab（品牌/嵌入/域名白名单/FAQ/独立对话页/提示词/快速按钮/诊断安全）、嵌入代码与独立页 URL、允许域名、HMAC 轮换、FAQ/独立对话域名绑定验证、安全删站、示例站点初始化。
- `/sandbox` 嵌入沙盒：预览/调试/上下文/不计费说明。

- [ ] **Step 4: 核对脚本并提交**

Run: `python3 .superpowers/manual/check_manual.py`
Expected: 第 4 章上路由章节通过。

```bash
git add docs/17-平台功能说明手册.md
git commit -m "docs(manual): document customer console core pages"
```

---

### Task 4: 第 4 章 客户管理员与坐席视角（下）

**Files:**
- Modify: `docs/17-平台功能说明手册.md`

**Interfaces:**
- Consumes: `apps/console/src/pages/KnowledgePage.tsx`、`FaqsPage.tsx`、`KeywordsPage.tsx`、`PromptsPage.tsx`、`AiOpsPage.tsx`、`BillingPage.tsx`、`TeamPage.tsx`、PromptEvolution 组件
- Produces: 4.7–4.11 页面章节（`/knowledge`、`/faqs`、`/keywords`、`/prompts`、`/ai`、`/billing`、`/team`）与客户典型工作流

- [ ] **Step 1: 编写 4.7 知识中心**

`/knowledge` 知识管理（上传类型/大小、网页/API/FAQ 来源、解析与向量化、重建、作用域、删除）；`/faqs` FAQ 中心（文档台账、待审核修订、发布/下架、自动沉淀设置、AI 查重日志）；`/keywords` 关键词库。

- [ ] **Step 2: 编写 4.8 智能配置**

`/prompts` 提示词管理（模板/站点副本/版本/联调/留资话术建议与 AB 回测/采纳/拒绝/回滚）；`/ai` 流程护栏（流程/触发/动作/优先级/启停/测试）。

- [ ] **Step 3: 编写 4.9–4.11 客户自助与工作流**

`/billing` 用量与续费（状态/额度/到期、账期用量、订单、收款码、报告付款、订单历史、暂停横幅）；`/team` 团队成员（角色、添加、停用、重置密码、最后管理员保护）；客户侧典型工作流（首次改密与三步上线、知识/FAQ 维护、留资转化、人工接管、续费）。

- [ ] **Step 4: 核对脚本并提交**

Run: `python3 .superpowers/manual/check_manual.py`
Expected: 第 4 章全部路由章节通过。

```bash
git add docs/17-平台功能说明手册.md
git commit -m "docs(manual): document knowledge, AI config, billing and team pages"
```

---

### Task 5: 第 5 章 访客端触点与官方入口

**Files:**
- Modify: `docs/17-平台功能说明手册.md`

**Interfaces:**
- Consumes: `apps/site/index.html`、`apps/site/src/*.ts`、`apps/console/src/pages/ApplyPage.tsx`、`apps/widget/src/smart.js`、`chat-page.js`、`apps/faq-portal/themes/default/*`、`rust/crates/smart-server/src/chat_page_render.rs`、`faq_public.rs`、`faq_portal.rs`
- Produces: 5.1–5.5 访客端章节（含 `/apply` 页面章节）

- [ ] **Step 1: 编写 5.1–5.2 官方官网与 `/apply`**

5.1 官网：页面分区/导航/锚点、在线咨询按钮与挂件加载逻辑、价格动态字段、申请表单、成功/错误/不可用提示、域名与公网前提、SEO/备案可选配置、移动端。
5.2 `/apply`（`ApplyPage.tsx`）：字段、提交路径、错误、成功面板、与官网申请共同队列（按统一模板，路由标题含 `/apply`）。

- [ ] **Step 2: 编写 5.3–5.5 挂件、独立对话页、FAQ 门户**

5.3 挂件：标准 `<script async src=... data-site-key=... data-api-base=...>` 嵌入代码、属性/放置位置/Shadow DOM/域名白名单/JS API（按 `smart.js` 暴露的 `window.Smart` 接口核实）/SPA 与 CSP/排障表。
5.4 独立对话页：`/chat/:siteKey`、双栏布局、流式、留资条、快捷按钮、接力、域名绑定、`noindex`。
5.5 FAQ 门户：`/faq`、`/faq/site/:siteKey`、列表/分类/标签/详情/sitemap、反馈、主题/独立域名、SEO。

- [ ] **Step 3: 核对脚本并提交**

Run: `python3 .superpowers/manual/check_manual.py`
Expected: 所有 21 条路由章节及 8 小节通过，仅剩禁词检查（若尚未清理）通过。

```bash
git add docs/17-平台功能说明手册.md
git commit -m "docs(manual): document visitor touchpoints and public entry pages"
```

---

### Task 6: 第 6 章 配置参考与排障、最终一致性复核

**Files:**
- Modify: `docs/17-平台功能说明手册.md`

**Interfaces:**
- Consumes: 前 1–5 章内容、`rust/crates/smart-server/src/widget.rs`、`widget_lead.rs`、`site_origin.rs`、`release_assets.rs`、`billing.rs`、`docs/13`、`docs/15`
- Produces: 第 6 章（6.1–6.6）与最终校验通过的完整手册

- [ ] **Step 1: 编写第 6 章**

6.1 嵌入代码与域名白名单（`data-site-key`/`data-api-base`、`allowed_domains`、CSP、代理/网关）；6.2 申请表单与官网站点（`applySiteId`、`OFFICIAL_SITE_HOST` 自动加白、`SAAS_ACTIVATION_ENABLED`、表单限流）；6.3 计费/额度/暂停/续费规则速查；6.4 常见错误与排障表（401/403/404/429、`SITE_PAUSED`、`SUBSCRIPTION_REQUIRED`、`PASSWORD_CHANGE_REQUIRED`、`ACTIVATION_DISABLED`、`ORIGIN_NOT_ALLOWED`、文件格式/大小、域名验证、挂件不显示/接口 500 代理等）；6.5 端到端文本流程图/表格；6.6 文档维护核对清单与变更记录。

- [ ] **Step 2: 全量一致性复核**

逐项核对：
- 权限描述与 `Layout.tsx`/`RequireRole`/后端权限一致；
- 页面按钮/字段/状态值与源码一致（抽查每页至少 5 个控件）；
- 无已退役 CLI 可用功能描述；
- 第 0 章路径索引、角色速查表、状态字典与各章一致；
- 目录/锚点链接名称与标题对应。

Run: `python3 .superpowers/manual/check_manual.py`
Expected: PASS（所有路由章节、8 小节、禁词检查通过）。

Run:
```bash
git diff --stat
```
Expected: 仅修改 `docs/17-平台功能说明手册.md`（如有校验脚本则按约定处理），不触碰应用代码。

- [ ] **Step 3: Commit**

```bash
git add docs/17-平台功能说明手册.md
git commit -m "docs(manual): add configuration troubleshooting and finalize platform manual"
```
