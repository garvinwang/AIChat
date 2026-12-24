// Node parity probe for AuthController + AuthGuard + CLI pairing/device endpoints.
// Reads {action, ...} from stdin and prints one JSON line.
import 'reflect-metadata';
import fs from 'node:fs';
import cookieLib from 'cookie';
import { DatabaseService } from '../../apps/api/src/db/database.service.ts';
import { RedisService } from '../../apps/api/src/infra/redis.service.ts';
import { CryptoService } from '../../apps/api/src/common/crypto.service.ts';
import { AuditService } from '../../apps/api/src/common/audit.service.ts';
import { AuthGuard } from '../../apps/api/src/common/auth.guard.ts';
import { AuthController } from '../../apps/api/src/modules/auth.controller.ts';
import { CliController } from '../../apps/api/src/modules/cli.controller.ts';

const input = JSON.parse(fs.readFileSync(0, 'utf8') || '{}');
const db = new DatabaseService();
const redis = new RedisService();
const crypto = new CryptoService();
const audit = new AuditService(db);
const auth = new AuthController(db, redis, crypto, audit);
const cli = new CliController(db, redis, crypto, audit);

function makeReq(inp: any) {
  const headers: Record<string, string> = {};
  for (const [k, v] of Object.entries(inp.headers || {})) {
    if (v !== undefined && v !== null) headers[k.toLowerCase()] = String(v);
  }
  return {
    headers,
    ip: inp.ip ?? '127.0.0.1',
    protocol: 'http',
    get(name: string) {
      return headers[name.toLowerCase()];
    },
  } as any;
}

const setCookies: string[] = [];
const res: any = {
  headers: {} as Record<string, string>,
  cookie(name: string, value: string, options: any) {
    const opts = { ...options };
    if (opts.maxAge != null) {
      const maxAge = opts.maxAge - 0;
      if (!isNaN(maxAge)) {
        opts.expires = new Date(Date.now() + maxAge);
        opts.maxAge = Math.floor(maxAge / 1000);
      }
    }
    if (opts.path == null) opts.path = '/';
    setCookies.push(cookieLib.serialize(name, String(value), opts));
    return this;
  },
  clearCookie(name: string, options: any) {
    const opts = { path: '/', ...options, expires: new Date(1) };
    delete opts.maxAge;
    setCookies.push(cookieLib.serialize(name, '', opts));
    return this;
  },
};

function normalizeError(err: any) {
  if (typeof err?.getStatus !== 'function') {
    // Mirrors Nest BaseExceptionFilter.handleUnknownError for non-HttpException errors.
    return { status: 500, body: { statusCode: 500, message: 'Internal server error' } };
  }
  const status = err.getStatus();
  const resp = typeof err?.getResponse === 'function' ? err.getResponse() : null;
  if (resp && typeof resp === 'object' && !Array.isArray(resp)) {
    return { status, body: resp };
  }
  return {
    status,
    body: { statusCode: status, message: resp ?? err?.message ?? String(err) },
  };
}

async function runGuard(req: any, scopes: string[]) {
  const reflector = {
    getAllAndOverride(key: string) {
      if (key === 'omnidesk:isPublic') return false;
      if (key === 'omnidesk:requiredScopes') return scopes;
      return undefined;
    },
  } as any;
  const guard = new AuthGuard(reflector, db, redis, crypto);
  const ctx = {
    switchToHttp: () => ({ getRequest: () => req }),
    getHandler: () => ({}),
    getClass: () => class {},
  } as any;
  await guard.canActivate(ctx);
}

let output: any;
try {
  const req = makeReq(input);
  const scopes: string[] = input.scopes || [];
  const body = input.body === undefined ? {} : input.body;
  let result: any;
  switch (input.action) {
    case 'login':
      result = await auth.login(body, req, res);
      break;
    case 'logout':
      result = await auth.logout(req, res);
      break;
    case 'me':
      await runGuard(req, scopes);
      result = await auth.me(req);
      break;
    case 'password':
      await runGuard(req, scopes);
      result = await auth.changePassword(req, body, res);
      break;
    case 'pair_start':
      result = await cli.startPairing(body, req);
      break;
    case 'pair_poll':
      result = await cli.pollPairing(body, req);
      break;
    case 'pair_pending':
      await runGuard(req, scopes);
      result = await cli.listPendingPairs();
      break;
    case 'pair_get':
      await runGuard(req, scopes);
      result = await cli.getPairingCode(input.code);
      break;
    case 'pair_approve':
      await runGuard(req, scopes);
      result = await cli.approvePairing(input.code, body, req);
      break;
    case 'pair_reject':
      await runGuard(req, scopes);
      result = await cli.rejectPairing(input.code, req);
      break;
    case 'devices':
      await runGuard(req, scopes);
      result = await cli.listDevices();
      break;
    case 'revoke':
      await runGuard(req, scopes);
      result = await cli.revokeDevice(input.id, req);
      break;
    default:
      throw new Error(`unknown action ${input.action}`);
  }
  const postActions = new Set([
    'login', 'logout', 'pair_start', 'pair_poll', 'pair_approve', 'pair_reject', 'revoke',
  ]);
  output = {
    ok: true,
    status: postActions.has(input.action) ? 201 : 200,
    body: JSON.parse(JSON.stringify(result ?? null)),
    setCookies,
  };
} catch (err: any) {
  output = { ok: false, ...normalizeError(err) };
}
// Give non-blocking guard updates (last_used_at / last_ip) a moment to finish.
await new Promise((r) => setTimeout(r, 150));
console.log(JSON.stringify(output));
try {
  await db.onModuleDestroy();
} catch {}
try {
  await redis.onModuleDestroy();
} catch {}
process.exit(0);
