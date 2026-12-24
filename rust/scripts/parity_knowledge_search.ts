// Node parity probe for KnowledgeController.hybridSearch (POST /api/v1/knowledge/search).
// Reads {"body": {...}} from stdin and prints {ok: result} or {error: {...}}.
import 'reflect-metadata';
import fs from 'node:fs';
import { DatabaseService } from '../../apps/api/src/db/database.service.ts';
import { StorageService } from '../../apps/api/src/infra/storage.service.ts';
import { AiClientService } from '../../apps/api/src/infra/ai-client.service.ts';
import { CryptoService } from '../../apps/api/src/common/crypto.service.ts';
import { AuditService } from '../../apps/api/src/common/audit.service.ts';
import { JobsService } from '../../apps/api/src/common/jobs.service.ts';
import { RealtimeGateway } from '../../apps/api/src/realtime/realtime.gateway.ts';
import { KnowledgeController } from '../../apps/api/src/modules/knowledge.controller.ts';

const input = JSON.parse(fs.readFileSync(0, 'utf8'));
const db = new DatabaseService();
const storage = new StorageService();
const ai = new AiClientService();
const crypto = new CryptoService();
const audit = new AuditService(db);
const realtime = new RealtimeGateway(crypto);
const jobs = new JobsService(db, realtime);
const controller = new KnowledgeController(db, storage, ai, crypto, audit, jobs);

let output: any;
try {
  const r = await (controller as any).hybridSearch(input.body);
  output = { ok: r };
} catch (err: any) {
  const status = typeof err?.getStatus === 'function' ? err.getStatus() : 500;
  const resp = typeof err?.getResponse === 'function' ? err.getResponse() : null;
  const message =
    resp && typeof resp === 'object' ? resp.message ?? JSON.stringify(resp) : resp || err?.message || String(err);
  output = { error: { statusCode: status, message: String(message) } };
}
console.log(JSON.stringify(output));
try {
  await db.onModuleDestroy();
} catch {}
process.exit(0);
