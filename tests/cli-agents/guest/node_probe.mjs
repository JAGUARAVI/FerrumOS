// Runtime, glibc, DNS, local HTTP/HTTPS and HOME proof for Node.
import dns from 'node:dns/promises';
import fs from 'node:fs';
import os from 'node:os';

console.log(`CLI-NODE-OK version=${process.version} glibc=preflight arch=${process.arch} home=${process.env.HOME}`);
console.log(`CLI-NODE-OS ${os.type()} ${os.release()}`);

const httpPort = process.argv[2] || '18080';
const httpsPort = process.argv[3] || '18443';
let rc = 0;
try {
  // IPv4 is what QEMU user-net forwards; asking for A explicitly avoids a
  // host resolver that only answers AAAA from making this a false failure.
  const addr = await dns.lookup('example.com', { family: 4 });
  console.log(`CLI-DNS-OK example.com=${addr.address} family=${addr.family}`);
} catch (e) {
  console.log(`CLI-DNS-FAIL code=${e.code} errno=${e.errno} message=${e.message}`);
}

try {
  const http = await fetch(`http://10.0.2.2:${httpPort}/cli-probe`,
    { signal: AbortSignal.timeout(30000) });
  console.log(`CLI-HTTP-OK ${http.status} ${(await http.text()).trim()}`);
} catch (e) {
  console.log(`CLI-HTTP-FAIL code=${e.code} errno=${e.errno} message=${e.message} ` +
    `cause=${e.cause && (e.cause.code || e.cause.message)}`);
  rc = 1;
}

try {
  const https = await fetch(`https://10.0.2.2:${httpsPort}/cli-probe`,
    { signal: AbortSignal.timeout(30000) });
  console.log(`CLI-HTTPS-OK ${https.status} ${(await https.text()).trim()}`);
} catch (e) {
  console.log(`CLI-HTTPS-FAIL code=${e.code} errno=${e.errno} message=${e.message} ` +
    `cause=${e.cause && (e.cause.code || e.cause.message)}`);
  rc = 1;
}

const home = process.env.HOME;
fs.mkdirSync(`${home}/node-probe`, { recursive: true });
fs.writeFileSync(`${home}/node-probe/ok`, 'CLI-HOME-OK\n');
console.log('CLI-HOME-OK ' + fs.readFileSync(`${home}/node-probe/ok`, 'utf8').trim());
process.exit(rc);
