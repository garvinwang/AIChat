// Runs the original Node ensureDefaultAdminAndRoutes against DATABASE_URL
// (used for parity comparison with the Rust bootstrap).
import { Pool } from 'pg';
import { CryptoService } from '../../apps/api/src/common/crypto.service.ts';
import { ensureDefaultAdminAndRoutes } from '../../apps/api/src/db/migrations.ts';

const pool = new Pool({ connectionString: process.env.DATABASE_URL });
const crypto = new CryptoService();
await ensureDefaultAdminAndRoutes(pool, crypto);
await pool.end();
console.log('ensureDefaultAdminAndRoutes done');
