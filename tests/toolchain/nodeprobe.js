// Real Node.js 18 in-guest probe.
//
// Exercises fs/crypto/zlib/JSON, compiles and loads a real N-API addon with
// the in-guest Clang, and builds a static native-ABI FerrumOS program with
// ferrum-cc.  The native program itself is run by the FerrumOS shell after
// this process exits.
'use strict';
const fs = require('fs');
const crypto = require('crypto');
const zlib = require('zlib');
const { execFileSync } = require('child_process');

const TC = '/disk/tc';
const OUT = TC + '/out';
const SRC = TC + '/src';
const DASH = '/disk/bin/dash';

function run(args, what) {
  try {
    return execFileSync(DASH, args, { encoding: 'utf8' });
  } catch (e) {
    if (e.stdout) process.stderr.write(e.stdout);
    if (e.stderr) process.stderr.write(e.stderr);
    throw new Error(`${what} failed: ${e.status}`);
  }
}

function main() {
  console.log(`NODE ${process.version} ${process.platform}`);
  const doc = { ferrum: [1, 2, 3], ok: true };
  if (JSON.stringify(JSON.parse(JSON.stringify(doc))) !== JSON.stringify(doc))
    throw new Error('json round trip');
  const hash = crypto.createHash('sha256').update('ferrum').digest('hex');
  if (!hash.startsWith('55ff')) throw new Error('sha256');
  const packed = zlib.gzipSync(Buffer.from('x'.repeat(1000)));
  if (zlib.gunzipSync(packed).length !== 1000) throw new Error('zlib');

  const addon = OUT + '/ferrumaddon.node';
  run([TC + '/wrap/clang', '-O2', '-shared', '-fPIC',
       '-I' + TC + '/node/include/node', '-o', addon,
       SRC + '/nodeaddon.c'], 'compile addon');
  const nativeAddon = require(addon);
  if (nativeAddon.add(20, 22) !== 42) throw new Error('addon add');
  if (nativeAddon.mix('ferrum', 1) !== 7) throw new Error('addon mix');
  console.log(`NODE-ADDON ${addon.split('/').pop()} add=42 mix=7`);

  const native = OUT + '/native_from_node';
  run([TC + '/wrap/ferrum-cc', '-O2', '-o', native,
       TC + '/native/src/native_hello.c'], 'compile native');
  const buf = fs.readFileSync(native);
  if (buf.toString('latin1', 0, 4) !== '\x7fELF') throw new Error('native ELF');
  const eType = buf.readUInt16LE(16);
  const eMachine = buf.readUInt16LE(18);
  const eEntry = buf.readBigUInt64LE(24);
  if (eType !== 2 || eMachine !== 62 || eEntry !== 0x10000400000n)
    throw new Error(`native shape type=${eType} machine=${eMachine} entry=${eEntry}`);
  console.log(`NODE-NATIVE-BUILD ${native} entry=0x${eEntry.toString(16)} size=${buf.length}`);

  fs.writeFileSync(OUT + '/node-probe.txt', 'written by in-guest node\n');
  if (fs.readFileSync(OUT + '/node-probe.txt', 'utf8') !==
      'written by in-guest node\n') throw new Error('fs');
  fs.unlinkSync(OUT + '/node-probe.txt');

  console.log(`NODE-OK true hash=${hash.slice(0, 8)} gzip=${packed.length}`);
}

main();
