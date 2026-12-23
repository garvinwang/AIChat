# 宝马 4S 店模拟官网（智能客服联调站点）设计

> 日期：2026-12-23
> 状态：已批准
> 关联请求：根据 `docs/demo-data/bmw-4s/` 模拟数据，开发对应的模拟官网，用于在官网上测试该站点（`sk_bmw_baoyue_sh_01`）的智能客服功能。

## 意图与为什么

已完成一套宝马 4S 店接入 AIChat 的数据包（`docs/demo-data/bmw-4s/`，10 份数据文档 + 总览），定义了门店、车型、价格、金融、售后、FAQ、关键词、人设提示词、留电与 AOP 流程。现在需要一个**宿主官网**，把这些数据"展示出来"并**嵌入真实 AIChat 挂件**，以便端到端验证该站点的 AI 接待、RAG 引用、AOP 流程、留电卡与转人工。

选零依赖静态站点而不是新应用。**不固定端口**：开发完成后用 Python 自带 Web 服务器按指定端口启动（`prototype/bmw-4s/serve.py --port <端口> [--gateway <AIChat 网关地址>]`），由该脚本把 `/widget/` 与 `/api/` 反向代理到 AIChat 网关，页面同源加载真实挂件、零构建、零第三方依赖。站点域名白名单改为 `127.0.0.1` 与 `localhost`（按主机名匹配，任意端口），因此换端口无需改配置。

## 目标 / 非目标 / 反目标

**目标**
- 在 `prototype/bmw-4s/` 产出零依赖静态多页官网：首页、车型大全、价格与金融、售后保养与救援、门店与试驾预约、FAQ。
- 页面内容与 `docs/demo-data/bmw-4s/` 数据一致（车型/价格/金融/售后/门店/FAQ），视觉为宝马蓝白风格、桌面/移动端自适应。
- 提供 Python 启动脚本 `prototype/bmw-4s/serve.py`：用标准库 `http.server` 按 `--port` 指定端口启动，并可 `--gateway` 指定 AIChat 网关地址，把 `/widget/*`、`/api/*` 反向代理到网关（支持 SSE 流式响应）。
- 页面内不写死任何主机名/端口：页面链接用相对路径；挂件用 `/widget/omnidesk.js`、`/api/v1` 同源相对地址。
- 每个页面底部嵌入真实 AIChat 挂件 `omnidesk.js`，`data-site-key="sk_bmw_baoyue_sh_01"`。
- 页面内提供「问问小悦」类按钮，点击调起挂件（`window.OmniDesk.open()`），覆盖问报价、约试驾、算月供、查保养等测试场景。
- 对齐主动触发规则路由：`/models`、`/finance`、`/service`、`/models/ix1` 四条停留触发均可命中（后者由车型页 hash 详情路由 `models.html#/models/ix1` 提供，路径包含 `/models/ix1`）。
- 同步修正数据包：域名白名单加入 `127.0.0.1`、`localhost`（不写死端口）；`/models/ix1` 规则排在 `/models` 之前（挂件按配置顺序取首个路径子串命中）；并注明本地联调时后台「打开链接」快捷按钮需改指模拟站地址。

**非目标**
- 不做后端站点建站/数据导入脚本，不修改 AIChat 服务端代码与真实挂件源码。
- 不做离线 mock 挂件降级（`?widget=mock` 未选）。
- 不做真实表单提交/CRM 落库、在线支付、用户登录、CMS、多语言。
- 不改动现有 `prototype/` 其他页面与 `demo-site.*` 文件。

**反目标（做成这样就算失败）**
- 页面里写死 `127.0.0.1:8788` 或任何固定站点端口；换端口启动后不可用。
- 页面无法访问、挂件被域名白名单拦截，或 `/api/` 代理不支持 SSE 流式（对话整段才返回）。
- 页面硬编码与数据文档矛盾的车型/价格/政策。
- 引入框架、构建步骤或外部 CDN 依赖，破坏零构建特性。
- 使用真实挂件不存在的 SDK API（如 mock 版才有的 `setContext` / `showNudge`）导致报错。

## 约束

- 仅新增 `prototype/bmw-4s/` 下静态文件与 `serve.py`；不改现有 `infra/nginx` 配置。
- 真实挂件公开 API 仅有：`open()`、`openStandalone(opts)`、`close()`、`toggle()`、`reset()`、`identify(info)`、`setUser(info)`、`shutdown()`、`destroy()`、`status()`（见 `apps/widget/src/omnidesk.js`）。路由上下文由挂件自身通过页面 URL/History 钩子感知；多页站点每次整页加载会携带新 URL，无需手工同步。
- `serve.py` 仅使用 Python 3 标准库（`http.server`、`http.client`、`urllib.parse` 等），无额外 pip 依赖。
- 站点主题色 `#0066B1`；系统字体，不依赖外部字体/图片 URL（用内联 SVG / CSS 渐变），离线可看。
- 模拟数据中价格为示例，页面须带「以门店/官方为准」的提示。
- 域名白名单以主机名规则 `127.0.0.1`、`localhost` 放行任意端口（见 `apps/api/src/lib/site-origin.ts` 的 `matchesDomainRule`）。

## 方案（Approaches）

| 方案 | 说明 | 取舍 | 结论 |
|---|---|---|---|
| **A. 零依赖静态多页官网 + Python 启动脚本 + 真实挂件** | `prototype/bmw-4s/` 纯 HTML/CSS/JS + `serve.py`（指定 `--port`，代理 `/widget`、`/api` 到网关） | 指定端口启动、不固定端口，零构建，真实测 RAG/AOP/留电/转人工；需后端已建站并发布挂件 | ✅ 选中 |
| B. 离线 mock 演示站 | 复用 `prototype/omnidesk-embed.js` 假对话引擎并补宝马数据 | 不用后端即可演示，但非真实 AI，不走知识库/留电/线索，需维护两套数据 | 否决 |
| C. 独立 Vite/React SPA | 新建 `apps/bmw-site` 组件化官网 | 更像真实现代官网，但新增 workspace/依赖/构建/网关配置，对模拟测试过重 | 否决 |

## 已定决策（实施者的调用，请一并审阅）

1. **目录与路由**：`prototype/bmw-4s/`，页面文件为 `index.html`（首页）、`models.html`（车型大全）、`finance.html`（价格与金融）、`service.html`（售后保养与救援）、`store.html`（门店与试驾预约）、`faq.html`（FAQ）。共享 `assets/site.css`、`assets/site.js`。所有站内链接使用相对路径（如 `./models.html`），不出现绝对主机/端口。
   - **车型详情 hash 路由**：车型卡片可展开详情并写入 `location.hash = '#/models/<id>'`（至少覆盖 `#/models/ix1`），使挂件按「pathname + search + hash 子串匹配」命中 `/models/ix1` 主动触发规则；其他车型也用 `#/models/<id>` 详情路由。由于 `/models.html` 路径本身也含 `/models`，数据包规则必须把 `/models/ix1` 排在 `/models` 前。
   - **快捷按钮联调**：本地模拟站测试「打开链接」按钮前，需在 AIChat 后台把快捷按钮 URL 从 `https://www.bmwbaoyue.cn/...` 改成模拟站地址（`http://<访问地址>:<端口>/models.html`、`.../service.html`）；该后台改法写入 `docs/demo-data/bmw-4s/` 对应文档与页面说明。
2. **Python 启动脚本 `serve.py`**：
   - 参数：`--port <端口>`（必填，指定监听端口）、`--host <主机>`（默认 `127.0.0.1`）、`--gateway <AIChat 网关地址>`（例如 `http://127.0.0.1:8788`，也支持环境变量 `OMNIDESK_GATEWAY`；未提供时静态页面仍可看，`/widget`、`/api` 请求返回带提示的 502）。
   - 静态服务：以 `prototype/bmw-4s/` 为根目录；`/` 映射 `index.html`；正确的 MIME 类型；不暴露目录列表。
   - 反向代理：对 `/widget/*`、`/api/*` 转发到 `--gateway`（保留 method、路径、query、请求体与必要头，透传 `Origin`/`Referer`），响应按块流式写回并 flush（保证 `/api/v1/widget/chat/stream` 的 SSE 逐字输出不被缓冲）；上游不可达返回 502 文本。
   - 启动后打印访问地址示例：`http://127.0.0.1:<port>/`。
3. **挂件接入**：每页 `</body>` 前放 `<script async src="/widget/omnidesk.js" data-site-key="sk_bmw_baoyue_sh_01" data-api-base="/api/v1"></script>`（相对同源，经 `serve.py` 代理到网关）。页面内「问问小悦」按钮调用 `window.OmniDesk && window.OmniDesk.open()`，不传参数（真实 `open()` 不接受 prefill）；按钮仅做防御式调用，挂件未加载时不报错。
4. **内容来源**：全部内容从 `docs/demo-data/bmw-4s/01~10` 精简转写；车型分类（国产燃油 / 国产纯电 / 进口 / M）、价格与落地估算表、保养价格、救援电话、门店信息、FAQ 17 条均与数据包一致。不新增数据包里没有的价格/配置。
5. **页面交互**：
   - 首页：宝马蓝 hero、4 条推荐提问式入口（预约试驾/看车型/算月供/查保养）、车系亮点卡片、服务与门店概览、活动横幅。
   - 车型大全：分类筛选标签 + 车型卡片（名称/定位/关键参数/指导价区间/「问小悦」按钮）+ hash 详情展开。
   - 价格与金融：落地价估算表、金融方案表、月供测算示例、置换补贴、税费保险说明 + 「帮我算月供」按钮。
   - 售后：质保、保养周期/参考价、24h 救援、延保、官方认证二手车 + 「问保养/预约」按钮。
   - 门店与试驾：门店信息、营业时间、交通、试驾预约说明与须知；不做真实提交，表单按钮指向 `OmniDesk.open()`。
   - FAQ：分类筛选 + 手风琴展开，内容来自数据包 Q1–Q17；可带搜索框（客户端过滤）。
6. **样式**：宝马蓝 `#0066B1` + 深灰 `#262626` + 白/浅灰，响应式（≤900px 折叠导航/单列卡片），不依赖外部资源；不改现有 `demo-site.css`。
7. **FAQ 页可选**：输出 `FAQPage` JSON-LD，无额外依赖。

## 改动清单（落地范围）

- 新增 `prototype/bmw-4s/index.html`
- 新增 `prototype/bmw-4s/models.html`
- 新增 `prototype/bmw-4s/finance.html`
- 新增 `prototype/bmw-4s/service.html`
- 新增 `prototype/bmw-4s/store.html`
- 新增 `prototype/bmw-4s/faq.html`
- 新增 `prototype/bmw-4s/assets/site.css`
- 新增 `prototype/bmw-4s/assets/site.js`
- 新增 `prototype/bmw-4s/serve.py`（Python 标准库静态服务 + 反向代理，`--port` / `--gateway`）
- 修改 `docs/demo-data/bmw-4s/01-站点与品牌配置.md`（白名单改为 `127.0.0.1`、`localhost`；`/models/ix1` 规则置于 `/models` 之前）
- 修改 `docs/demo-data/bmw-4s/10-对话策略留电与AOP流程.md`（快捷按钮 URL 本地联调说明改为不固定端口）
- 修改 `docs/demo-data/bmw-4s/README.md`（白名单同步）
- （可选）`prototype/bmw-4s/assets/data.js` 或页面内联数据；不修改现有 prototype 文件与网关配置。

## 验证方式

1. 启动：`python3 prototype/bmw-4s/serve.py --port 9123 --gateway http://127.0.0.1:8788`（端口与网关按实际替换），打开 `http://127.0.0.1:9123/`，逐页检查无 404、无控制台报错、移动端宽度下布局正常。换一个端口（如 9124）重启确认同样可用（不依赖固定端口）。
2. 浏览器网络面板确认挂件请求经代理返回 200：`GET /widget/omnidesk.js`；`GET /api/v1/widget/bootstrap?siteKey=sk_bmw_baoyue_sh_01...`（站点已建且 Origin `127.0.0.1:9123` 命中的白名单规则 `127.0.0.1`）。
3. 点击各页「问问小悦」按钮能打开挂件；在对话框内验证：问 3系价格/落地、问试驾预约（AOP）、问保养、触发留电卡、要求转人工；确认流式回复逐字输出（SSE 未被代理缓冲）。
4. 主动触发路由验证：进入车型页并打开 `#/models/ix1` 详情，停留超过 20 秒弹出纯电车型迎宾话术；在 `/models`、`/finance`、`/service` 停留超过配置时长分别弹出对应话术。确认后台规则顺序为 `/models/ix1` 在 `/models` 前。
5. 将后台快捷按钮 URL 改为模拟站地址后，点击「打开链接」按钮能跳到对应的模拟站页面。
6. 若后端尚未建站：页面静态浏览正常，挂件 bootstrap 返回 404/invalid 属预期，并记录为前置条件。
7. `grep` 确认页面未引用 mock 版 `omnidesk-embed.js`、不存在的 SDK API，且站点文件中无写死的 `8788` / 固定端口。

## 留给实施者

- 具体 HTML/CSS 组件拆分、响应式断点细节、SVG 插画与配色微调。
- 车型卡片以表格还是卡片呈现、FAQ 搜索的 DOM 结构。
- 是否抽 `data.js` 以及静态写入 vs JS 渲染的取舍（优先无 JS 也可读）。
- `serve.py` 代理的具体实现（如 `ThreadingHTTPServer` + `http.client` 流式转发、Header 处理细节）。
