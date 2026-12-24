// Runs the REAL Node WidgetController.prepareChatSession against DATABASE_URL for
// parity comparison with the Rust port. Reads {"session": {...}, "request": {...}}
// from stdin and prints {"ok": session} or {"error": {...}}.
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
const body: any = { ...input.session };
if (body.visitorName === undefined) body.visitorName = '网页访客';
if (body.visitorEmail === undefined) body.visitorEmail = 'guest@visitor.local';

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
    ...(input.request.origin ? { origin: input.request.origin } : {}),
    ...(input.request.referer ? { referer: input.request.referer } : {}),
    ...(input.request.host ? { host: input.request.host } : {}),
    ...(input.request.xForwardedHost ? { 'x-forwarded-host': input.request.xForwardedHost } : {}),
    ...(input.request.xForwardedFor ? { 'x-forwarded-for': input.request.xForwardedFor } : {}),
  },
  ip: input.request.remoteIp || 'unknown',
  protocol: 'http',
};

let output: any;
try {
  const s: any = await (controller as any).prepareChatSession(body, req);
  output = {
    ok: {
      siteId: String(s.site.id),
      siteKey: String(s.site.site_key),
      siteName: String(s.site.name),
      chatMode: s.chatMode,
      marketingConfig: s.marketingConfig,
      promptProfile: s.promptProfile,
      hmacVerified: s.hmacVerified,
      conversationId: s.conversationId,
      syncToken: s.syncToken,
      visitorId: s.visitorId,
      convStatus: s.convStatus,
      leadCaptured: s.leadCaptured,
      leadCapturedBeforeTurn: s.leadCapturedBeforeTurn,
      detectedNow: s.detectedNow,
      visitCount: s.visitCount,
      rl: s.rl,
      policy: s.policy,
      history: s.history,
      procedures: s.procedures,
      turnCount: s.turnCount,
    },
  };
} catch (err: any) {
  const status = typeof err?.getStatus === 'function' ? err.getStatus() : 500;
  const resp = typeof err?.getResponse === 'function' ? err.getResponse() : null;
  const rawMessage =
    resp && typeof resp === 'object' ? (resp.message ?? JSON.stringify(resp)) : resp || err?.message || String(err);
  output = {
    error: {
      statusCode: status,
      message: Array.isArray(rawMessage) ? rawMessage.join('; ') : String(rawMessage),
    },
  };
}

// Let the fire-and-forget lead cleaning settle deterministically.
await new Promise((r) => setTimeout(r, 800));
console.log(JSON.stringify(output));

try {
  await redis.onModuleDestroy();
} catch {}
try {
  await db.onModuleDestroy();
} catch {}
process.exit(0);
