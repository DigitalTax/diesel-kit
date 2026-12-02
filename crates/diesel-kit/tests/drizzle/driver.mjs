// Runs drizzle-kit's migration generator over a sequence of Drizzle schema modules.
// Usage: node driver.mjs <steps.json> <out.json>
// steps.json: [{ "module": "/abs/path/step_1.mjs", "renames": ["public.a>s.b", "t.c>d"] }, ...]
//   (tables, enums, sequences as schema.name; columns as <bare table name>.old>new; unlisted questions: create)
// out.json: one array of SQL statements per step (step 1 is diffed against an empty schema).
import { readFileSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { generateDrizzleJson, generateMigration } = require('drizzle-kit/api');
// Schema modules get drizzle-orm from here (`export default (pg, sql) => ({ ...exports })`), so they need no
// node_modules of their own and share drizzle-kit's copy.
const pg = require('drizzle-orm/pg-core');
const { sql } = require('drizzle-orm');

// drizzle-kit asks rename-or-create questions on a TTY (hanji). Answer them from the step's rename list: catch each
// prompt terminal as it is built (its constructor assigns `closable` after `view`), select the answer, press return.
let renames = new Set();
process.stdin.isTTY = true;
process.stdout.isTTY = true;
process.stdin.setRawMode = () => process.stdin;
const key = (it) => ('schema' in it ? `${it.schema || 'public'}.${it.name}` : it.name);
Object.defineProperty(Object.prototype, 'closable', {
  configurable: true,
  set(value) {
    Object.defineProperty(this, 'closable', { value, writable: true, configurable: true, enumerable: true });
    const view = this.view;
    const select = view.data ?? view.state; // columns use `data`, named items `state`
    const scope = view.tableName ? `${view.tableName}.` : '';
    const idx = select.items.findIndex((it) => it.from && renames.has(`${scope}${key(it.from)}>${key(it.to)}`));
    select.selectedIdx = Math.max(idx, 0); // 0 = create
    console.error(`drizzle-kit prompt: ${select.items.map((it) => (it.from ? `${scope}${key(it.from)}>${key(it.to)}` : `+${scope}${key(it)}`)).join(' ')} -> ${idx}`);
    setImmediate(() => process.stdin.emit('keypress', '\r', { name: 'return' }));
  },
});

const [stepsFile, outFile] = process.argv.slice(2);
const steps = JSON.parse(readFileSync(stepsFile, 'utf8'));
let prev = generateDrizzleJson({});
const out = [];
for (const step of steps) {
  const cur = generateDrizzleJson((await import(pathToFileURL(step.module).href)).default(pg, sql), prev.id);
  renames = new Set(step.renames);
  out.push(await generateMigration(prev, cur));
  prev = cur;
}
writeFileSync(outFile, JSON.stringify(out));
process.exit(0);
