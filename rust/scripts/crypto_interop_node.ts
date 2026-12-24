// Node side of the crypto interop gate. Standalone (no legacy apps/api import).
import crypto from 'node:crypto';

const masterKey = crypto
  .createHash('sha256')
  .update(process.env.APP_MASTER_KEY || 'omnidesk_dev_master_key_replace_in_prod_32bytes', 'utf8')
  .digest();
const jwtSecret = process.env.JWT_SECRET || 'omnidesk_dev_jwt_secret_replace_in_prod';

function encrypt(plaintext: string): string {
  const iv = crypto.randomBytes(12);
  const cipher = crypto.createCipheriv('aes-256-gcm', masterKey, iv);
  const encrypted = Buffer.concat([cipher.update(plaintext, 'utf8'), cipher.final()]);
  const tag = cipher.getAuthTag();
  return `v1:${iv.toString('base64')}:${tag.toString('base64')}:${encrypted.toString('base64')}`;
}

function decrypt(ciphertext: string): string {
  if (!ciphertext) return '';
  if (!ciphertext.startsWith('v1:')) return ciphertext;
  const parts = ciphertext.split(':');
  if (parts.length !== 4) throw new Error('Invalid encrypted payload format');
  const iv = Buffer.from(parts[1], 'base64');
  const tag = Buffer.from(parts[2], 'base64');
  const data = Buffer.from(parts[3], 'base64');
  const decipher = crypto.createDecipheriv('aes-256-gcm', masterKey, iv);
  decipher.setAuthTag(tag);
  return Buffer.concat([decipher.update(data), decipher.final()]).toString('utf8');
}

function signJwt(payload: Record<string, unknown>, ttlSec = 3600): string {
  const now = Math.floor(Date.now() / 1000);
  const header = Buffer.from(JSON.stringify({ alg: 'HS256', typ: 'JWT' })).toString('base64url');
  const body = Buffer.from(JSON.stringify({ ...payload, iat: now, exp: now + ttlSec })).toString(
    'base64url',
  );
  const sig = crypto.createHmac('sha256', jwtSecret).update(`${header}.${body}`).digest('base64url');
  return `${header}.${body}.${sig}`;
}

function verifyJwt(token: string): Record<string, unknown> | null {
  try {
    const parts = token.split('.');
    if (parts.length !== 3) return null;
    const [header, body, sig] = parts;
    const expected = crypto
      .createHmac('sha256', jwtSecret)
      .update(`${header}.${body}`)
      .digest('base64url');
    const a = Buffer.from(sig);
    const b = Buffer.from(expected);
    if (a.length !== b.length || !crypto.timingSafeEqual(a, b)) return null;
    const parsed = JSON.parse(Buffer.from(body, 'base64url').toString('utf8'));
    if (!parsed.exp || parsed.exp < Math.floor(Date.now() / 1000)) return null;
    return parsed;
  } catch {
    return null;
  }
}

const plaintext = 'interop-sample-中文-123';
const rustEnc = process.env.RUST_ENC || '';
const rustJwt = process.env.RUST_JWT || '';
const syncSecret =
  process.env.JWT_SECRET ||
  process.env.SESSION_SECRET ||
  process.env.ENCRYPTION_KEY ||
  'omnidesk-widget-sync-fallback-key';

const now = Math.floor(Date.now() / 1000);
const exp = now + 7200;
const nodeHandoff = `${exp}.${crypto
  .createHmac('sha256', syncSecret)
  .update(`hauth:sk_live_gate:uid-1:${exp}`)
  .digest('hex')}`;

const out = {
  node_enc: encrypt(plaintext),
  node_decrypt_rust: decrypt(rustEnc),
  node_jwt: signJwt(
    {
      sub: 'u1',
      username: 'admin',
      name: 'Gate Admin',
      role: 'super_admin',
      tenantId: '11111111-1111-4111-8111-111111111111',
    },
    3600,
  ),
  node_verify_rust_jwt: verifyJwt(rustJwt),
  node_hmac: crypto
    .createHmac('sha256', syncSecret)
    .update('sync:sk_live_gate:conv-1:uid-1')
    .digest('hex'),
  node_handoff: nodeHandoff,
};
console.log(JSON.stringify(out));
