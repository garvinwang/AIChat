# Spec Delta

## Purpose

为后端提供可水平扩展的运行时与运维基座：无状态多实例、持久化任务队列、零停机发布、schema 引导迁移与跨语言加密互操作。

## ADDED Requirements

### Requirement: 无状态水平扩展

系统 SHALL 以无状态方式运行，使任意数量实例可无差别承接流量：会话/限流/锁/接力票据状态全部外置于 Redis 或数据库，跨实例行为一致。

#### Scenario: 加实例无会话错乱

- **WHEN** 系统从 1 实例扩容到 N 实例，同一访客会话的多轮消息落到不同实例
- **THEN** 限流、一次性票据、会话上下文、实时扇出均正确，无重复消费、无状态丢失

### Requirement: 持久化任务队列

系统 SHALL 用数据库持久化异步任务（知识库重建、批量质检、FAQ 生成/挖掘），支持多 worker 通过 `FOR UPDATE SKIP LOCKED` 领取、进度上报、终态标记；进程重启不丢任务。

#### Scenario: 任务崩溃可重领

- **WHEN** 一个正在执行的 worker 实例崩溃
- **THEN** 其未完成任务在租期过后被其它 worker 重新领取并继续，任务最终到终态且不重复

### Requirement: schema 引导与迁移

系统 SHALL 以幂等、可校验的方式引导完整数据库结构：依次执行基础 DDL（含 `embedding vector`/`tsv` 列）→ 版本化迁移（`schema_migrations` 002~014）→ FAQ DDL → 种子路径，保证与既有生产库结构一致、不破坏历史版本链。

#### Scenario: 干净库与存量库收敛一致

- **WHEN** 分别对一份空库与一份存量生产库运行引导
- **THEN** 两者最终 schema 结构对业务一致，存量库历史迁移版本未被破坏或重放

### Requirement: 加密与验签互操作

系统 SHALL 在 Rust 中与既有 Node/Python 实现字节级互通：AES-256-GCM 密文（`v1:{iv}:{tag}:{data}`，密钥为 `sha256(APP_MASTER_KEY)`）、JWT（HS256）、HMAC-SHA256 `syncToken`；`v1:` 前缀才解密，`hmac_secret_enc`/`auth_config_enc` 保持明文使用。

#### Scenario: 三方密文互通

- **WHEN** 用同一 `APP_MASTER_KEY` 分别由 Node、Python、Rust 生成/解密固定样例
- **THEN** 三方密文可互相解密，令牌与 HMAC 可互相校验，结果逐字节一致

### Requirement: 零停机发布

系统 SHALL 支持前端三端静态产物在线热发布（构建→归档→静态挂载，多实例一致）与秒级回滚；服务端代码发布采用滚动/蓝绿重启，过程不断服务、不丢在途状态。

#### Scenario: 滚动发布期间在途会话不丢

- **WHEN** 后端进行滚动升级，同时有在途 SSE 会话与承接中任务
- **THEN** 旧实例优雅退出，新实例无差别接管，访客与坐席无感知、无状态丢失