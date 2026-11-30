// Installed-package Node.js gate: require('fs'/'crypto'/'zlib'/'os'), file I/O,
// hashing/compression and a real libuv event-loop/timer/Promise turn.
"use strict";
const fs = require("fs");
const crypto = require("crypto");
const zlib = require("zlib");
const os = require("os");

const out = process.argv[2] || "/disk/tc/out/pkg_node.txt";
const body = JSON.stringify({
  name: "ferrum-pkg-node",
  version: process.version,
  cpus: os.cpus().length,
  sum: Array.from({ length: 1000 }, (_, i) => i * i).reduce((a, b) => a + b, 0),
});

fs.writeFileSync(out, body + "\n");
const readBack = fs.readFileSync(out, "utf8").trim();
const hash = crypto.createHash("sha256").update(readBack).digest("hex");
const packed = zlib.gzipSync(Buffer.from(readBack));
const round = zlib.gunzipSync(packed).toString();

let turns = 0;
let promiseOk = false;
let finished = false;

function finish(code) {
  if (finished) return;
  finished = true;
  clearInterval(timer);
  const ok = code === 0 && readBack === body && round === readBack &&
             hash.length === 64 && promiseOk && turns === 3;
  console.log("PKGNODE-CHECK", readBack === body, round === readBack,
              hash.length, promiseOk, turns, readBack.length, body.length);
  console.log("PKGNODE", process.version, "sha256=" + hash.slice(0, 16),
              "gzip=" + packed.length);
  console.log("PKGNODE OK", ok);
  process.exit(ok ? 0 : 1);
}

Promise.resolve().then(() => {
  promiseOk = true;
  console.log("PKGNODE-PROMISE ok");
});

const timer = setInterval(() => {
  turns += 1;
  if (turns === 3) {
    console.log("PKGNODE-EVENTLOOP 3");
    setTimeout(() => finish(0), 10);
  }
}, 50);

// If the event loop never reaches three turns, fail rather than hanging.
setTimeout(() => {
  console.error("PKGNODE timeout");
  finish(1);
}, 15000).unref();
