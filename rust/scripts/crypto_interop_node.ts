// Node side of the crypto interop gate. Run from repo root via `npx tsx`.
import crypto from 'node:crypto';
import { CryptoService } from '../../apps/api/src/common/crypto.service.ts';

const c = new CryptoService();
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
  node_enc: c.encrypt(plaintext),
  node_decrypt_rust: c.decrypt(rustEnc),
  node_jwt: c.signJwt(
    {
      sub: 'u1',
      username: 'admin',
      name: 'Gate Admin',
      role: 'super_admin',
      tenantId: '11111111-1111-4111-8111-111111111111',
    },
    3600,
  ),
  node_verify_rust_jwt: c.verifyJwt(rustJwt),
  node_hmac: crypto
    .createHmac('sha256', syncSecret)
    .update('sync:sk_live_gate:conv-1:uid-1')
    .digest('hex'),
  node_handoff: nodeHandoff,
};
console.log(JSON.stringify(out));
