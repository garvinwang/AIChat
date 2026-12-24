# Spec Delta

## Purpose

为运营、坐席与超级管理员提供统一的后台与 CLI 接口：鉴权、站点/知识库/FAQ/提示词/线索/分析/发布管理，以及实时协同。

## ADDED Requirements

### Requirement: 鉴权与权限域

系统 SHALL 提供 JWT（HS256）管理员鉴权与 CLI 设备令牌（`OMD-XXXXXX` 短码配对），并按权限域（`read`/`ops:write`/`web:deploy`/`auth:admin`）限制操作，支持吊销。

#### Scenario: 未授权访问被拒

- **WHEN** 无合法令牌的请求访问后台接口
- **THEN** 返回 401；设备令牌权限域不足时拒绝对应操作

### Requirement: 后台实时协同

系统 SHALL 通过原生 WebSocket 向已鉴权的坐席推送 `conversation:updated` 与 `lead:captured` 事件，并在多实例间经 Redis Pub/Sub 扇出，保证任意坐席都能收到。

#### Scenario: 跨实例实时推送

- **WHEN** 坐席连接到实例 A，而会话事件由实例 B 处理产生
- **THEN** 坐席仍通过 Redis Pub/Sub 扇出收到该事件，无跨实例丢失

### Requirement: 线索生命周期管理

系统 SHALL 支持多渠道线索采集、AI 清洗去重、意向评分、跟进状态流转与导出，且采集渠道与入口归因保持一致。

#### Scenario: AI 清洗与去重

- **WHEN** 一条含姓名/电话/需求的新线索进入
- **THEN** 系统提取结构化字段、评分并归并到已有线索时去重，不产生重复记录

### Requirement: CLI 契约兼容

系统 SHALL 保持 `omnidesk` CLI 的现有命令与响应结构不变（health/dashboard/sites/leads/knowledge/web deploy/system deploy/rollback 等），使 CLI 迁移期零改动可用。

#### Scenario: CLI 命令原样可用

- **WHEN** 管理员运行 `omnidesk sites list --json` 等命令
- **THEN** 返回结构与既有 Node 后端完全一致，CLI 无需任何改动

### Requirement: 知识库与提示词管理

系统 SHALL 支持文档上传解析、语义分块、索引重建（含进度）、提示词版本管理、模型供应商接入与在线测试。

#### Scenario: 索引进度可观测

- **WHEN** 管理员触发知识库索引重建
- **THEN** 后台能持续读到任务进度（processed/total/百分比）直至终态