// Node parity probe for ChatPageController.renderStandalonePage.
// Reads {"siteKey":..., "mode":"platform_path"|"custom_domain", "query":{...}, "request":{host, xForwardedHost?, xForwardedProto?, referer?}}
// Prints {statusCode, headers, body, redirectTo} or {error:{statusCode,message}, headers}.
import 'reflect-metadata';
import fs from 'node:fs';
import { DatabaseService } from '../../apps/api/src/db/database.service.ts';
import { RedisService } from '../../apps/api/src/infra/redis.service.ts';
import { ChatPageService } from '../../apps/api/src/modules/chat-page.service.ts';
import { ChatPageController } from '../../apps/api/src/modules/chat-page.controller.ts';

const input = JSON.parse(fs.readFileSync(0, 'utf8'));
const db = new DatabaseService();
const redis = new RedisService();
const svc = new ChatPageService(db, redis);
const controller = new ChatPageController(svc);

const res: any = {
  statusCode: 200,
  headers: {},
  body: null,
  redirectTo: null,
  setHeader(k: string, v: any) {
    this.headers[k.toLowerCase()] = String(v);
  },
  status(c: number) {
    this.statusCode = c;
    return this;
  },
  type(t: string) {
    this.headers['content-type'] = t;
    return this;
  },
  send(b: any) {
    this.body = b;
    return this;
  },
  redirect(s: number, loc: string) {
    this.statusCode = s;
    this.redirectTo = loc;
    return this;
  },
  json(o: any) {
    this.body = o;
    return this;
  },
};
const r = input.request || {};
const req: any = {
  headers: {
    ...(r.host ? { host: r.host } : {}),
    ...(r.xForwardedHost ? { 'x-forwarded-host': r.xForwardedHost } : {}),
    ...(r.xForwardedProto ? { 'x-forwarded-proto': r.xForwardedProto } : {}),
    ...(r.referer ? { referer: r.referer } : {}),
  },
  protocol: 'http',
};

let output: any;
try {
  await controller.renderStandalonePage({
    siteKey: input.siteKey,
    req,
    res,
    mode: input.mode || 'platform_path',
    query: input.query || {},
  });
  output = {
    statusCode: res.statusCode,
    headers: res.headers,
    body: res.body,
    redirectTo: res.redirectTo,
  };
} catch (err: any) {
  const status = typeof err?.getStatus === 'function' ? err.getStatus() : 500;
  const resp = typeof err?.getResponse === 'function' ? err.getResponse() : null;
  const message = resp && typeof resp === 'object' ? resp.message ?? JSON.stringify(resp) : resp || err?.message || String(err);
  output = {
    error: { statusCode: status, message: String(message) },
    headers: res.headers,
    statusCode: res.statusCode,
  };
}

console.log(JSON.stringify(output));
try {
  await redis.onModuleDestroy();
} catch {}
try {
  await db.onModuleDestroy();
} catch {}
process.exit(0);
