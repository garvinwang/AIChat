# Spec Delta

## Purpose

让访客通过网页悬浮挂件或独立对话页与 AI 客服进行无缓冲的 SSE 流式对话，并支持无状态的会话准备、人工接管与跨端接力。

## ADDED Requirements

### Requirement: SSE 流式对话

系统 SHALL 通过 `text/event-stream` 无缓冲地流式下发 AI 回复，事件序为 `meta` →（可多次）`delta` → `done`，且在任意节点上呈现逐字输出。

#### Scenario: 首次对话完整事件序

- **WHEN** 访客对某个站点发起首条消息并请求流式回复
- **THEN** 响应头为 `text/event-stream` 且 `X-Accel-Buffering: no`，先收到命名 `meta`（含 `conversationId`/`syncToken`/`personaName` 等），随后收到≥1 条 `delta`，最后收到 `done`（含 `reply`/`confidence`/`citations`/`showLeadCard` 等）并结束连接

#### Scenario: 已转人工会话的追加消息

- **WHEN** 会话状态为 `human_active` 时访客追加消息
- **THEN** 系统不调用 AI 运行时，直接下发一条 `delta` 与一条 `done`（`status` 为 `human_active`），并将访客消息同步给坐席

### Requirement: 无状态会话准备

系统 MUST 在每轮对话从数据库中重新读取站点配置、历史消息、流程（procedures）、策略（policy）、话术（promptProfile）与轮次计数，不得依赖任何进程内会话状态。

#### Scenario: 不同实例处理同一会话的不同轮次

- **WHEN** 同一会话的连续两轮被打到两个不同的后端实例
- **THEN** 第二轮仍能取得正确的历史、策略、留电状态与轮次（与单实例一致），不因跨实例而丢上下文

### Requirement: 跨端接力票据

系统 SHALL 通过 Redis 短 TTL 一次性票据（`od:chat_ticket:*`）把在途对话上下文无丢失地接力到独立对话页；票据消费一次即失效。

#### Scenario: 票据一次性消费

- **WHEN** 挂件点击「大窗打开」生成接力票据，独立页用该票据首次加载
- **THEN** 上下文被完整迁移且票据立即失效；同一票据再次使用时被拒绝

### Requirement: 人工接管同步验签

系统 SHALL 用无状态 HMAC-SHA256 派生 `syncToken`，对访客增量拉取的人工坐席回复进行验签，并物理过滤 `internal_note` 坐席备注。

#### Scenario: 有效与无效 syncToken

- **WHEN** 访客端的 `syncToken` 合法时请求增量人工回复
- **THEN** 返回该会话的人工坐席消息且不含任何 `internal_note` 内容；`syncToken` 非法时拒绝并提示重新取数

### Requirement: 独立对话页服务端渲染

系统 SHALL 在 `/chat/:siteKey` 服务端渲染独立 AI 客服对话页首页，支持新标签页/居中独立窗/当前页三种打开模式与参数透传。

#### Scenario: 带参数打开独立页

- **WHEN** 访客以 `/chat/<siteKey>?ticket=...&from=...&entry=...` 访问
- **THEN** 返回可直接互动的独立对话页 HTML，`from/entry/ticket` 等参数被正确保留用于归因与接力