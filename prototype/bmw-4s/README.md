# 宝马 4S 店模拟官网（智能客服联调站点）

根据 `docs/demo-data/bmw-4s/` 模拟数据搭建的零依赖静态官网，页面已直接注入 AIChat 智能客服脚本（`https://aichat.mychat.online/widget/omnidesk.js`，`siteKey = sk_live_102fa8f1`）。

## 启动方式（Python 静态服务，不固定端口）

```bash
python3 prototype/bmw-4s/serve.py --port 9000
```

- `--port`：**必填**，指定本次启动的端口（换任意可用端口都可以）。
- `--host`：默认 `127.0.0.1`。
- 启动后访问终端打印的地址，例如 `http://127.0.0.1:9000/`。

`serve.py` 仅用 Python 标准库静态托管 `prototype/bmw-4s/`（首页、车型大全、价格与金融、售后保养、门店与试驾、FAQ），**不再提供 gateway 代理功能**。客服脚本与接口直接走 `https://aichat.mychat.online`。

## 页面注入的客服脚本

每个页面 `</body>` 前均包含：

```html
<!-- 放置于网站 <head> 或 </body> 前（异步非阻塞；若后台开启了「跳转独立对话页」，点击气泡自动跳转） -->
<script
  async
  src="https://aichat.mychat.online/widget/omnidesk.js"
  data-site-key="sk_live_102fa8f1"
  data-api-base="https://aichat.mychat.online/api/v1"
></script>
```

## 前置条件（让智能客服真实回复）

1. 在 AIChat 后台（`https://aichat.mychat.online`）的站点 `sk_live_102fa8f1` 中配置好知识库、FAQ、提示词、对话策略与留电等。
2. 站点域名白名单需包含你访问模拟站时使用的来源主机（例如 `127.0.0.1`、`localhost`，或你实际部署的域名；按主机名规则可放行该主机任意端口）。
3. 主动触发规则顺序：`/models/ix1` 排在 `/models` 之前（挂件按配置顺序取首个路径子串命中）。
4. 如需测试快捷按钮「打开链接」，在后台把对应 URL 临时改成模拟站地址：
   - `http://<访问地址>:<端口>/models.html`
   - `http://<访问地址>:<端口>/service.html`

## 建议测试清单

1. 首页 / 车型大全 / 价格与金融 / 售后保养 / 门店与试驾 / FAQ 六页逐页浏览，检查控制台无报错、窄屏布局正常。
2. 浏览器网络面板确认：`GET https://aichat.mychat.online/widget/omnidesk.js` 200；`GET https://aichat.mychat.online/api/v1/widget/bootstrap?siteKey=sk_live_102fa8f1...` 200。
3. 各页点击「问小悦」能打开挂件，验证：问 3系价格/落地、问试驾预约（AOP）、问保养、触发留电卡、要求转人工。
4. 打开 `models.html#/models/ix1`：iX1 详情自动展开；停留 20 秒应触发纯电车型迎宾话术；`/models`、`/finance`、`/service` 停留对应时长也应触发。
5. 走一遍完整留电：在对话中留下联系方式，确认后台线索池收到线索。

## 已知限制

- 站点未配置或未发布挂件时，`bootstrap` 返回 404 / invalid 属预期；此时官网静态部分仍可看，对话不可用。
- 试驾预约等表单不在页面落库，点击后由 AI 顾问在对话中登记（用于测试 AOP 与留电）。
- 页面所有价格、金融利率、补贴均为模拟示例，以门店及宝马官方为准。
- 测试文件在 `tests/`（`python3 -m unittest discover -s prototype/bmw-4s/tests -v`），不参与页面展示。
