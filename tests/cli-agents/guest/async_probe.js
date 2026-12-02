// Async fs + timer/event-loop proof.  Run under Node 18 with the synchronous
// stdout preload (shim.js) and UV_THREADPOOL_SIZE=1.
const fs = require('fs');
const t = setTimeout(() => { console.log('ASYNC-TIMEOUT'); process.exit(2); }, 15000);
fs.readFile('/disk/cli/shim.js', 'utf8', (e, d) => {
  clearTimeout(t);
  if (e) { console.log('ASYNC-FAIL ' + e.code); process.exit(1); }
  console.log('ASYNC-OK bytes=' + d.length);
  process.exit(0);
});
