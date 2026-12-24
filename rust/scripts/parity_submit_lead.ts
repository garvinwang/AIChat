// Node parity probe for WidgetController.submitLead (POST /widget/lead).
// Reads {"body": {...}, "request": {...}} from stdin and prints {ok: result} or {error: {...}}.
import 'reflect-metadata';
import fs from 'node:fs';
import { DatabaseService } from '../../apps/api/src/db/database.service.ts';
import { RedisService } from '../../apps/api/src/infra/redis.service.ts';
import { AiClientService } from '../../apps/api/src/infra/ai-client.service.ts';
import { RealtimeGateway } from '../../apps/api/src/realtime/realtime.gateway.ts';
import { CryptoService } from '../../apps/api/src/common/crypto.service.ts';
import { LeadsService } from '../../apps/api/src/modules/leads.service.ts';
import { PromptsService } from '../../apps/api/src/modules/prompts.service.ts';
import { ChatPageService } from '../../apps/api/src/modules/chat-page.service.ts';
import { WidgetController } from '../../apps/api/src/modules/widget.controller.ts';

const input = JSON.parse(fs.readFileSync(0, 'utf8'));
const db = new DatabaseService();
const redis = new RedisService();
const ai = new AiClientService();
const crypto = new CryptoService();
const realtime = new RealtimeGateway(crypto);
const leads = new LeadsService(db, ai, realtime);
const prompts = new PromptsService(db);
const chatPage = new ChatPageService(db, redis);
const controller = new WidgetController(db, redis, ai, realtime, leads, prompts, chatPage);

const req: any = {
  headers: {
    ...(input.request?.origin ? { origin: input.request.origin } : {}),
    ...(input.request?.referer ? { referer: input.request.referer } : {}),
    ...(input.request?.host ? { host: input.request.host } : {}),
    ...(input.request?.xForwardedHost ? { 'x-forwarded-host': input.request.xForwardedHost } : {}),
    ...(input.request?.xForwardedFor ? { 'x-forwarded-for': input.request.xForwardedFor } : {}),
  },
  ip: input.request?.remoteIp || 'unknown',
  protocol: 'http',
};

let output: any;
try {
  const r = await (controller as any).submitLead(input.body, req);
  output = { ok: r };
} catch (err: any) {
  const status = typeof err?.getStatus === 'function' ? err.getStatus() : 500;
  const resp = typeof err?.getResponse === 'function' ? err.getResponse() : null;
  const message =
    resp && typeof resp === 'object' ? resp.message ?? JSON.stringify(resp) : resp || err?.message || String(err);
  output = { error: { statusCode: status, message: String(message), code: resp?.code } };
}

// let background clean settle
await new Promise((r) => setTimeout(r, 900));
console.log(JSON.stringify(output));
try {
  await redis.onModuleDestroy();
} catch {}
try {
  await db.onModuleDestroy();
} catch {}
process.exit(0);
