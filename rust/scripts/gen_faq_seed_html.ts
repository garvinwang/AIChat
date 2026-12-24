// One-off generator: extracts the 3 starter FAQ markdown answers from
// apps/api/src/db/faq-migrations.ts and renders their HTML with the existing
// TypeScript renderer, so the Rust seed port uses byte-identical HTML.
import fs from 'node:fs';
import vm from 'node:vm';
import { renderSafeMarkdownToHtml } from '../../apps/api/src/lib/faq-markdown.ts';

const src = fs.readFileSync('apps/api/src/db/faq-migrations.ts', 'utf8');
const slugs = [
  'nextjs-spa-route-context-tracking',
  'order-logistics-textbook-delivery-guide',
  'multi-brand-private-deployment-pricing',
];

const re = /answerMd:\s*(\[[\s\S]*?\])\s*\.join\('\\n'\)/g;
const answers: string[] = [];
let m: RegExpExecArray | null;
while ((m = re.exec(src))) {
  const arr = vm.runInNewContext(`(${m[1]})`) as string[];
  answers.push(arr.join('\n'));
}
if (answers.length !== 3) throw new Error(`expected 3 answerMd blocks, got ${answers.length}`);

const out = answers.map((answerMd, i) => ({
  slug: slugs[i],
  answerMd,
  answerHtml: renderSafeMarkdownToHtml(answerMd),
}));
const target = 'rust/crates/omnidesk-server/src/migrate/faq_seed_html.json';
fs.writeFileSync(target, JSON.stringify(out, null, 2) + '\n');
console.log(`wrote ${target}: ${out.length} entries`);
