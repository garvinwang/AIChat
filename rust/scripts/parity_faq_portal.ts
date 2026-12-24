// Node parity probe for FaqPortalRenderService. Reads JSON from stdin:
//   {"action":"home|list|detail|sitemap|robots|llms","reqMeta":{...},"siteKey":...,"query":{...},"slug":...}
// Prints {"ok": ...} or {"error": {...}}.
import 'reflect-metadata';
import fs from 'node:fs';
import { DatabaseService } from '../../apps/api/src/db/database.service.ts';
import { RedisService } from '../../apps/api/src/infra/redis.service.ts';
import { FaqPortalRenderService } from '../../apps/api/src/modules/faq-portal-render.service.ts';

const input = JSON.parse(fs.readFileSync(0, 'utf8'));
const db = new DatabaseService();
const redis = new RedisService();
const svc: any = new FaqPortalRenderService(db, redis);

let output: any;
try {
  const platform = await svc.getPlatformSettings();
  const allSites = await svc.loadAllSites(platform);
  const site = input.siteKey ? allSites.find((s: any) => s.siteKey === input.siteKey) || null : null;
  const reqMeta = input.reqMeta;
  if (input.action === 'home') {
    output = { ok: await svc.renderHome(reqMeta, site, platform, allSites) };
  } else if (input.action === 'list') {
    output = { ok: await svc.renderList(reqMeta, site, platform, allSites, input.query || {}) };
  } else if (input.action === 'detail') {
    output = {
      ok: await svc.renderDetail(reqMeta, site, input.slug, platform, allSites, {
        incrementViews: input.incrementViews !== false,
      }),
    };
  } else if (input.action === 'sitemap') {
    output = { ok: await svc.renderSitemapXml(reqMeta, site, platform) };
  } else if (input.action === 'robots') {
    output = { ok: { text: svc.renderRobotsTxt(reqMeta, site, platform) } };
  } else if (input.action === 'llms') {
    output = { ok: await svc.renderLlmsTxt(reqMeta, site, platform) };
  } else {
    output = { error: { statusCode: 400, message: 'unknown action' } };
  }
} catch (err: any) {
  const status = typeof err?.getStatus === 'function' ? err.getStatus() : 500;
  const resp = typeof err?.getResponse === 'function' ? err.getResponse() : null;
  const message = resp && typeof resp === 'object' ? resp.message ?? JSON.stringify(resp) : resp || err?.message || String(err);
  output = { error: { statusCode: status, message: String(message) } };
}

console.log(JSON.stringify(output));
try {
  await redis.onModuleDestroy();
} catch {}
try {
  await db.onModuleDestroy();
} catch {}
process.exit(0);
