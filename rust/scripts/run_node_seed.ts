// Runs the original Node seed implementation (runSeed + seedFaqDefaults) against
// DATABASE_URL, for parity comparison with the Rust port.
import { Pool } from 'pg';
import { runSeed } from '../../apps/api/src/db/seed.ts';
import { ensureFaqSchema, seedFaqDefaults } from '../../apps/api/src/db/faq-migrations.ts';

const pool = new Pool({ connectionString: process.env.DATABASE_URL });
console.log(await runSeed(pool));
await ensureFaqSchema(pool);
console.log(await seedFaqDefaults(pool));
await pool.end();
