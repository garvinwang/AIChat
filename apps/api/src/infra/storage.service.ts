import { Injectable } from '@nestjs/common';
import { randomUUID } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

const fsp = fs.promises;

// 与 releases.controller.ts 同款仓库根解析，保证 dev(workspace cwd=apps/api) 与 prod(/app) 一致
function resolveRepoRoot(): string {
  const cwd = process.cwd();
  if (fs.existsSync(path.join(cwd, 'package.json')) && fs.existsSync(path.join(cwd, 'apps/api'))) {
    return cwd;
  }
  const up2 = path.resolve(cwd, '../..');
  if (fs.existsSync(path.join(up2, 'package.json')) && fs.existsSync(path.join(up2, 'apps/api'))) {
    return up2;
  }
  return cwd;
}

/**
 * 规范化对象键并拒绝路径穿越 / 绝对路径。
 * 返回 POSIX 风格的相对键，可安全与存储根拼接。
 */
export function sanitizeStorageKey(key: string): string {
  if (typeof key !== 'string') throw new Error('Invalid storage key');
  const normalized = path.posix.normalize(key.replace(/\\/g, '/'));
  if (
    !normalized ||
    normalized === '.' ||
    normalized === '..' ||
    normalized.startsWith('/') ||
    normalized.split('/').includes('..')
  ) {
    throw new Error('Invalid storage key');
  }
  return normalized;
}

@Injectable()
export class StorageService {
  private readonly root: string;

  constructor() {
    const envDir = process.env.STORAGE_DIR;
    if (envDir) {
      this.root = path.isAbsolute(envDir) ? envDir : path.resolve(resolveRepoRoot(), envDir);
    } else {
      this.root = path.resolve(resolveRepoRoot(), 'data/storage');
    }
  }

  private resolveKey(key: string): string {
    return path.join(this.root, sanitizeStorageKey(key));
  }

  async ping(): Promise<boolean> {
    try {
      await fsp.mkdir(this.root, { recursive: true });
      await fsp.access(this.root, fs.constants.W_OK);
      return true;
    } catch {
      return false;
    }
  }

  private async writeAtomic(abs: string, body: Buffer): Promise<void> {
    await fsp.mkdir(path.dirname(abs), { recursive: true });
    const tmp = `${abs}.tmp-${process.pid}-${Date.now()}-${randomUUID()}`;
    try {
      await fsp.writeFile(tmp, body);
      await fsp.rename(tmp, abs);
    } catch (err) {
      await fsp.rm(tmp, { force: true }).catch(() => {});
      throw err;
    }
  }

  async putTextObject(
    key: string,
    content: string,
    _contentType = 'text/plain; charset=utf-8',
  ): Promise<string> {
    const abs = this.resolveKey(key);
    await this.writeAtomic(abs, Buffer.from(content, 'utf-8'));
    return `local://${key}`;
  }

  async putBufferObject(
    key: string,
    body: Buffer,
    _contentType = 'application/octet-stream',
  ): Promise<string> {
    const abs = this.resolveKey(key);
    await this.writeAtomic(abs, body);
    return `local://${key}`;
  }

  async getBufferObject(key: string): Promise<Buffer> {
    const abs = this.resolveKey(key);
    return fsp.readFile(abs);
  }
}
