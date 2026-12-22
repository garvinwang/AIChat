# 上传文件存储本地化（移除 MinIO）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 将后端所有「上传文件」从 MinIO（S3）切换到 API 进程所在主机的本地文件系统，并彻底移除 MinIO 的全部部署依赖。

**Architecture:** 保持 `StorageService` 对外接口（`ping` / `putTextObject` / `putBufferObject` / `getBufferObject`）不变，仅把内部实现从 AWS S3 换成 `node:fs`。6 处消费者无需逻辑改动，透明换后端；品牌图仍经 API 回读转发、发布包仍以本地 `data/releases` 磁盘为源。删除 MinIO 容器/卷/密钥/依赖/SDK，健康检查字段 `minio` 改名 `storage`。

**Tech Stack:** Node ≥ 22、NestJS 11、TypeScript ESM（`.js` 后缀 import）、`node:fs`、Docker Compose v2。

**Spec:** [docs/superpowers/specs/2026-12-22-local-file-storage-design.md](../specs/2026-12-22-local-file-storage-design.md)

## Global Constraints

- 在独立分支 `feat/local-file-storage` 上实施，`main` 全程不动。
- `StorageService` 四个公开方法签名与返回形制不变（仅 `put*` 返回值由 `s3://<bucket>/<key>` 改为 `local://<key>`）。
- 本地存储根目录环境变量 `STORAGE_DIR`，默认 `./data/storage`（相对仓库根解析），绝对路径则直接用。
- 所有 object key 必须做路径清洗：拒绝对 `/` 开头与 `..` 段。
- 健康检查依赖字段 `minio` → `storage`（API、中台类型、健康条文案三处一致）。
- 生产编排用绝对 `STORAGE_DIR=/data/storage`，并绑定挂载 `./data/storage:/data/storage`。
- 上传安全护栏不变：Magic Bytes 真图校验、禁 SVG、Path 穿越防护。

## Review Focus

1. **对象键路径穿越**（`..` 段或 `/` 开头）：必须被 `sanitizeKey` 拒绝，写入只落在 `STORAGE_DIR` 内。→ 由 Task 1 的清洗测试步骤钉死。
2. **存储根首次启动不存在/不可写**：`put*` 前自动 `mkdir -p`，`ping` 返回 `false` 而非抛错，`/api/health` 降级为 `degraded` 不崩溃。→ Task 1 测试步骤 + Task 7 集成验证。
3. **并发读写同键 / 大二进制**：写入用「临时文件 + `rename`」原子落盘，避免并行的公开读拿到半截文件。→ Task 1 实现步骤。
4. **GET 时对象已不存在（如品牌图被删）**：`getBufferObject` 抛 `ENOENT`，由调用方现有 `catch` 转 404，行为与现状一致。→ Task 7 集成验证。
5. **DB 中遗留的旧 `s3://` 字串**：仅元数据、从不回读真实对象，无害，无需运行时迁移。→ Task 2 仅清理 seed，说明于提交信息。

---

### Task 0: 建立工作分支

**Files:** 无代码改动。

- [ ] **Step 1: 确认当前分支干净并切出独立分支**

```bash
git status --porcelain
git checkout -b feat/local-file-storage
```

Expected: 工作区无未提交改动（设计文档除外），新分支创建成功且 `git branch --show-current` 输出 `feat/local-file-storage`。

（本任务不 commit。若设计文档 `docs/superpowers/specs/2026-12-22-local-file-storage-design.md` 尚未提交，先单独 `git add docs/superpowers/specs/...` 提交之。）

---

### Task 1: `StorageService` 本地 `fs` 重写

**Files:**
- Modify: `apps/api/src/infra/storage.service.ts`

**Interfaces:**
- Consumes: 无（独立改造）。
- Produces: `StorageService` 保持方法 `ping(): Promise<boolean>`、`putTextObject(key, content, contentType?): Promise<string>`、`putBufferObject(key, body, contentType?): Promise<string>`、`getBufferObject(key): Promise<Buffer>`；返回 URI 为 `local://<key>`；导出纯函数 `sanitizeStorageKey(key: string): string`（供测试与复用）。

- [ ] **Step 1: 移除 S3 相关 import 与 S3Client 字段**

删除 `@aws-sdk/client-s3` 的 import，删除 `this.s3`、`this.bucket` 字段，构造器只计算存储根：

```ts
// 与 releases.controller.ts 同款仓库根解析，保证 dev(workspace cwd=apps/api) 与 prod(/app) 一致
function resolveRepoRoot(): string {
  const cwd = process.cwd();
  if (fs.existsSync(path.join(cwd, 'package.json')) && fs.existsSync(path.join(cwd, 'apps/api'))) return cwd;
  const up2 = path.resolve(cwd, '../..');
  if (fs.existsSync(path.join(up2, 'package.json')) && fs.existsSync(path.join(up2, 'apps/api'))) return up2;
  return cwd;
}
```

构造器：`this.root = process.env.STORAGE_DIR ? (path.isAbsolute(process.env.STORAGE_DIR) ? process.env.STORAGE_DIR : path.resolve(resolveRepoRoot(), process.env.STORAGE_DIR)) : path.resolve(resolveRepoRoot(), 'data/storage');`

- [ ] **Step 2: 实现 `sanitizeStorageKey` 并写清洗测试**

`export function sanitizeStorageKey(key: string): string`：将 `\` 归一为 `/`；`path.normalize(key)`；若结果为 `.`、`..`、以 `/` 开头、或以 `..` 为某段（`split('/').includes('..')`）则 `throw new Error('Invalid storage key')`；否则 `path.join(this.root, normalized)` 返回绝对路径。

在 `apps/api/src/infra/storage.service.ts` 内注释中附带校验用例；用一条临时命令验证（不留常驻测试框架）：

Run: `npx tsx -e "import { sanitizeStorageKey } from './apps/api/src/infra/storage.service.js'; const bad=['../x','/abs','a/../../b']; for(const k of bad){ try{ sanitizeStorageKey(k); throw new Error('should reject '+k); }catch{} } console.log('reject-ok')"`
Expected: `reject-ok`（三个恶意键全部抛错，正常键 `sites/x/brand/a.png` 通过）。

（若 `tsx -e` 无法正确解析 ESM 路径，改用等价的一次性 `src/infra/__smoke__.ts` 脚本执行后删除，脚本内容同上。）

- [ ] **Step 3: 实现四个方法**

- `ping()`：`try { await fs.mkdir(this.root, { recursive: true }); await fs.access(this.root, fs.constants.W_OK); return true; } catch { return false; }`
- `putTextObject(key, content, contentType='text/plain; charset=utf-8')`：`const abs = sanitizeStorageKey(key)`；`mkdir(dirname(abs), {recursive})`；写临时文件 `abs + '.tmp-' + process.pid + '-' + Date.now()` 后 `fs.rename` 原子替换；返回 `local://${key}`（`contentType` 参数保留但本地盘不落元数据，仅维持签名兼容）。
- `putBufferObject(key, body, contentType='application/octet-stream')`：同 `putTextObject`，写 `body`；返回 `local://${key}`。
- `getBufferObject(key)`：`const abs = sanitizeStorageKey(key)`；`return fs.readFile(abs)`（不存在抛 `ENOENT`，调用方已 `catch`）。

- [ ] **Step 4: 类型检查通过**

Run: `npm run typecheck --workspace=@omnidesk/api`
Expected: 无错误。确认 `site-assets/knowledge/faq/releases/system` 等调用处无需改动即可编译。

- [ ] **Step 5: Commit**

```bash
git add apps/api/src/infra/storage.service.ts
git commit -m "refactor(api): switch StorageService to local filesystem"
```

---

### Task 2: 后端接线整改（健康字段 + seed 示例）

**Files:**
- Modify: `apps/api/src/modules/health.controller.ts`
- Modify: `apps/api/src/db/seed.ts:674` 与 `:727`

**Interfaces:**
- Consumes: Task 1 的 `StorageService.ping()`。
- Produces: `/api/health` 返回 `dependencies.storage`（取代 `dependencies.minio`）；`status` 按 `pgOk && redisOk && storageOk` 判定。

- [ ] **Step 1: 改健康检查字段名与判定**

`health.controller.ts`：变量 `s3Ok` → `storageOk`；`status:` 改为 `pgOk && redisOk && storageOk ? 'ok' : 'degraded'`；`dependencies` 内 `minio: storageOk ? 'ok' : 'error'` → `storage: storageOk ? 'ok' : 'error'`。

- [ ] **Step 2: seed 示例 `s3://` 改 `local://`**

`seed.ts` 仅改两处字串：`s3://omnidesk-assets/docs/enterprise-pricing-whitepaper.pdf` → `local://docs/enterprise-pricing-whitepaper.pdf`；`s3://omnidesk-assets/docs/widget-sdk-spa-guide.md` → `local://docs/widget-sdk-spa-guide.md`。

- [ ] **Step 3: 类型检查**

Run: `npm run typecheck --workspace=@omnidesk/api`
Expected: 无错误。

- [ ] **Step 4: Commit**

```bash
git add apps/api/src/modules/health.controller.ts apps/api/src/db/seed.ts
git commit -m "refactor(api): rename health dependency minio -> storage, seed uses local://"
```

---

### Task 3: 中台健康字段与文案

**Files:**
- Modify: `apps/console/src/lib/api.ts:96`
- Modify: `apps/console/src/components/Layout.tsx:343`

**Interfaces:**
- Consumes: 无（纯前端类型与文案，对齐 Task 2 的 `dependencies.storage`）。

- [ ] **Step 1: 类型字段改名**

`api.ts` 的 `HealthStatus.dependencies`：`minio: string;` → `storage: string;`。

- [ ] **Step 2: 健康条文案更新**

`Layout.tsx` 第 343 行 `title="PostgreSQL / Redis / MinIO / AI Engine 实时连通状态"` → `title="PostgreSQL / Redis / 本地存储 / AI Engine 实时连通状态"`。（`allHealthy` 第 90 行依赖的是 `health.status` 与 `aiEngine`，逻辑不变。）

- [ ] **Step 3: 类型检查**

Run: `npm run typecheck --workspace=@omnidesk/console`
Expected: 无错误。

- [ ] **Step 4: Commit**

```bash
git add apps/console/src/lib/api.ts apps/console/src/components/Layout.tsx
git commit -m "refactor(console): rename health dependency minio -> storage"
```

---

### Task 4: 移除 AWS SDK 依赖

**Files:**
- Modify: `apps/api/package.json`
- Modify: `package-lock.json`（由 npm 重新生成）

- [ ] **Step 1: 删除依赖声明**

`apps/api/package.json` 的 `dependencies` 中删除 `"@aws-sdk/client-s3": "^3.750.0",`。

- [ ] **Step 2: 重新安装并校验 lock**

Run: `npm install`
Expected: 命令成功；`grep -c "@aws-sdk" package-lock.json` 输出 `0`。

- [ ] **Step 3: 全量类型检查（确认无残留 import）**

Run: `npm run typecheck`
Expected: 无错误，且 `grep -r "@aws-sdk" apps packages` 无输出。

- [ ] **Step 4: Commit**

```bash
git add apps/api/package.json package-lock.json
git commit -m "chore(api): drop @aws-sdk/client-s3 dependency"
```

---

### Task 5: 编排与配置移除 MinIO

**Files:**
- Modify: `docker-compose.yml`
- Modify: `docker-compose.prod.yml`
- Modify: `.env.example`
- Modify: `.env.production.example`
- Modify: `.gitignore`

- [ ] **Step 1: 基础编排删除 minio**

`docker-compose.yml`：删除 `minio:` 与 `minio-init:` 两个 service 块（第 51-91 行）、`gateway.depends_on` 中的 `minio: condition: service_healthy`、文件末尾 `volumes.omnidesk_minio_data`。

- [ ] **Step 2: 生产编排改造**

`docker-compose.prod.yml`：`api.depends_on` 删除 `minio: condition: service_healthy`（第 43-44 行）；`api.environment` 删除 `S3_ENDPOINT: http://minio:9000`，新增 `STORAGE_DIR: /data/storage`；`api.volumes` 新增 `- ./data/storage:/data/storage`；顶部第 3 行注释删去 `minio`。

- [ ] **Step 3: 环境变量样例**

`.env.example`：删除第 28-34 行 MinIO 块，新增说明与 `STORAGE_DIR=./data/storage`。
`.env.production.example`：删除第 32-38 行 MinIO 块，新增 `STORAGE_DIR=/data/storage`。

- [ ] **Step 4: gitignore 与校验**

`.gitignore`：`data/releases/` 旁新增 `data/storage/`。

Run: `docker compose -f docker-compose.yml -f docker-compose.prod.yml config >/dev/null && echo valid`
Expected: `valid`，且 `grep -ri "minio\|S3_ENDPOINT" docker-compose*.yml .env.example .env.production.example` 无输出。

- [ ] **Step 5: Commit**

```bash
git add docker-compose.yml docker-compose.prod.yml .env.example .env.production.example .gitignore
git commit -m "chore(infra): remove MinIO, add local storage volume"
```

---

### Task 6: 文档更新

**Files:**
- Modify: `README.md`
- Modify: `docs/05-技术栈调研与完整开发方案.md`（可选，仅技术栈提及）

- [ ] **Step 1: README 架构图与快速开始**

`README.md`：架构图 `S3[("MinIO (S3 兼容)...")]` 节点改为 `FS[("本地磁盘 (data/storage)\n品牌素材 / 知识库原始文档")]`，`SITE --> S3` 改为 `SITE --> FS`；第 136 行目录树 `MinIO/S3 对象存储服务` 描述改为本地存储；快速开始「方式三」第 234 行启动基础依赖注释删去 MinIO `:9100` 提及，若「方式一/二」提及 MinIO 一并删改。

- [ ] **Step 2: 校验无成就性 MinIO 引用**

Run: `grep -n "MinIO\|minio\|S3_ENDPOINT" README.md`
Expected: 无输出（历史文档 `docs/06`、`docs/10`、`skills/omnidesk-admin` 中的 MinIO 作为「历史迭代记录」可保留，不改）。

- [ ] **Step 3: Commit**

```bash
git add README.md docs/05-技术栈调研与完整开发方案.md
git commit -m "docs: reflect local filesystem storage, drop MinIO"
```

---

### Task 7: 集成自测（可出环境验收）

**Files:** 无（仅运行验证）。

- [ ] **Step 1: 仅起数据库与缓存，不起 minio**

```bash
docker compose up -d postgres redis
npm run db:migrate
npm run dev:api   # 另开终端；AI 引擎知识解析可选
```

Expected: API 启动无 `S3`/`minio` 报错；`GET http://127.0.0.1:3100/api/health` 返回 `dependencies.storage: "ok"`、`status: "ok"`（对刚部署可接受 `degraded`，但 `storage` 必须为 `ok`）。

- [ ] **Step 2: 上传品牌图落盘且可公开访问**

通过中台「多站点接入 → 品牌素材」上传一张 PNG，或直接 `curl -F "file=@x.png" http://127.0.0.1:3100/api/v1/sites/<id>/assets/upload`（带 ops:write 鉴权）。
Expected: 返回 `url: /api/v1/public/site-assets/<id>/<uuid>.png`；`ls data/storage/sites/<id>/brand/` 有该文件；访问该公开 URL 返回图片。

- [ ] **Step 3: 知识库文档与 FAQ 落盘**

创建一条 file 型知识源并发布一条 FAQ。
Expected: `ls data/storage/knowledge data/storage/faqs` 出现对应 `.md`/`.html` 文件；中台知识源 `sourceUrl` 显示 `local://…`。

- [ ] **Step 4: 结束并报告**

```bash
docker compose down
```

报告：三项验证结果与 `data/storage` 落盘样例；确认未触碰 `main`。

---

## 完成定义

- [ ] `feat/local-file-storage` 分支包含全部改动，`main` 零改动。
- [ ] `npm run typecheck` 与 `npm run build` 全绿。
- [ ] 仓库内（除历史文档）无 `minio` / `S3_ENDPOINT` / `@aws-sdk` 活动引用。
- [ ] `docker compose config` 通过，编排无 MinIO 服务。
- [ ] 集成自测：上传/公开访问/健康检查均走本地盘。