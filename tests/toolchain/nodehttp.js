// In-guest Node.js gate: timers, promises, HTTP client+server on the guest
// loopback, streams and filesystem.  No host network is involved: the server
// binds 127.0.0.1 on an ephemeral port and the client fetches it through the
// FerrumOS Linux-ABI socket path.
'use strict';
const fs = require('fs');
const http = require('http');
const { promisify } = require('util');

const sleep = promisify(setTimeout);

async function main() {
  console.log(`NODEHTTP ${process.version} ${process.platform}`);

  // ---- timers and microtasks --------------------------------------------
  const order = [];
  setTimeout(() => order.push('timeout'), 5);
  setImmediate(() => order.push('immediate'));
  queueMicrotask(() => order.push('microtask'));
  await Promise.resolve().then(() => order.push('promise'));
  // Drain a few turns so libuv's check phase (setImmediate) runs.  A single
  // 30 ms sleep is not enough on the emulated guest: the timer callback and
  // the check phase need a later loop turn.
  for (let i = 0; i < 5 && !order.includes('immediate'); i++)
    await sleep(20);
  if (!order.includes('timeout') || !order.includes('immediate') ||
      !order.includes('microtask') || !order.includes('promise'))
    throw new Error(`timers missing: ${order}`);
  console.log(`NODETIMER order=${order.join(',')}`);

  // ---- HTTP server and client over guest loopback ----------------------
  const server = http.createServer((req, res) => {
    const body = JSON.stringify({ path: req.url, ferrum: 42,
                                  ua: req.headers['x-ferrum'] || null });
    res.writeHead(200, { 'Content-Type': 'application/json',
                         'Content-Length': Buffer.byteLength(body) });
    res.end(body);
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const port = server.address().port;

  const get = (path) => new Promise((resolve, reject) => {
    const req = http.get({ host: '127.0.0.1', port, path,
                           headers: { 'x-ferrum': 'probe' } }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode,
                                    body: Buffer.concat(chunks).toString() }));
    });
    req.on('error', reject);
    req.setTimeout(20000, () => req.destroy(new Error('http timeout')));
  });

  const first = await get('/alpha');
  const doc = JSON.parse(first.body);
  if (first.status !== 200 || doc.ferrum !== 42 || doc.path !== '/alpha' ||
      doc.ua !== 'probe')
    throw new Error(`http client/server mismatch: ${first.status} ${first.body}`);
  console.log(`NODEHTTP port=${port} status=${first.status} ` +
              `value=${doc.ferrum} path=${doc.path}`);

  // Sequential requests prove the listening socket survives a completed
  // connection (the guest TCP stack is not one-shot).
  const second = await get('/beta');
  if (JSON.parse(second.body).path !== '/beta')
    throw new Error('second http request failed');
  await new Promise((resolve) => server.close(resolve));
  console.log('NODEHTTP-SERVER requests=2');

  // ---- fs stream round trip --------------------------------------------
  const base = process.env.NODEPROBE_DIR || '/disk/tc/out';
  const path = base + '/node-http-probe.txt';
  await fs.promises.writeFile(path, 'written by in-guest node http probe\n');
  const text = await fs.promises.readFile(path, 'utf8');
  await fs.promises.unlink(path);
  if (text !== 'written by in-guest node http probe\n')
    throw new Error('fs round trip');
  console.log('NODEHTTP-FS ok=1');
  console.log('NODEHTTP-OK true');
}

main().catch((e) => {
  console.error(`NODEHTTP-FAIL ${e && e.stack ? e.stack : e}`);
  process.exit(1);
});
