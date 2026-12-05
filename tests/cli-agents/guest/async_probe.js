// Async fs + timer/event-loop proof for the Node 22 runtime.
const fs = require('fs');
const t = setTimeout(() => { console.log('ASYNC-TIMEOUT'); process.exit(2); }, 15000);
fs.readFile('/disk/cli/guest/node_probe.mjs', 'utf8', (e, d) => {
  clearTimeout(t);
  if (e) { console.log('ASYNC-FAIL ' + e.code); process.exit(1); }
  console.log('ASYNC-OK bytes=' + d.length);
  process.exit(0);
});
