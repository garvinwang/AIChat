# artifact-release Specification

## Purpose
把产品的发布方式从「CLI 在线热发布」改为「CI 版本化制品发布」，并彻底退役配对、设备令牌、在线发布与系统热更接口，使 SaaS 服务端不再暴露任何部署通道。

## Requirements

### Requirement: CLI 与在线发布接口下线

系统 SHALL 不注册配对、设备、技能包下载、前端发布、系统源码导出 / 部署 / 回滚及发布状态接口；对这些路径的请求一律返回 404，不存在任何管理员例外。

#### Scenario: 下线路由返回 404

- **WHEN** 任何身份（含 `super_admin`）请求 `/api/v1/cli/*`、`/api/v1/releases*` 或 `/api/v1/system/*`
- **THEN** 系统返回 404，且不产生任何副作用

#### Scenario: 网关不再代理部署请求

- **WHEN** 请求到达网关的部署代理路径
- **THEN** 网关不再为其放行放大的请求体或专用超时，请求按普通路径处理

### Requirement: 管理台移除 CLI 与发布入口

系统 SHALL 在管理台中移除 CLI 发布页面、设备角标与配对入口，任何角色都看不到这些入口；仓库不再分发 CLI 客户端与管理技能包。

#### Scenario: 所有角色都没有 CLI 入口

- **WHEN** 平台超管、运营、平台坐席或客户角色登录管理台
- **THEN** 导航与页面中不存在 CLI 发布、设备授权、在线发布或回滚入口

#### Scenario: 构建产物不含客户端

- **WHEN** 构建管理台与工作区
- **THEN** 产物与脚本中不再包含 CLI 客户端包或管理技能包

### Requirement: FAQ 主题目录作为业务读取能力

系统 SHALL 向已认证且具备读取权限域的用户提供可选 FAQ 主题元数据（`GET /api/v1/faq/themes`），站点的 FAQ 主题选择与渲染照常可用。

#### Scenario: 选择主题

- **WHEN** 客户管理员在站点 FAQ 配置中选择一个可选主题
- **THEN** 保存成功，该站点的 FAQ 门户以所选主题渲染

#### Scenario: 匿名拒绝

- **WHEN** 未登录用户请求主题目录
- **THEN** 系统返回 401

### Requirement: 版本化制品发布

系统 SHALL 由受控 CI 发布版本化的服务镜像与匹配的 Console、widget、FAQ 主题制品：制品先暂存并校验，再切换到对应的只读静态目录；`/widget/`、`/faq-assets/` 与管理台 URL 保持不变。

#### Scenario: 发布后资源版本一致

- **WHEN** CI 完成一次发布
- **THEN** 管理台、挂件脚本与 FAQ 主题资源来自同一版本，URL 不变

#### Scenario: 校验失败不切换

- **WHEN** 暂存制品的校验未通过
- **THEN** 不切换静态目录，线上仍为上一版本

### Requirement: 空卷首次部署与回滚

系统 SHALL 在没有任何历史制品的空数据卷上首次启动即可提供管理台、挂件与 FAQ 主题资源；回滚使用相容的镜像与制品完成，不依赖任何 SaaS HTTP 接口。

#### Scenario: 空卷首启

- **WHEN** 在空数据卷上以新镜像首次启动
- **THEN** `/widget/`、`/faq-assets/` 与管理台页面均可访问

#### Scenario: 回滚

- **WHEN** 运维执行回滚到上一相容版本
- **THEN** 服务与静态资源回到该版本，过程不经过 SaaS 的 HTTP 接口
