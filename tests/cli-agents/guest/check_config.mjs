// Prove the Claude user config written by the CLI is present and valid JSON.
import fs from 'node:fs';
const home = process.env.HOME;
const cfg = `${home}/.claude.json`;
if (!fs.existsSync(cfg)) {
  console.error(`CLI-CONFIG-MISSING ${cfg}`);
  process.exit(1);
}
try {
  const doc = JSON.parse(fs.readFileSync(cfg, 'utf8'));
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) throw new Error('not an object');
  console.log(`CLI-CONFIG-OK ${cfg} bytes=${fs.statSync(cfg).size}`);
} catch (e) {
  console.error(`CLI-CONFIG-INVALID ${cfg}: ${e.message}`);
  process.exit(1);
}
