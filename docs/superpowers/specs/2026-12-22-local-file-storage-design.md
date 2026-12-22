# 上传文件存储本地化（移除 MinIO）设计

> 日期：2026-12-22
> 状态：待批准
> 关联请求：将上传的文件存储改为本地运行环境（本地盘），彻底移除 MinIO，简化自托管部署；在独立 git 分支上进行，主分支不受影响。

## 意图与为什么

当前后端所有「上传文件」都写进 MinIO（S3 兼容对象存储），需要多起一个容器、一套密钥、一个初始化任务与一个数据卷。自托管场景本质是单节点，对象存储没有带来多副本/横向扩展收益，反而增加了部署成本与故障面。

本改动用 **API 进程所在主机的本地文件系统** 替换 MinIO，去掉这一整套依赖。

## 目标 / 非目标 / 反目标

**目标**
- `StorageService` 对外接口（`ping` / `putTextObject` / `putBufferObject` / `getBufferObject`）保持不变，6 处消费者**零业务逻辑改动**，仅换实现。
- 彻底移除 MinIO：编排、环境变量、健康检查、AWS SDK 依赖全部清理。
- 现有对外行为不变：品牌图仍经 `GET /api/v1/public/site-assets/:id/:filename` 由 API 回读转发；发布/回滚仍以本地磁盘为主。

**非目标**
- 不做可插拔的 S3 后端（彻底移除，不留开关）。
- 不做既有 `s3://` 字串的自动数据迁移；其中知识库原文 / FAQ 归档仅为元数据、从不回读真实对象，遗留无害。**品牌图片与本地发布目录被清理后的旧发布包归档**是真实对象，升级时需将旧 MinIO 桶内容 1:1 拷贝到 `STORAGE_DIR`（见 README「从旧版 MinIO 存储升级」）。
- 不做多副本 / 分布式 / 对象存储兼容层。

**反目标（做成这样就算失败）**
- 破坏上传安全护栏：Magic Bytes 真图校验、禁 SVG、路径穿越防护。
- 改变对外 API 与公开 URL 语义。
- 影响主分支（须在独立分支完成）。

## 约束

- 在独立 git 分支上进行（提议 `feat/local-file-storage`），`main`/`master` 不动。
- 技术栈不变：Node ≥ 22、NestJS 11、ESM（`.js` 后缀 import）。
- 生产部署时 API 运行在容器内，本地存储目录必须通过绑定挂载持久化到宿主机。

## 方案（Approaches）

| 方案 | 说明 | 取舍 | 结论 |
|---|---|---|---|
| **A. 彻底移除，本地盘** | `StorageService` 换 `fs` 实现，删 MinIO | 最贴合「简化自托管」，改动干净，少一个容器/一套密钥 | ✅ 选中 |
| B. 可插拔后端（local/s3 开关） | 按 `STORAGE_BACKEND` 切换 | 短期用不上，多一层抽象与配置 | 否决 |
| C. MinIO 仅做冷备 | 保留容器但降级用途 | 仍要维护容器与密钥，与「简化」目标相悖 | 否决 |

## 已定决策（实施者的调用，请一并审阅）

1. **本地根目录**：`STORAGE_DIR` 环境变量，默认 `./data/storage`；对象键 1:1 映射为相对文件路径（键本身已是 `sites/<id>/brand/<file>` 目录风格）。目录加入 `.gitignore`。
2. **URI 约定**：`put*` 返回值由 `s3://<bucket>/<key>` 改为 `local://<key>`（沿用代码里已存在的 `local://` 兜底惯例）。
3. **fs 实现要点**：写用 `mkdir -p` + 临时文件 + `rename` 原子落盘；读用 `readFile`；`ping` 校验存储根可写；所有 `key` 做规范化并拒绝 `..` 穿越。
4. **依赖**：移除 `apps/api` 的 `@aws-sdk/client-s3`。
5. **健康检查**：`/api/health` 的依赖字段 `minio` 改名 `storage`；同步改中台类型 `console/src/lib/api.ts` 与健康条文案 `console/src/components/Layout.tsx`。
6. **编排**：生产编排新增 `./data/storage:/data/storage` 挂载 + `STORAGE_DIR=/data/storage`，删除 `minio`/`minio-init` 服务、`omnidesk_minio_data` 卷、`depends_on: minio`、`S3_ENDPOINT`。

## 改动清单（落地范围）

- **后端**：`apps/api/src/infra/storage.service.ts`（重写）、`health.controller.ts`（字段改名）；`db/seed.ts` 两处 `s3://` 示例字串改 `local://`；`knowledge.controller.ts` / `faq.service.ts` / `site-assets.controller.ts` / `releases.controller.ts` / `system.controller.ts` 均**无需逻辑改动**（透明换后端）。
- **前端**：`console/src/lib/api.ts`、`console/src/components/Layout.tsx`。
- **编排/配置**：`docker-compose.yml`、`docker-compose.prod.yml`、`.env.example`、`.env.production.example`、`.gitignore`。
- **依赖**：`apps/api/package.json` 与 `package-lock.json`（重新安装生成）。
- **文档**：`README.md` 架构图与快速开始；`docs/05` 技术栈提及（可选）；`skills/omnidesk-admin` 参考资料提及（可选，属历史文档）。

## 验证方式

1. `npm run typecheck` 与 `npm run build`。
2. 仅起 postgres + redis（不起 minio），`npm run dev:api`：上传品牌图、上传知识库文档、发布一条 FAQ，确认文件落盘 `data/storage/` 且公开 URL 可访问。
3. `GET /api/health` 返回 `dependencies.storage: ok`。
4. `docker compose config` 校验编排无 MinIO 残留引用。

## 留给实施者

- `fs` 实现与路径防护的具体写法。
- 分支的确切命名。