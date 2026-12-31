# 官网站点正式营销配置 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 将现有官网站点 `sk_demo_zhiyun_01` 从演示配置升级为可正式运营的官网 + SaaS 营销配置。

**Architecture:** 以版本化 JSON 配置文件承载一次完整的站点更新 PATCH，通过平台后端 `PATCH /api/v1/sites/{siteId}` 应用到现有站点；再通过数据库、公开 bootstrap 接口和浏览器级检查验证配置生效。不新建站点、不改 `siteKey`、不迁移数据。

**Tech Stack:** Markdown/JSON 配置文件、Rust 后端站点 PATCH API、PostgreSQL、Python 校验脚本（临时工作区）、现有站点接入后台。

**Spec:** 短设计稿（已在会话中确认）：升级现有官网站点为正式配置；保留 `saas_apply` 申请入口；清理演示文案；使用营销模式；完整配置包括站点基础、营销策略、留电表单、快捷按钮、主动触发和独立对话页文案。

## Global Constraints

- 目标站点固定：`sk_demo_zhiyun_01`；当前数据库 ID：`22222222-2222-4222-8222-222222222299`。
- 不新建站点、不修改/轮换 `siteKey`、不删除既有会话/线索/FAQ 数据。
- 允许域名保留：`demo.smart.local`、`127.0.0.1:8788`、`ics.mychat.online`。
- `chatMode` 设置为 `marketing`。
- 申请表单保留 `channel=saas_apply`，字段为：企业名称、站点名称、联系人、手机号。
- 快捷按钮最多 6 个，包含：申请开通、版本与报价、私有化部署、咨询热线。
- 主动触发路径：`/pricing`、`/apply`、`/`；停留时间分别为 15 秒、8 秒、30 秒。
- 清除“科技官网”“科技正在为您服务”等演示文案。
- 站点更新必须使用平台后端 `PATCH /api/v1/sites/{id}`，由平台运营/超管权限执行；不允许直接 UPDATE 数据库。

## Review Focus

- 官网挂件/独立对话页不能丢失 `saas_apply` 申请入口；验证 `marketingConfig.leadFormConfig.channel === 'saas_apply'`。
- 演示文案不能残留；重点验证 `pageTitle/headerTitle/noticeText/openingMessage/companyIntro/theme.routes`。
- 站点必须仍可访问：验证 `allowedDomains` 包含三个目标域名，且 `/widget/bootstrap?siteKey=sk_demo_zhiyun_01` 正常。
- 主动触发数量与路径必须精确：3 条，分别是 `/pricing`、`/apply`、`/`。
- 站点更新必须只影响该站点，不改其他站点配置；验证数据库中其他站点 `updated_at` 和配置不变。

---

### Task 1: 创建完整站点 PATCH 配置

**Files:**
- Create: `infra/config/official-site.sk_demo_zhiyun_01.json`
- Create: `docs/superpowers/plans/2026-12-31-official-site-marketing-config.md`（本计划）

**Interfaces:**
- Consumes: `PATCH /api/v1/sites/{id}` 的 `UpdateSiteInput` 字段：`name`、`allowedDomains`、`themeJson`、`proactiveRulesJson`、`chatMode`、`marketingConfigJson`、`chatPageConfigJson`
- Produces: 一份可直接提交到后端的完整 PATCH payload；后续应用任务直接读取该文件

- [ ] **Step 1: 创建 JSON PATCH 配置**

`infra/config/official-site.sk_demo_zhiyun_01.json` 必须包含：

```json
{
  "name": "小海智能客服 · 官网",
  "allowedDomains": [
    "demo.smart.local",
    "127.0.0.1:8788",
    "ics.mychat.online"
  ],
  "chatMode": "marketing",
  "themeJson": {
    "shortName": "小海",
    "brandTitle": "小海智能客服",
    "themeColor": "#0E9F6E",
    "position": "right",
    "welcome": "您好，我是小海。可以帮您了解官网接入、知识库问答、营销留电、人机协同或私有化部署方案。",
    "quickPrompts": [
      "如何把小海接入我的官网？",
      "支持私有化部署吗？",
      "有哪些版本和报价？",
      "如何申请免费试用？"
    ],
    "spaTracking": true,
    "hmacEnabled": false,
    "kbScope": "小海智能客服官网知识库",
    "hostStyle": "corp",
    "routes": [
      { "path": "/", "title": "小海智能客服 · 首页" },
      { "path": "/pricing", "title": "小海智能客服 · 版本与报价" },
      { "path": "/apply", "title": "小海智能客服 · 申请开通" }
    ]
  },
  "proactiveRulesJson": [
    {
      "id": "pr_official_pricing",
      "path": "/pricing",
      "dwellSec": 15,
      "message": "需要版本报价或私有化部署方案？可以免费获取 1 对 1 落地评估与选型建议。",
      "enabled": true
    },
    {
      "id": "pr_official_apply",
      "path": "/apply",
      "dwellSec": 8,
      "message": "填写企业信息即可提交开通申请，顾问将电话确认免费试用次数与落地方案。",
      "enabled": true
    },
    {
      "id": "pr_official_home",
      "path": "/",
      "dwellSec": 30,
      "message": "需要了解小海如何接入您的官网？我可以帮您梳理接入方式、知识库准备与上线步骤。",
      "enabled": true
    }
  ],
  "marketingConfigJson": {
    "personaName": "小海",
    "personaTitle": "AI 客服获客与落地顾问",
    "personaAvatar": "consultant",
    "personaTone": "专业、简洁、懂企业客服与私有化部署；先解决访客问题，再自然引导申请开通，不硬销、不夸大。",
    "valueHook": "免费获取 1 对 1 智能客服落地方案与选型报价",
    "slaText": "工作日 10 分钟内专属顾问响应",
    "leadTriggerTiming": "intent_or_turn2",
    "highIntentKeywords": [
      "价格",
      "报价",
      "费用",
      "多少钱",
      "方案",
      "私有化",
      "部署",
      "定制",
      "演示",
      "试用",
      "接入",
      "开通",
      "年费",
      "套餐",
      "电话",
      "联系"
    ],
    "customSystemPrompt": "你是小海智能客服官网顾问。优先准确回答官网接入、知识库准备、AI 回复、营销留电、人机协同、私有化部署、SaaS 订阅与计费问题。回答后根据访客意向自然引导：1）了解版本报价与私有化部署；2）提交开通申请；3）预约顾问沟通。不要虚构客户案例或承诺无法兑现的效果；不要向访客泄露内部系统术语。",
    "leadFormConfig": {
      "enabled": true,
      "channel": "saas_apply",
      "requirePhone": true,
      "title": "申请开通小海智能客服",
      "subtitle": "提交后顾问将电话确认免费试用次数与落地方案",
      "phoneLabel": "手机号",
      "phonePlaceholder": "请输入 11 位手机号",
      "askName": true,
      "askWechat": false,
      "submitText": "提交申请",
      "privacyNote": "信息仅用于开通申请回访，严格保密",
      "customFields": [
        { "key": "company", "label": "企业名称", "required": true },
        { "key": "siteName", "label": "站点名称", "required": true }
      ]
    },
    "quickActions": [
      {
        "id": "qa_official_apply",
        "label": "申请开通",
        "icon": "spark",
        "actionType": "open_lead_card",
        "payload": "",
        "enabled": true
      },
      {
        "id": "qa_official_pricing",
        "label": "版本与报价",
        "icon": "tag",
        "actionType": "send_question",
        "payload": "小海智能客服有哪些版本？价格如何计算？",
        "enabled": true
      },
      {
        "id": "qa_official_private",
        "label": "私有化部署",
        "icon": "shield",
        "actionType": "send_question",
        "payload": "小海智能客服支持私有化部署吗？部署要求是什么？",
        "enabled": true
      },
      {
        "id": "qa_official_phone",
        "label": "咨询热线",
        "icon": "phone",
        "actionType": "instant_reply",
        "payload": "您可拨打 400-800-8820 联系专属顾问，获取官网接入与开通方案。",
        "phoneNumber": "400-800-8820",
        "serviceHours": "工作日 09:00 - 19:00",
        "enabled": true
      }
    ],
    "persistVisitorHistory": false,
    "showCitations": true
  },
  "chatPageConfigJson": {
    "enabled": true,
    "domainMode": "platform",
    "launchMode": "embedded",
    "layoutMode": "centered_card",
    "pageTitle": "小海智能客服 · 专属在线咨询",
    "headerTitle": "小海智能顾问正在为您服务",
    "noticeText": "小海智能客服支持 ==一行代码接入==、==Hybrid RAG 知识问答==、==营销留电闭环==、==人机协同接管== 与 ==私有化部署==。需要评估落地方案时，可直接提交开通申请。",
    "openingMessage": "您好！我是小海。\n我们可以帮您完成：\n- ==官网一行代码接入==\n- ==企业知识库问答==\n- ==高意向访客留电==\n- ==人工坐席协同==\n\n如果您关心 ==版本报价==、==私有化部署== 或 ==免费试用==，可以直接点击下方快捷按钮。",
    "companyIntro": "小海智能客服面向企业官网、SaaS 控制台与帮助中心提供 AI 客服、营销留资与人机协同能力；支持多站点管理、Hybrid RAG、自动质检与私有化部署。",
    "hotlinePhone": "400-800-8820",
    "statusTipText": "当前由小海（AI 客服获客与落地顾问）在线服务 · 咨询内容严格保密",
    "showNoticeBanner": true,
    "showInlinePhoneBar": true,
    "inlinePhoneButtonText": "联系顾问",
    "inlinePhonePlaceholder": "输入手机号",
    "showQuickPromptsBar": true,
    "showSidebar": true,
    "showSidebarHotline": true,
    "showSidebarFaqs": true,
    "showStatusTip": true,
    "allowPlatformPathAccess": true,
    "showPopoutButtonInWidget": true,
    "mobileLaunchMode": "same_tab",
    "openTarget": "new_tab"
  }
}
```

- [ ] **Step 2: 校验 JSON 可解析且包含关键字段**

Run:
```bash
python3 - <<'PY'
import json
from pathlib import Path
p = Path('infra/config/official-site.sk_demo_zhiyun_01.json')
d = json.loads(p.read_text())
assert d['name'] == '小海智能客服 · 官网'
assert d['chatMode'] == 'marketing'
assert set(d['allowedDomains']) == {'demo.smart.local','127.0.0.1:8788','ics.mychat.online'}
assert d['marketingConfigJson']['leadFormConfig']['channel'] == 'saas_apply'
assert len(d['proactiveRulesJson']) == 3
assert '科技官网' not in json.dumps(d, ensure_ascii=False)
print('config ok')
PY
```
Expected: `config ok`

- [ ] **Step 3: Commit**

```bash
git add infra/config/official-site.sk_demo_zhiyun_01.json docs/superpowers/plans/2026-12-31-official-site-marketing-config.md
git commit -m "chore(site): add official marketing config patch"
```

---

### Task 2: 应用配置到现有官网站点

**Files:**
- Modify: 数据库中的站点 `22222222-2222-4222-8222-222222222299` / `sk_demo_zhiyun_01`（通过 API）
- Consumes: `infra/config/official-site.sk_demo_zhiyun_01.json`

**Interfaces:**
- Consumes: `PATCH /api/v1/sites/22222222-2222-4222-8222-222222222299`
- Produces: 数据库中站点配置已更新；公开 bootstrap 返回新配置

- [ ] **Step 1: 记录更新前状态**

Run:
```bash
docker exec smart-postgres psql -U smart -d smart -At -F '|' \
  -c "select id, site_key, name, chat_mode, status, allowed_domains, updated_at from sites order by created_at;"
```
Expected: 记录所有站点当前状态，尤其是目标站点与其他站点的 `updated_at`。

- [ ] **Step 2: 获取平台管理员令牌并调用 PATCH**

Run（令牌可使用已有管理员 JWT；如无，用 `/api/v1/auth/login` 登录后获取）：
```bash
PAYLOAD=$(cat infra/config/official-site.sk_demo_zhiyun_01.json)
curl -sS -X PATCH 'http://127.0.0.1:8788/api/v1/sites/22222222-2222-4222-8222-222222222299' \
  -H 'Content-Type: application/json' \
  -H "Authorization: Bearer $TOKEN" \
  --data "$PAYLOAD" | python3 -m json.tool
```
Expected: 返回 `item.siteKey=sk_demo_zhiyun_01`，无错误。

- [ ] **Step 3: 校验数据库已生效**

Run:
```bash
python3 - <<'PY'
import json, subprocess
out = subprocess.check_output([
  'docker','exec','smart-postgres','psql','-U','smart','-d','smart','-At','-c',
  "select row_to_json(t) from (select id,site_key,name,allowed_domains,chat_mode,status,marketing_config_json,proactive_rules_json,chat_page_config_json from sites where site_key='sk_demo_zhiyun_01') t"
], text=True)
row = json.loads(out.strip())
assert row['name'] == '小海智能客服 · 官网'
assert row['chat_mode'] == 'marketing'
assert row['allowed_domains'] == ['demo.smart.local','127.0.0.1:8788','ics.mychat.online']
m = row['marketing_config_json']
assert m['leadFormConfig']['channel'] == 'saas_apply'
assert m['leadFormConfig']['requirePhone'] is True
assert len(m['quickActions']) == 4
assert row['proactive_rules_json'][0]['path'] == '/pricing'
assert row['chat_page_config_json']['pageTitle'] == '小海智能客服 · 专属在线咨询'
print('db config ok')
PY
```
Expected: `db config ok`

- [ ] **Step 4: 校验其他站点未受影响**

Run:
```bash
docker exec smart-postgres psql -U smart -d smart -At -F '|' \
  -c "select site_key,name,updated_at from sites where site_key <> 'sk_demo_zhiyun_01' order by created_at;"
```
Expected: 其他站点数量、名称与更新前状态一致；如只有一个目标站点，则输出为空。

- [ ] **Step 5: Commit（如有脚本/配置变更）**

```bash
git add infra/config/official-site.sk_demo_zhiyun_01.json
git commit -m "chore(site): apply official marketing config"
```
说明：Task 1 已提交配置文件；本步骤仅在应用过程中产生了额外可保留脚本时提交。

---

### Task 3: 验证官网挂件与独立对话页

**Files:**
- 无代码修改
- Consumes: 已更新的站点配置

**Interfaces:**
- Consumes: `GET /api/v1/widget/bootstrap`、`GET /chat/sk_demo_zhiyun_01`
- Produces: 运行验证结果

- [ ] **Step 1: 校验公开 bootstrap 配置**

Run:
```bash
curl -sS 'http://127.0.0.1:8788/api/v1/widget/bootstrap?siteKey=sk_demo_zhiyun_01&probe=1' \
  | python3 -m json.tool
```
Expected:
- HTTP 200
- `status` 为正常可用状态
- `marketingConfig.chatMode=marketing`
- `personaName=小海`
- `leadFormConfig.channel=saas_apply`
- 快捷按钮包含“申请开通”“版本与报价”“私有化部署”“咨询热线”

- [ ] **Step 2: 校验独立对话页不再包含演示文案**

Run:
```bash
curl -sS 'http://127.0.0.1:8788/chat/sk_demo_zhiyun_01' \
  | tee /tmp/official-chat-page.html \
  | grep -E '小海智能客服 · 专属在线咨询|小海智能顾问正在为您服务'
! grep -q '科技官网' /tmp/official-chat-page.html
! grep -q '科技正在为您服务' /tmp/official-chat-page.html
```
Expected: 命中新文案；旧演示文案未出现。

- [ ] **Step 3: 浏览器级验证官网挂件**

Run: 使用无头 Chrome 打开 `http://127.0.0.1:8788/widget/preview.html?siteKey=sk_demo_zhiyun_01`
Expected:
- 页面加载后出现右下角挂件
- 挂件人设为“小海”
- 快捷按钮包含“申请开通”“版本与报价”“私有化部署”“咨询热线”
- 点击“申请开通”后表单标题为“申请开通小海智能客服”，字段包含企业名称、站点名称、联系人、手机号

- [ ] **Step 4: 浏览器级验证独立对话页**

Run: 使用无头 Chrome 打开 `http://127.0.0.1:8788/chat/sk_demo_zhiyun_01`
Expected:
- 页面标题/文案为“小海智能客服 · 专属在线咨询”
- 顶部公告与开场介绍为正式 SaaS 营销文案
- 不出现“科技官网”“科技正在为您服务”
- 页面包含“联系顾问”/极速留电入口，可打开申请/留电表单

- [ ] **Step 5: 提交一份测试申请并清理**

Run: 在浏览器或接口提交 `captureChannel=saas_apply` 测试数据（企业名称/站点名称/联系人/手机号）
Expected:
- 返回确认文案
- `saas_applications` 中出现 `pending` 记录
- 测试完成后删除测试线索、测试申请与 Redis 限流键
```bash
docker exec smart-postgres psql -U smart -d smart -At \
  -c "delete from leads where phone='<测试手机号>'; delete from saas_applications where phone='<测试手机号>';"
```
Expected: 测试数据清理后数量为 0。

---

### Task 4: 更新说明手册中的官网配置章节

**Files:**
- Modify: `docs/17-平台功能说明手册.md`
- Modify: `docs/13-系统运行使用手册.md`

**Interfaces:**
- Consumes: Task 1 的正式配置内容与 Task 3 验证结果
- Produces: 说明手册中官网配置示例与当前实际配置一致

- [ ] **Step 1: 更新平台功能说明手册**

在访客端/站点接入相关章节补充：
- 官网站点当前采用 `marketing` 模式
- 人设为“小海”
- 官网申请表单 `channel=saas_apply`
- 快捷按钮为：申请开通、版本与报价、私有化部署、咨询热线
- 主动触发路径与停留时间
- 引用 `infra/config/official-site.sk_demo_zhiyun_01.json` 作为完整配置来源

- [ ] **Step 2: 更新系统运行手册中的官网/SaaS 配置说明**

在 3.4/官网申请相关小节补充：
- 官网站点正式配置文件位置
- 修改官网营销配置时应通过站点接入或站点 PATCH API 更新
- 不要用演示配置覆盖正式配置

- [ ] **Step 3: 校验文档内容**

Run:
```bash
grep -q 'infra/config/official-site.sk_demo_zhiyun_01.json' docs/17-平台功能说明手册.md
grep -q 'infra/config/official-site.sk_demo_zhiyun_01.json' docs/13-系统运行使用手册.md
grep -q 'qwen3.8-flash' docs/17-平台功能说明手册.md
```
Expected: 三条 grep 均成功。

- [ ] **Step 4: Commit**

```bash
git add docs/17-平台功能说明手册.md docs/13-系统运行使用手册.md
git commit -m "docs(manual): document official site marketing config"
```

---

### Task 5: 发布/重启验证与最终核对

**Files:**
- 无代码修改（如配置仅存 DB，无需发布）
- Consumes: Task 2–4 的结果

**Interfaces:**
- Produces: 官网/SaaS 配置上线完成并完成回归验证

- [ ] **Step 1: 确认缓存生效**

Run:
```bash
curl -sS -o /dev/null -w 'site=%{http_code}\n' -H 'Host: ics.mychat.online' http://127.0.0.1:8788/
curl -sS -H 'Host: ics.mychat.online' http://127.0.0.1:8788/api/v1/public/saas/apply-config | python3 -m json.tool
```
Expected: 官网 200；申请配置 `available=true` 且 `applySiteKey=sk_demo_zhiyun_01`。

- [ ] **Step 2: 回归检查其他站点与平台功能**

Run:
```bash
python3 rust/scripts/test_saas_flow.py
```
Expected: `ALL SAAS FLOW CHECKS PASSED`。

- [ ] **Step 3: 最终核对**

Run:
```bash
git status --short
docker logs smart-rust-api --tail=50
```
Expected: 工作区无未预期改动；后端无 ERROR/panic；官网与 SaaS 申请流程正常。

- [ ] **Step 4: Commit（如有最终文档/小修）**

```bash
git add docs infra/config
git commit -m "chore(site): finalize official marketing configuration"
```
