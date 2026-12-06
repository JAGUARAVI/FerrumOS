// Runtime, glibc, DNS, local HTTP/HTTPS and HOME proof for Node.
import dns from 'node:dns/promises';
import fs from 'node:fs';
import os from 'node:os';

// The gate binds the endpoints on its own ports (which parallel lanes can
// override) and records them on the runtime volume.  `read` is a dash builtin,
// so the wrapper cannot use the initrd's native-abi /bin/cat.
const TIMEOUT = Number(process.env.CLI_PROBE_TIMEOUT_MS || 60000);
const HTTP_PORT = Number(process.env.CLI_HTTP_PORT || 18080);
const HTTPS_PORT = Number(process.env.CLI_HTTPS_PORT || 18443);

console.log(`CLI-NODE-OK version=${process.version} glibc=preflight arch=${process.arch} home=${process.env.HOME}`);
console.log(`CLI-NODE-OS ${os.type()} ${os.release()}`);
const addr = await dns.lookup('example.com');
console.log(`CLI-DNS-OK example.com=${addr.address} family=${addr.family}`);
const http = await fetch(`http://10.0.2.2:${HTTP_PORT}/cli-probe`,
                         { signal: AbortSignal.timeout(TIMEOUT) });
console.log(`CLI-HTTP-OK ${http.status} ${(await http.text()).trim()}`);
const https = await fetch(`https://10.0.2.2:${HTTPS_PORT}/cli-probe`,
                          { signal: AbortSignal.timeout(TIMEOUT) });
console.log(`CLI-HTTPS-OK ${https.status} ${(await https.text()).trim()}`);
const home = process.env.HOME;
fs.mkdirSync(`${home}/node-probe`, { recursive: true });
fs.writeFileSync(`${home}/node-probe/ok`, 'CLI-HOME-OK\n');
console.log('CLI-HOME-OK ' + fs.readFileSync(`${home}/node-probe/ok`, 'utf8').trim());
