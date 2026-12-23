# 宝马 4S 店模拟官网 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 `prototype/bmw-4s/` 产出一个零依赖静态多页宝马 4S 官网，用 Python 按指定端口启动并代理 AIChat 挂件与 API，用于测试站点 `sk_bmw_baoyue_sh_01` 的真实智能客服。

**Architecture:** 6 个静态 HTML 页面（共享 `assets/site.css` + `assets/site.js`）展示 `docs/demo-data/bmw-4s/` 的模拟数据；每页加载同源 `/widget/omnidesk.js`（`data-site-key="sk_bmw_baoyue_sh_01"`）。`serve.py` 用 Python 标准库 `http.server` 做静态服务，并把 `/widget/*`、`/api/*` 反向代理到 `--gateway` 指定的 AIChat 网关（流式透传 SSE）。

**Tech Stack:** 纯 HTML/CSS/原生 JS；Python 3 标准库（`http.server` / `http.client` / `unittest`）。

**Spec:** `docs/superpowers/specs/2026-12-23-bmw-4s-simulated-site-design.md`

## Global Constraints

- 站点文件（HTML/CSS/JS/`serve.py`）中不写死任何主机端口（无 `8788`、无 `127.0.0.1:<port>`）；站内链接全部相对路径，挂件用 `/widget/omnidesk.js` 与 `/api/v1`。
- 只使用真实挂件存在的 API：`window.OmniDesk.open()`；禁止引用 mock 版 `omnidesk-embed.js` 或 `setContext`/`showNudge`。
- 每页 `</body>` 前必须有：`<script async src="/widget/omnidesk.js" data-site-key="sk_bmw_baoyue_sh_01" data-api-base="/api/v1"></script>`。
- `serve.py`：`--port` 必填；`--host` 默认 `127.0.0.1`；`--gateway` 或环境变量 `OMNIDESK_GATEWAY`；仅标准库；代理必须流式 flush。
- 页面内容必须与 `docs/demo-data/bmw-4s/01~10` 一致（车型、价格、金融、售后、门店、FAQ 17 条），并带「模拟示例，以门店/官方为准」提示。
- 主题色 `#0066B1`；响应式；无外部字体/图片/CDN 资源。
- 测试命令：`python3 -m unittest discover -s prototype/bmw-4s/tests -v`（不得引入 pip 依赖）；JS 语法检查：`node --check prototype/bmw-4s/assets/site.js`。

## Review Focus

1. `/api/v1/widget/chat/stream` 经代理必须边收边发（首块在上游结束前到达浏览器），不能整段缓冲。
2. 换任意端口启动（如 9123/9124）后页面、挂件、API 仍可用：Origin `http://127.0.0.1:<port>` 与 `localhost:<port>` 都能命中白名单 `127.0.0.1` / `localhost`。
3. `--gateway` 未配置或上游不可达时：静态页面仍可浏览，`/widget/*`、`/api/*` 返回带 `--gateway` 提示的 502，而不是崩溃。
4. `models.html#/models/ix1` 既要展开 iX1 详情，又要让挂件按 URL 子串命中 `/models/ix1` 主动触发规则（规则顺序 `/models/ix1` 在 `/models` 前）。
5. 后台规则未导入/站点未建时页面不报错；挂件 bootstrap 404 属预期，DOM 里「问问小悦」按钮点击不抛异常。

---

### Task 1: Python 启动脚本 `serve.py`（静态服务 + 流式反向代理）

**Files:**
- Create: `prototype/bmw-4s/serve.py`
- Test: `prototype/bmw-4s/tests/test_serve.py`

**Interfaces:**
- `serve.py` 提供：
  - `make_server(host: str, port: int, gateway: str | None, directory: str | None = None) -> http.server.ThreadingHTTPServer`：`directory` 默认脚本同目录；`gateway` 为 AIChat 网关根地址（如 `http://127.0.0.1:8788`）或 `None`。
  - `main(argv: list[str] | None = None) -> int`：解析 `--port`（required, int）、`--host`（default `127.0.0.1`）、`--gateway`（default `None`，回退 `os.environ.get("OMNIDESK_GATEWAY")`），启动并打印 `http://<host>:<port>/`。
  - `SiteRequestHandler(http.server.SimpleHTTPRequestHandler)`：路径以 `/widget/` 或 `/api/` 开头走代理，其余走静态。
- Consumes: 无（首任务）。
- Produces: `make_server()` 供测试使用；命令行启动方式供后续任务与用户使用。

- [ ] **Step 1: 写失败的测试 `prototype/bmw-4s/tests/test_serve.py`**

使用 `unittest`、临时目录作静态根、`ThreadingHTTPServer(("127.0.0.1", 0), ...)` 起临时端口；假上游 `BaseHTTPRequestHandler` 用 `protocol_version = "HTTP/1.0"`（无 Content-Length 时以连接关闭界定 SSE 结束）。测试至少包含：

```python
class ServeTests(unittest.TestCase):
    def test_static_index_served(self):
        # temp dir 下 index.html 含 "<title>BMW</title>"
        # 启动 make_server("127.0.0.1", 0, None, directory=tmp)
        # GET / -> 200 且 body 含 "<title>BMW</title>"

    def test_proxy_passes_path_query_and_origin(self):
        # 假上游记录 self.path 与 self.headers["Origin"]
        # GET /api/v1/widget/bootstrap?siteKey=sk_bmw_baoyue_sh_01 + Origin: http://127.0.0.1:9123
        # 断言响应 200/body 等于上游 body，且上游收到完整 path+query 与原 Origin

    def test_sse_streams_before_upstream_finishes(self):
        # 假上游 /api/v1/widget/chat/stream: 发 200 + text/event-stream，写 "data: first\n\n" 并 flush，
        # 然后 server.release.wait(5)，再写 "data: second\n\n"
        # 客户端用 raw socket 发请求，循环 recv 直到出现 b"data: first"（若代理缓冲则会阻塞超时）
        # 出现后 set release，再读完剩余内容，断言含 b"data: second"

    def test_missing_gateway_returns_502_hint(self):
        # make_server(..., gateway=None)；GET /widget/omnidesk.js -> 502，body 含 "--gateway"

    def test_unreachable_gateway_returns_502(self):
        # gateway="http://127.0.0.1:1"；GET /api/v1/widget/bootstrap -> 502 且服务不退出
```

- [ ] **Step 2: 运行测试确认失败**

Run: `python3 -m unittest discover -s prototype/bmw-4s/tests -v`
Expected: FAIL（`ModuleNotFoundError: ... serve` 或导入失败）

- [ ] **Step 3: 实现 `prototype/bmw-4s/serve.py`**

要点：
- `argparse`：`--port required=True, type=int`；`--host default="127.0.0.1"`；`--gateway default=None`。
- `SimpleHTTPRequestHandler` 子类：禁目录列表（实现 `list_directory` 抛 404）；`directory` 由 `functools.partial` 传入。
- 代理：`urllib.parse.urlsplit(gateway)` → `HTTPConnection/HTTPSConnection(host, port)`；复制请求头（跳过 hop-by-hop：`Connection`、`Keep-Alive`、`Proxy-*`、`TE`、`Trailer`、`Transfer-Encoding`、`Upgrade`），`Host` 改为上游 `netloc`，保留 `Origin`/`Referer`；POST 等按 `Content-Length` 读 body 转发；`timeout=60`。
- 响应：`send_response(status)`，复制响应头（跳过 hop-by-hop 与 `Transfer-Encoding`），循环 `resp.read1(4096)` → `self.wfile.write(chunk)` → `self.wfile.flush()`；`HEAD` 不写 body；异常/超时/无 gateway → `send_response(502)` 文本包含 `--gateway` 提示。
- `make_server` 用 `http.server.ThreadingHTTPServer((host, port), partial(SiteRequestHandler, directory=dir, gateway=gateway))`；`protocol_version` 保持默认 HTTP/1.0（close 界定流式结尾）。
- `main()` 启动 `serve_forever()`，`KeyboardInterrupt` 时优雅 `server_close()` 返回 0。

- [ ] **Step 4: 运行测试确认通过**

Run: `python3 -m unittest discover -s prototype/bmw-4s/tests -v`
Expected: 5 个测试 PASS

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/serve.py prototype/bmw-4s/tests/test_serve.py
git commit -m "feat(bmw-4s-site): add python static server with streaming gateway proxy"
```

---

### Task 2: 站点骨架、共享样式/脚本与首页 `index.html`

**Files:**
- Create: `prototype/bmw-4s/index.html`
- Create: `prototype/bmw-4s/assets/site.css`
- Create: `prototype/bmw-4s/assets/site.js`
- Test: `prototype/bmw-4s/tests/test_site_content.py`

**Interfaces:**
- 所有页面共享页面骨架：`<header class="site-header">`（品牌 + `<nav class="site-nav">` 六个相对链接 + 移动端导航按钮 `[data-nav-toggle]`）、`<main class="container">`、`<footer class="site-footer">`、末尾挂件脚本。
- 共用交互（写在 `site.js`，委托监听）：
  - 点击 `[data-open-chat]` → `window.OmniDesk && window.OmniDesk.open()`（try/catch 防御）；
  - 点击 `[data-nav-toggle]` → 切换 `<body class="nav-open">`；
  - 首页无其它必须 JS（无 JS 也完整可读）。
- CSS 令牌：`--bmw-blue:#0066B1; --bmw-ink:#262626;`，含 header/nav/hero/card/table/footer 基础样式，`@media (max-width:900px)` 折叠导航与单列布局。
- Consumes: Task 1 的 `serve.py`（测试用 `make_server` 访问 `/`）。
- Produces: 其他页面复用的 class 名（`.site-header`、`.site-nav`、`.container`、`.card`、`.table-wrap`、`.site-footer`、`.btn`、`.data-open-chat` 约定）以及 `site.js` 交互约定。

- [ ] **Step 1: 在 `tests/test_site_content.py` 写首页/骨架断言（先失败）**

```python
ROOT = Path(__file__).resolve().parents[1]

def read(name): return (ROOT / name).read_text(encoding="utf-8")

def test_widget_embed_and_no_hardcoded_port():
    html = read("index.html")
    assert 'src="/widget/omnidesk.js"' in html
    assert 'data-site-key="sk_bmw_baoyue_sh_01"' in html
    assert 'data-api-base="/api/v1"' in html
    assert "8788" not in html and "127.0.0.1" not in html

def test_home_nav_and_sections():
    html = read("index.html")
    for href in ["./index.html", "./models.html", "./finance.html", "./service.html", "./store.html", "./faq.html"]:
        assert href in html
    for text in ["上海宝悦", "试驾", "3系", "5系", "X3", "iX1", "年终回馈", "模拟示例"]:
        assert text in html

def test_shared_assets_exist():
    assert (ROOT / "assets/site.css").is_file()
    assert (ROOT / "assets/site.js").is_file()
    assert "--bmw-blue:#0066B1" in read("assets/site.css").replace(" ", "")
    js = read("assets/site.js")
    assert "window.OmniDesk" in js and "open()" in js  # 防御式调用，挂件缺失不抛错
```

- [ ] **Step 2: 运行测试确认失败**

Run: `python3 -m unittest discover -s prototype/bmw-4s/tests -v`
Expected: FAIL（文件不存在）

- [ ] **Step 3: 实现 `assets/site.css`、`assets/site.js` 与 `index.html`**

- `index.html` 结构：header/nav → hero（「上海宝悦 · BMW 4S 中心」、副标题、主 CTA「预约试驾」/「看车型」、4 条入口：预约试驾 / 车型大全 / 算月供 / 查保养）→ 车型亮点卡片（3系、5系、X3、iX1 等，取自 `03`）→ 服务概览（销售/金融/置换/售后/救援）→ 年终回馈活动横幅 → 门店概览 → 底部说明「本网站为模拟示例，价格与政策以门店/官方为准」。
- 所有页面链接相对路径；不写绝对主机/端口。
- `site.js` 用 IIFE；实现 `[data-open-chat]` 委托调用 `window.OmniDesk.open()`，`[data-nav-toggle]` 切换 `document.body.classList.toggle('nav-open')`。
- 每页末尾放挂件脚本标签（见 Global Constraints）。

- [ ] **Step 4: 运行测试与 JS 语法检查**

Run: `python3 -m unittest discover -s prototype/bmw-4s/tests -v` → PASS
Run: `node --check prototype/bmw-4s/assets/site.js` → exit 0

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/index.html prototype/bmw-4s/assets/site.css prototype/bmw-4s/assets/site.js prototype/bmw-4s/tests/test_site_content.py
git commit -m "feat(bmw-4s-site): add site shell, shared assets and homepage"
```

---

### Task 3: 车型大全页 `models.html`（筛选 + `#/models/ix1` 详情路由）

**Files:**
- Create: `prototype/bmw-4s/models.html`
- Modify: `prototype/bmw-4s/assets/site.css`（筛选标签/车型卡片/详情样式）
- Modify: `prototype/bmw-4s/assets/site.js`（车型筛选 + hash 详情路由）
- Modify: `prototype/bmw-4s/tests/test_site_content.py`

**Interfaces:**
- 筛选控件：`button[data-model-filter="all|domestic-fuel|domestic-ev|import-fuel|import-ev|m"]`；卡片 `article[data-model-card][data-model-category][data-model-id]`；高亮 class `is-active`，隐藏 class `is-hidden`。
- 详情路由：卡片内链接/按钮 `href="#/models/<id>"`；详情容器 `[data-model-detail]`（用 `<details>` 或展开块）；`#/models/ix1` 对应卡片 `data-model-id="ix1"`。`site.js` 监听 `load` 与 `hashchange`，解析 `#/models/<id>`，展开并 `scrollIntoView({block:'center'})`。
- Consumes: Task 2 的骨架/class/`site.js` 模式。
- Produces: 车型 id 命名（至少 `ix1`），供 FAQ/首页/其他页面链接使用。

- [ ] **Step 1: 在 `tests/test_site_content.py` 加断言（先失败）**

```python
def test_models_page_categories_and_ix1_route():
    html = read("models.html")
    for t in ["国产", "纯电", "进口", "M 高性能", "3系", "5系", "X5", "iX1", "i3", "i5", "M2", "M3"]:
        assert t in html
    assert 'data-model-id="ix1"' in html
    assert '#/models/ix1' in html or '#/models/<id>' in read("assets/site.js")
    assert 'data-model-filter="domestic-ev"' in html
    assert "8788" not in html and "127.0.0.1" not in html
```

- [ ] **Step 2: 运行测试确认失败** → FAIL（`models.html` 不存在）

- [ ] **Step 3: 实现 `models.html` 与 JS/CSS 增量**

- 完整转写 `03-车型与配置大全.md` 的 3.0–3.5 车系数据：国产燃油（2系四门、3系、5系、X1、X3、X5）、国产纯电（i3、iX1、i5、全新 iX3 敬请期待）、进口燃油、进口纯电（i4、i5 M60、i7、iX）、M 性能（M2、M3、M4、M5、M8、XM）；每卡含定位/关键参数/指导价区间/适合人群/「问问小悦」(`data-open-chat`) 按钮。
- 至少 iX1 卡片写 `data-model-id="ix1"`，其余车型各给唯一 `data-model-id`（如 `3-series`、`5-series`、`i3`、`i5`、`ix`、`m3`、`m4` 等）。
- `site.js` 新增：
  - `applyModelFilter(cat)`：切换按钮 `is-active`，按 `data-model-category` 切换卡片 `is-hidden`（`all` 全显）。
  - `openModelFromHash()`：`location.hash` 匹配 `^#/models/([a-z0-9-]+)$` 时定位卡片、展开 detail、滚动；无匹配不做任何事。
- 页面顶部说明指导价为模拟示例。

- [ ] **Step 4: 运行全部测试 + JS 检查** → PASS / exit 0

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/models.html prototype/bmw-4s/assets/site.css prototype/bmw-4s/assets/site.js prototype/bmw-4s/tests/test_site_content.py
git commit -m "feat(bmw-4s-site): add models catalog with filter and hash detail routes"
```

---

### Task 4: 价格与金融页 `finance.html`

**Files:**
- Create: `prototype/bmw-4s/finance.html`
- Modify: `prototype/bmw-4s/tests/test_site_content.py`

**Interfaces:**
- 消费 Task 2 骨架与 Task 3 的车型命名/链接；无新 JS 接口。
- 数据表行来自 `04-价格与金融方案.md`：落地估算 7 行、金融方案 4 行、月供示例 3 行、置换补贴/保险/上牌。

- [ ] **Step 1: 加测试断言（先失败）**

```python
def test_finance_page_tables():
    html = read("finance.html")
    for t in ["指导价", "落地", "325Li", "29.99", "525Li", "36.99", "悦贷", "悦享", "0 首付", "置换补贴", "购置税", "保险", "模拟示例"]:
        assert t in html
    assert "8788" not in html and "127.0.0.1" not in html
```

- [ ] **Step 2: 运行测试确认失败** → FAIL

- [ ] **Step 3: 实现 `finance.html`**

- 价格口径说明 + 合规提示（AI/页面不承诺最终成交价，以书面报价单为准）。
- 4.2 主力车型落地价估算表（7 行）；4.3 金融方案表（悦贷/悦贷长期低息/悦享弹性尾款/纯电专项）+ 月供测算示例（3 行）；4.4 置换补贴表；4.5 保险与上牌；4.6 可点击「帮我算月供」「问优惠」(`data-open-chat`) 按钮。
- 表格外层 `.table-wrap` 保证移动端横向滚动。

- [ ] **Step 4: 运行全部测试** → PASS

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/finance.html prototype/bmw-4s/tests/test_site_content.py
git commit -m "feat(bmw-4s-site): add pricing and finance page"
```

---

### Task 5: 售后保养与救援页 `service.html`

**Files:**
- Create: `prototype/bmw-4s/service.html`
- Modify: `prototype/bmw-4s/tests/test_site_content.py`

**Interfaces:** 消费 Task 2 骨架；无新 JS 接口。

- [ ] **Step 1: 加测试断言（先失败）**

```python
def test_service_page_content():
    html = read("service.html")
    for t in ["3 年", "10 万公里", "8 年", "16 万公里", "机油", "900", "1,400", "400-188-8888", "延保", "官方认证二手车", "12 个月", "问保养"]:
        assert t in html
    assert "8788" not in html and "127.0.0.1" not in html
```

- [ ] **Step 2: 运行测试确认失败** → FAIL

- [ ] **Step 3: 实现 `service.html`**

- 转写 `05-售后保养与救援.md` 5.1–5.7：质保表、保养周期/参考价表、保养套餐、钣喷、24h 救援（`tel:4001888888` 链接）、延保与增值服务、官方认证二手车标准、常见售后口径。
- 提供「问保养」「预约售后」( `data-open-chat`) 按钮。

- [ ] **Step 4: 运行全部测试** → PASS

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/service.html prototype/bmw-4s/tests/test_site_content.py
git commit -m "feat(bmw-4s-site): add after-sales and rescue page"
```

---

### Task 6: 门店与试驾预约页 `store.html`

**Files:**
- Create: `prototype/bmw-4s/store.html`
- Modify: `prototype/bmw-4s/tests/test_site_content.py`

**Interfaces:** 消费 Task 2 骨架；无新 JS 接口；预约 CTA 用 `data-open-chat`（不提交任何后端表单）。

- [ ] **Step 1: 加测试断言（先失败）**

```python
def test_store_page_content():
    html = read("store.html")
    for t in ["川沙路 5555 号", "021-6888 6666", "021-6888 7777", "8:30", "19:30", "8:00", "18:00", "静安", "虹桥", "预约试驾", "驾驶证", "模拟示例"]:
        assert t in html
    assert "8788" not in html and "127.0.0.1" not in html
```

- [ ] **Step 2: 运行测试确认失败** → FAIL

- [ ] **Step 3: 实现 `store.html`**

- 转写 `01`/`02` 门店信息：三家门店、地址、营业时间、交通、团队规模；试驾预约说明（持有效驾驶证、建议提前 1 天、到店礼、纯电可上门试驾）；客服/售后/救援电话（`tel:` 链接）；预约按钮 `data-open-chat` 并说明「点击后由小悦为您登记，不在此页面留资」。
- 联系信息与数据包一致。

- [ ] **Step 4: 运行全部测试** → PASS

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/store.html prototype/bmw-4s/tests/test_site_content.py
git commit -m "feat(bmw-4s-site): add store info and test drive page"
```

---

### Task 7: FAQ 页 `faq.html`（17 条 + 分类/搜索 + JSON-LD）

**Files:**
- Create: `prototype/bmw-4s/faq.html`
- Modify: `prototype/bmw-4s/assets/site.css`、`prototype/bmw-4s/assets/site.js`（FAQ 搜索/分类）
- Modify: `prototype/bmw-4s/tests/test_site_content.py`

**Interfaces:**
- FAQ 项：`details[data-faq-item][data-faq-category]`（含 `summary` 标准问、TL;DR、关键词、正文）；分类按钮 `button[data-faq-category-filter="all|新车与报价|金融与置换|试驾与预约|售后与保养|二手车|其他"]`；搜索框 `input[data-faq-search]`；无匹配提示 `[data-faq-empty]`。
- `site.js` 新增 `applyFaqFilter()`：按分类 + 搜索词（问/TL;DR/正文 `textContent` 包含，忽略大小写）显隐条目，更新空态；输入/点击时触发。
- 页面内 `<script type="application/ld+json">` 输出 `FAQPage`，`mainEntity` 17 个 `Question`（`acceptedAnswer.text` 为 TL;DR/正文）。

- [ ] **Step 1: 加测试断言（先失败）**

```python
import json, re

def test_faq_page_17_items_and_jsonld():
    html = read("faq.html")
    assert html.count("data-faq-item") == 17
    assert html.count('type="application/ld+json"') >= 1
    m = re.search(r'<script type="application/ld\+json">(.*?)</script>', html, re.S)
    data = json.loads(m.group(1))
    assert data["@type"] == "FAQPage"
    assert len(data["mainEntity"]) == 17
    for q in data["mainEntity"]:
        assert q["@type"] == "Question" and q["acceptedAnswer"]["@type"] == "Answer"
    for t in ["全新 BMW 3系 和 5系 现在多少钱", "首保", "0 首付", "官方认证二手车", "道路救援", "试驾"]:
        assert t in html
```

- [ ] **Step 2: 运行测试确认失败** → FAIL

- [ ] **Step 3: 实现 `faq.html` 与 JS/CSS 增量**

- 按 `07-FAQ帮助中心.md` 转写 17 条（Q1–Q17），分 6 类；每条 `<details>` 内放 TL;DR、关键词、正文；`summary` 放标准问。
- 顶部搜索 + 分类筛选；底部 JSON-LD 与页面条目一致（17 条）。
- `site.js` 加 `applyFaqFilter()` 并绑定 `input`/`click`。

- [ ] **Step 4: 运行全部测试 + JS 检查** → PASS

- [ ] **Step 5: 提交**

```bash
git add prototype/bmw-4s/faq.html prototype/bmw-4s/assets/site.css prototype/bmw-4s/assets/site.js prototype/bmw-4s/tests/test_site_content.py
git commit -m "feat(bmw-4s-site): add FAQ page with search, category filters and JSON-LD"
```

---

### Task 8: 运行说明与最终验证

**Files:**
- Create: `prototype/bmw-4s/README.md`
- Verify: `docs/demo-data/bmw-4s/{README.md,01-站点与品牌配置.md,10-对话策略留电与AOP流程.md}` 已同步白名单 `127.0.0.1`/`localhost`、规则顺序与快捷按钮说明（已随设计更新）

**Interfaces:** 无新代码接口。

- [ ] **Step 1: 写 `prototype/bmw-4s/README.md`**

内容：启动命令 `python3 prototype/bmw-4s/serve.py --port 9000 --gateway http://<AIChat网关>:<端口>`（说明 `--port` 不固定、`--gateway` 也可用 `OMNIDESK_GATEWAY`）；前置条件（AIChat 中已建站点 `sk_bmw_baoyue_sh_01`、已发布 widget、白名单含 `127.0.0.1`/`localhost`、后端可达）；测试清单（车型报价、落地/月供、试驾 AOP、留电卡、转人工、`#/models/ix1` 主动触发、快捷按钮改本地 URL 后验证）；已知限制（未建站时挂件 404）。

- [ ] **Step 2: 全量验证**

```bash
python3 -m unittest discover -s prototype/bmw-4s/tests -v
node --check prototype/bmw-4s/assets/site.js
grep -rnE "8788|127\.0\.0\.1:" prototype/bmw-4s --include="*.html" --include="*.css" --include="*.js" --include="*.py" | grep -v tests/ || true
python3 prototype/bmw-4s/serve.py --port 9123 --gateway http://127.0.0.1:1 &
# 起服务后 curl 检查 6 个页面 + widget/api 走代理（502 提示）
```

Expected: 全部测试 PASS；JS 检查 exit 0；站点文件无非测试的固定端口命中；6 页 GET 200；`/widget/omnidesk.js` 在上游不可达时返回带 `--gateway` 的 502。
补充检查（应全部命中）：
- `grep -q "127.0.0.1" docs/demo-data/bmw-4s/01-站点与品牌配置.md` 且 `! grep -q "127.0.0.1:8788" docs/demo-data/bmw-4s/01-站点与品牌配置.md`
- `docs/demo-data/bmw-4s/01-站点与品牌配置.md` 主动触发表中 `/models/ix1` 行号小于 `/models` 行
- 手动在浏览器打开 `http://127.0.0.1:9123/models.html#/models/ix1`，确认 iX1 详情展开（`#/models/ix1` 在 URL 中可被挂件匹配）

- [ ] **Step 3: 提交**

```bash
git add prototype/bmw-4s/README.md docs/demo-data/bmw-4s/README.md docs/demo-data/bmw-4s/01-站点与品牌配置.md docs/demo-data/bmw-4s/10-对话策略留电与AOP流程.md
git commit -m "docs(bmw-4s-site): add launch guide and align mock-site data config"
```
