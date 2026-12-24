# Spec Delta

## Purpose

为多站点、多供应商的 AI 客服提供统一运行时：动态 LLM 网关、pgvector 混合检索、双模式人设与留电话术状态机、线索清洗、FAQ 生成与质检，并在无可用模型时给出确定性兜底。

## ADDED Requirements

### Requirement: 多供应商 LLM 网关

系统 SHALL 按租户与场景（意图路由/深度对话/Embedding/线索清洗/质检/FAQ 生成）路由到对应供应商的会话或 Embedding 模型，并支持流式与非流式、超时与失败重试。

#### Scenario: 按场景路由与解密调用

- **WHEN** 某站点配置了主备供应商并触发 `chat_reply` 场景
- **THEN** 系统读取并解密该供应商的 `api_key_enc`，向其发起兼容请求；主供应商失败时按策略降级到备选，并返回所用模型标识

### Requirement: Hybrid RAG 混合检索

系统 SHALL 融合 pgvector 向量余弦相似度、全文检索与已发布 FAQ 进行联合召回，并严格按站点范围（全局共享或指定站点私有）隔离，按得分排序返回 top-K。

#### Scenario: 站点隔离的检索

- **WHEN** 以某站点身份执行检索，查询命中全局与其它站点私有片段
- **THEN** 结果仅包含全局共享与本站私有的片段，且按得分降序，命中携带 `sourceTitle`/`content`/`score`

### Requirement: 双模式人设与留电话术状态机

系统 SHALL 依据站点 `chatMode`（`service`/`marketing`/`hybrid`）构建人设系统提示词，按留电引导强度与触发时机决定是否展示留电卡片，并在已留电或访客婉拒时不得再次索要手机号。

#### Scenario: 已留电不再索要

- **WHEN** 会话已捕获手机号（`leadCaptured=true`）且访客继续提问
- **THEN** 回复中不出现留电卡片引导，也不再次索要联系方式

#### Scenario: 客服模式不主动留电

- **WHEN** 站点 `chatMode` 为 `service`
- **THEN** 回复不主动推销或索要手机号，仅在访客明确要求人工回电时记录联系方式

### Requirement: 前台术语防泄漏

系统 SHALL 在最终回复中对齐并去除内部术语（置信度、知识库、RAG、Hybrid RAG、Prompt、siteKey 等），对外以真人顾问口吻表达。

#### Scenario: 内部术语清洗

- **WHEN** AI 原始回复包含「置信度」「Hybrid RAG」等字眼
- **THEN** 下发的 `reply` 已将其替换为自然表达或移除，访客不可见

### Requirement: 确定性兜底

系统 SHALL 在无可用会话模型、显式转人工或金额护栏越界等情形下，返回基于知识与正则的确定性回复，并携带相应 `toolCalls`/转人工标记与 `engineMode=...-fallback`。

#### Scenario: 显式转人工兜底

- **WHEN** 访客消息含「转人工」等关键词且无配置会话模型
- **THEN** 返回转人工的确定性回复，`handoff` 为真并附 `handoffReason`，且后台收到待接管提醒

### Requirement: Embedding 归一化

系统 SHALL 将任意供应商返回的 Embedding 统一归一化到 1536 维，保持余弦语义，用于统一向量检索。

#### Scenario: 不同维度归一化

- **WHEN** 供应商返回非 1536 维向量
- **THEN** 系统将其归一化/适配到 1536 维后才写入或检索，检索语义不受供应商差异影响