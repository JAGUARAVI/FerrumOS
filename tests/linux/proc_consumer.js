// Real-runtime consumption probe for FerrumOS /proc and /sys.
//
// Run it with the pinned Node 22 artifact image built by
// tests/cli-agents/artifacts.py:
//
//   linux /disk/bin/dash /disk/cli/bin/node22-raw /disk/cli/guest/proc_consumer.js
//
// Node itself consumes /proc/stat and /proc/cpuinfo for os.cpus(), and sysfs's
// online CPU list for os.availableParallelism().  The rest cross-checks those
// runtime answers against the same kernel state through the file interface.
// Exit 0 and the PROC-CONSUMER-OK marker mean every assertion held.
'use strict';

const fs = require('fs');
const os = require('os');

let failures = 0;
function ok(name, cond, detail) {
  if (cond) {
    console.log(`PROC-CONSUMER-${name}-OK ${detail || ''}`.trim());
  } else {
    failures++;
    console.log(`PROC-CONSUMER-${name}-FAIL ${detail || ''}`.trim());
  }
}

function read(path) {
  return fs.readFileSync(path, 'utf8');
}

function parseCpuList(text) {
  let count = 0;
  for (const part of text.trim().split(',')) {
    const m = /^(\d+)(?:-(\d+))?$/.exec(part);
    if (!m) return -1;
    const lo = Number(m[1]);
    const hi = m[2] === undefined ? lo : Number(m[2]);
    if (hi < lo) return -1;
    count += hi - lo + 1;
  }
  return count;
}

// os.cpus() joins libuv's /proc/stat parser with /proc/cpuinfo model data.
const cpus = os.cpus();
ok('CPUS', Array.isArray(cpus) && cpus.length > 0 &&
   cpus.every(c => typeof c.model === 'string'),
   `count=${cpus.length} model=${cpus.length ? JSON.stringify(cpus[0].model) : '-'}`);

const online = parseCpuList(read('/sys/devices/system/cpu/online'));
ok('ONLINE', online > 0 && cpus.length === online,
   `cpus=${cpus.length} sysfs_online=${online}`);

const parallelism = os.availableParallelism();
ok('PARALLELISM', parallelism >= 1 && parallelism <= cpus.length,
   `available=${parallelism} cpus=${cpus.length}`);

// os.totalmem() is sysinfo(2); /proc/meminfo is generated from the same PMM
// totals, so the two views must agree within the kernel's 1 KiB rounding.
const memTotalKb = Number(/^MemTotal:\s+(\d+) kB$/m.exec(read('/proc/meminfo'))[1]);
const totalBytes = os.totalmem();
ok('MEMTOTAL', Math.abs(totalBytes / 1024 - memTotalKb) < 1024,
   `sysinfo=${totalBytes} meminfo_kb=${memTotalKb}`);
ok('MEMFREE', os.freemem() <= totalBytes,
   `free=${os.freemem()} total=${totalBytes}`);

const uptime = Number(read('/proc/uptime').split(/\s+/)[0]);
ok('UPTIME', uptime > 0 && Math.abs(os.uptime() - uptime) <= 2,
   `proc=${uptime.toFixed(2)} os=${os.uptime()}`);

const load = read('/proc/loadavg').trim().split(/\s+/);
ok('LOADAVG', load.length === 5 && load.slice(0, 3).every(v => Number.isFinite(Number(v))),
   load.join(' '));

const status = read('/proc/self/status');
const statusPid = Number(/^Pid:\s+(\d+)$/m.exec(status)[1]);
const statusThreads = Number(/^Threads:\s+(\d+)$/m.exec(status)[1]);
const statusRss = Number(/^VmRSS:\s+(\d+) kB$/m.exec(status)[1]);
ok('STATUS', statusPid === process.pid && statusThreads >= 1 && statusRss > 0,
   `pid=${statusPid} threads=${statusThreads} rss_kb=${statusRss}`);

const stat = read('/proc/self/stat');
const statPid = Number(stat.slice(0, stat.indexOf(' ')));
ok('STAT', statPid === process.pid && /\) [RSD] /.test(stat),
   `pid=${statPid} fields=${stat.trim().split(/\s+/).length}`);

const schedstat = read('/proc/self/schedstat').trim().split(/\s+/).map(Number);
ok('SCHEDSTAT', schedstat.length === 3 && schedstat.every(Number.isFinite) &&
   schedstat[0] > 0 && schedstat[2] >= 1,
   `runtime_ns=${schedstat[0]} delay_ns=${schedstat[1]} slices=${schedstat[2]}`);

const cpuset = parseCpuList(read('/proc/self/cpuset'));
ok('CPUSET', cpuset === online, `cpuset=${cpuset} online=${online}`);

const mountinfo = read('/proc/self/mountinfo').trim().split('\n');
ok('MOUNTINFO', mountinfo.length > 0 &&
   mountinfo.every(line => /^\d+ \d+ \d+:\d+ \/ .* - \S+ \S+/.test(line)) &&
   mountinfo.some(line => line.includes(' / ')),
   `rows=${mountinfo.length}`);

ok('NETSYSFS', /^([0-9a-f]{2}:){5}[0-9a-f]{2}\n$/.test(read('/sys/class/net/lo/address')),
   read('/sys/class/net/lo/address').trim());

for (const name of ['power_supply', 'thermal', 'leds', 'hwmon']) {
  const entries = fs.readdirSync(`/sys/class/${name}`);
  ok(`CLASS-${name.toUpperCase()}`, Array.isArray(entries),
     `entries=${entries.length}`);
}

if (failures !== 0) {
  console.log(`PROC-CONSUMER-FAILED failures=${failures}`);
  process.exit(1);
}
console.log('PROC-CONSUMER-OK');
