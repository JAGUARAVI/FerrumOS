import fs from 'node:fs';
const home = process.env.HOME;
const wanted = [`${home}/.claude.json`, `${home}/.claude`];
for (const p of wanted) {
  if (fs.existsSync(p)) {
    console.log(`CLI-CONFIG-OK ${p}`);
    process.exit(0);
  }
}
console.error(`CLI-CONFIG-MISSING ${wanted.join(' ')}`);
process.exit(1);
