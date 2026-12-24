# Spec Delta

## Purpose

为每个站点提供可独立域名的 FAQ 帮助中心：公开 FAQ 检索、安全 Handlebars 服务端渲染、自定义域名分发与 SEO 结构化数据。

## ADDED Requirements

### Requirement: 公开 FAQ 读取

系统 SHALL 对外公开已发布 FAQ 的列表、详情、分类、标签与搜索，并对状态为草稿/未发布的条目严格隐藏。

#### Scenario: 仅展示已发布 FAQ

- **WHEN** 访客浏览某站点 FAQ 列表或搜索
- **THEN** 仅返回已发布状态的条目，草稿与待审核条目不可见

### Requirement: Handlebars 服务端渲染

系统 SHALL 用安全沙盒化的 Handlebars 引擎渲染站点主题（`layout`/`home`/`list`/`detail`/`unavailable`），输出经消毒的 HTML、Markdown 目录（TOC）与 `FAQPage` JSON-LD。

#### Scenario: 详情页渲染

- **WHEN** 访客打开某 FAQ 详情页
- **THEN** 返回服务端渲染的 HTML，`answerHtml` 经消毒后以三花括号插值输出，并附带 TOC 与 `FAQPage` JSON-LD

### Requirement: 自定义域名分发

系统 SHALL 按请求域名把客户自定义 FAQ 域名与独立客服域名分发到对应站点门户；非管理台域名只能触及公开资源。

#### Scenario: 自定义域名命中

- **WHEN** 以客户绑定的 `help.<brand>.com` 访问首页
- **THEN** 系统改写为内部 `/_portal` 路由渲染该站点门户，且不暴露管理台 SPA 或后台 API

### Requirement: TLS 放行校验

系统 SHALL 提供公开的 TLS 放行校验接口，供外层反向代理按需签发证书前验证域名归属，查询范围须同时覆盖 FAQ 域名与客服域名。

#### Scenario: 域名放行查询

- **WHEN** 外层代理对某客户自定义域名请求 TLS 放行校验
- **THEN** 系统在站点的 `site_faq_domains` 与 `site_chat_domains` 中命中时才放行，否则拒绝

### Requirement: 反馈与浏览量统计

系统 SHALL 记录 FAQ 阅读量、有用/无用反馈，并据此参与热门排序。

#### Scenario: 反馈计数

- **WHEN** 访客对某 FAQ 提交「有用」反馈
- **THEN** 该条目的 `helpfulYes` 计数增加，且热门列表可据此重排