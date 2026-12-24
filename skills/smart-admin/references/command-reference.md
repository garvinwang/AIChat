# 客服系统（AIChat）CLI 命令全集参考 (v1.4.0)

全局选项（适用于所有子命令）：
- `--json`：以严格 JSON 格式输出（AI Agent 自动化推荐）
- `--profile <name>`：切换凭据 Profile（默认使用 `defaultProfile`）
- `--server <url>`：临时覆盖后端地址
- `--wait`：对异步任务自动轮询直至完成

## 认证、设备审批与 Skill 自升级
- `smart auth login --server <url> --web-url <url> --name "<设备名>" [--profile default] [--scopes read,ops:write,web:deploy,auth:admin]`
- `smart auth status [--json]`
- `smart auth profiles [--json]`
- `smart auth use <profile>`
- `smart auth logout [--profile <name>]`
- `smart auth password --current "<旧密码>" --new "<新密码>" [--json]`
- `smart auth devices [--json]`
- `smart auth revoke <deviceId> [--json]`
- `smart auth pair-pending [--json]`
- `smart auth pair-approve <OMD-XXXXXX> [--scopes read,ops:write,web:deploy,auth:admin] [--json]`
- `smart auth pair-reject <OMD-XXXXXX> [--json]`
- `smart auth upgrade-skill [--target all|agents|claude|codex] [--json]`

## 健康与总览
- `smart health [--json]`
- `smart dashboard [--range 7d|30d] [--site <siteId>] [--json]`

## 多站点配置、双模式策略、接入诊断与独立域名
- `smart sites list [--json]`
- `smart sites get <siteId|siteKey> [--json]`
- `smart sites diagnostics <siteId> [--json]`
- `smart sites create --name "<名>" --domain "<域名>" [--color "#0F62FE"] [--chat-mode service|marketing|hybrid] [--brand-title "..."] [--welcome "..."] [--kb-scope "..."] [--json]`
- `smart sites update <siteId> [--name "..."] [--status active|paused] [--domains "a.com,b.com"] [--chat-mode service|marketing|hybrid] [--color "#0F62FE"] [--position right|left] [--brand-title "..."] [--welcome "..."] [--quick-prompts "问题1,问题2"] [--hmac-enabled true|false] [--spa-tracking true|false] [--persona-name "..."] [--persona-title "..."] [--value-hook "..."] [--sla-text "..."] [--lead-timing first_turn|after_answer|intent_or_turn2] [--intent-keywords "报价,价格"] [--system-prompt "..."] [--persist-history true|false] [--show-citations true|false] [--json-file ./patch.json] [--json]`
- `smart sites rotate-secret <siteId> [--json]`
- `smart sites delete <siteId> [--json]`
- `smart sites demo-init [--json]` / `smart sites demo-clear [--json]`
- `smart sites faq-config get <siteId> [--json]`
- `smart sites faq-config set <siteId> [--faq-enabled true|false] [--portal-enabled true|false] [--disabled-action not_found|redirect|maintenance] [--redirect-url "<url>"] [--redirect-status 301|302] [--preserve-path true|false] [--allow-default-path true|false] [--force-primary true|false] [--include-global true|false] [--embed-widget true|false] [--seo-index true|false] [--theme "<themeKey>"] [--portal-title "..."] [--portal-subtitle "..."] [--home-url "..."] [--logo-url "..."] [--favicon-url "..."] [--footer-text "..."] [--seo-description "..."] [--custom-css "..."] [--custom-css-file ./custom.css] [--header-links-json '[...]'] [--json]`
- `smart sites domains list <siteId> / add <siteId> --domain "<help.brand.com>" [--primary true|false] [--protocol https|http] / verify <siteId> <domainId> / set-primary <siteId> <domainId> / delete <siteId> <domainId>`

## 会话与人机协同
- `smart conversations list [--status all|handoff_pending|human_active|ai_active|resolved] [--site <siteId>] [--q "<词>"] [--json]`
- `smart conversations get <id> / reply <id> --content "<文案>" / note <id> --content "<内部备注>" / takeover <id> / handback <id> / resolve <id> / copilot <id> / analyze <id> [--json]`

## 营销线索管理、AI 清洗与 CSV 导出
- `smart leads list [--site <siteId>] [--status new|contacted|qualified|closed|invalid] [--intent A|B|C] [--clean-status pending|cleaned|needs_review|invalid] [--q "<搜索>"] [--json]`
- `smart leads get <leadId> [--json]`
- `smart leads create --site <siteId> [--phone "..."] [--wechat "..."] [--name "..."] [--company "..."] [--email "..."] [--city "..."] [--budget "..."] [--raw-text "..."] [--ai-clean true|false] [--json]`
- `smart leads update <leadId> [--status ...] [--intent A|B|C] [--score 0-100] [--tags "高意向,企业版"] [--owner "..."] [--notes "..."] [--phone "..."] [--wechat "..."] [--name "..."] [--company "..."] [--email "..."] [--city "..."] [--budget "..."] [--intent-summary "..."] [--clean-status ...] [--next-follow-up "2026-12-20T10:00:00+08:00"] [--json]`
- `smart leads parse-preview --raw-text "<客户原话>" [--site <siteId>] [--json]`
- `smart leads clean <leadId> [--json]`
- `smart leads batch-clean [--site <siteId>] [--ids "id1,id2"] [--only-pending true|false] [--json]`
- `smart leads export [--site <siteId>] [--status ...] [--intent ...] [--out ./leads.csv] [--json]`
- `smart leads delete <leadId> [--json]`

## AI 供应商、场景路由、策略与用量
- `smart ai providers list [--json]`
- `smart ai providers create --name "<名称>" --type openai_compatible|anthropic|gemini --base-url "<url>" --api-key "<key>" [--models "gpt-4o-mini:chat,text-embedding-3-small:embedding"] [--timeout 20000]`
- `smart ai providers update <providerId> [--name ...] [--base-url ...] [--api-key ...] [--models ...] [--timeout ...] [--max-retries ...] [--enabled true|false]`
- `smart ai providers fetch-models <providerId> [--json]`
- `smart ai providers test <providerId> [--model <modelId>] [--json]`
- `smart ai providers delete <providerId> [--json]`
- `smart ai routes get [--site <siteId>] [--json]`
- `smart ai routes set --scene <scene> [--site <siteId>] --provider <providerId> --model <modelId> [--fallback-provider <id> --fallback-model <m>] [--temperature 0.2] [--max-tokens 1536] [--daily-token-limit <n>]`
- `smart ai routes reset <scene> --site <siteId> [--json]`
- `smart ai policy get / set [--confidence <30-99>] [--refund-cap <n>] [--supervisor true|false] [--router-model ...] [--reasoner-model ...]`
- `smart ai usage [--range 1d|7d|30d] [--site <siteId>] [--json]`

## 知识库、FAQ 中心与关键词库
- `smart knowledge list [--site <siteId>] [--scope-mode effective|exclusive|global] / create --title "<标题>" [--type file|sitemap|faq|api] [--url "<url>"] [--content "<正文>"] [--sites "id1,id2"] / upload <filepath> [--title "<标题>"] [--sites "id1,id2"] / scope <id> --sites "id1,id2|global" / sync <id> / reindex [--source <id>] [--site <siteId>] [--wait] / search "<问题>" [--site <siteId>] / delete <id>`
- `smart faqs list [--site <siteId>] [--status draft|pending_review|published|archived] [--q "<词>"] / get <id> / create --question "<问题>" (--answer "<Markdown>"|--answer-file ./a.md) [--site <siteId>] [--category "..."] / update <id> [...] / export <id> [--format md|html] [--out ./faq.md] / generate --question "<问题>"|--conversation <id>|--keyword <id> / batch-generate [--site <id>] [--limit 20] / reviews [--site <id>] / revision <faqId> <revId> --action approve|reject|rollback / publish <id> / archive <id> / delete <id>`
- `smart faqs config get / set [--module-enabled true|false] [--hide-menu true|false] [--portal-enabled true|false] [--global-hub true|false] [--disabled-action not_found|redirect|maintenance] [--redirect-url "<url>"] [--redirect-status 301|302] [--cname-target "<host>"] [--default-theme "<key>"] [--auto-trigger true|false] [--auto-publish true|false] [--sync-kb true|false] [--json]`
- `smart faq-portal themes / pull [--theme default] [--release <releaseNo>] --out ./faq-ui / preview --dir ./faq-ui [--site <siteId|siteKey>] [--port 4175] [--mock]`
- `smart faq list [--status draft|approved|published] [--site <siteId>] / generate --source <sourceId> [--count 6] [--wait] / mine [--days 14] [--site <siteId>] [--max 8] [--wait] / update <id> [--question ...] [--answer ...] / approve <id> / reject <id> / publish <id> / batch-publish [--ids "id1,id2"] [--site <id>] / delete <id>`
- `smart keywords list [--site <siteId>] [--coverage covered|gap] [--priority high|medium|low] [--q "<词>"] / create --keyword "<关键词>" [--site <siteId>] [--category "..."] [--synonyms "a,b"] / batch-create (--lines "..."|--file ./kw.txt) [--site <siteId>] / update <id> [...] / delete <id>`

## 质检、AOP 流程与连接器、用户、任务与审计
- `smart qa list [--site <siteId>] / gaps [--site <siteId>] / run [--limit 20] [--site <siteId>] [--wait]`
- `smart procedures list [--site <siteId>] / create --name "<名称>" --trigger "<触发描述>" (--steps "<步骤>"|--steps-file ./s.md) [--sites "id1,id2"] [--require-auth true|false] [--guardrail "..."] [--tools "t1,t2"] / update <id> [...] / toggle <id> / delete <id>`
- `smart connectors list [--site <siteId>] / create --name "<名称>" --type mcp|rest --endpoint "<URL>" [--auth-config "API Key"] [--timeout 10000] [--desc "..."] [--sites "id1,id2"] / update <id> [...] / test <id> / delete <id>`
- `smart users list / create --username "<账号>" --name "<姓名>" --password "<密码>" [--role super_admin|ops|agent] / update <id> [--name ...] [--role ...] [--status active|disabled] / reset-password <id> --password "<新密码>" / delete <id> / logs <id>`
- `smart jobs list / get <jobId> / watch <jobId>`
- `smart audit list [--limit 50]`

## 前端页面热发版与全栈系统代码在线更新
- `smart web pull [--target console|widget|faq-portal] [--theme <key>] [--release <no>] --out <dir> [--json]`
- `smart web build [--target console|widget|faq-portal] [--theme <key>] [--dir <dir>] [--json]`
- `smart web deploy [--target console|widget|faq-portal] [--theme <key>] [--dir <dir>] --note "<说明>" [--dry-run] [--skip-build] [--json]`
- `smart web releases [--target console|widget|faq-portal] [--theme <key>] [--json]`
- `smart web current [--json]`
- `smart web rollback <releaseNo> [--target console|widget|faq-portal] [--json]`
- `smart system status [--json]`
- `smart system pull [--out ./smart-src] [--json]`
- `smart system deploy [--dir <repoDir>] --note "<说明>" [--with-web true|false] [--restart true|false] [--skip-typecheck] [--dry-run] [--json]`
- `smart system releases [--json]`
- `smart system rollback <SYS-releaseNo> [--with-web true|false] [--restart true|false] [--json]`
