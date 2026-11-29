// Installed-package Node.js gate: require('fs'), require('http'), a real
// listening server, a loopback request through the event loop, and file I/O.
"use strict";
const fs = require("fs");
const http = require("http");
const os = require("os");
const { execFileSync } = require("child_process");

// Compile and load a real N-API addon with the packaged Clang and Node
// headers before starting the HTTP server.  As with pyext.c, the host does
// not produce this binary: the installed toolchain does.
const addonPath = "/disk/tc/out/pkgaddon.node";
try {
  execFileSync("/disk/bin/dash", [
    "/disk/tc/wrap/clang", "-O2", "-shared", "-fPIC",
    "-I/disk/tc/node/include/node", "-o", addonPath,
    "/disk/tc/src/nodeaddon.c",
  ], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
} catch (err) {
  if (err.stdout) process.stderr.write(err.stdout);
  if (err.stderr) process.stderr.write(err.stderr);
  console.error("PKGNODEADDON build failed");
  process.exit(1);
}
const addon = require(addonPath);
const addonOk = addon.add(20, 22) === 42 && addon.mix("ferrum", 1) === 7;
console.log("PKGNODEADDON", "add=42 mix=7", addonOk);
if (!addonOk) process.exit(1);

const out = process.argv[2] || "/disk/tc/out/pkg_node.txt";
const body = JSON.stringify({
  name: "ferrum-pkg-node",
  version: process.version,
  cpus: os.cpus().length,
  sum: Array.from({ length: 1000 }, (_, i) => i * i).reduce((a, b) => a + b, 0),
});

fs.writeFileSync(out, body + "\n");
const readBack = fs.readFileSync(out, "utf8").trim();

const server = http.createServer((req, res) => {
  res.writeHead(200, { "content-type": "text/plain" });
  res.end("pkg-node-http-ok:" + req.url);
});

let finished = false;
function finish(code) {
  if (finished) return;
  finished = true;
  server.close(() => process.exit(code));
}

server.on("error", (err) => {
  console.error("PKGNODE server error:", err.message);
  finish(2);
});

server.listen(0, "127.0.0.1", () => {
  const port = server.address().port;
  const req = http.get({ host: "127.0.0.1", port, path: "/probe" }, (res) => {
    let data = "";
    res.setEncoding("utf8");
    res.on("data", (chunk) => { data += chunk; });
    res.on("end", () => {
      const ok = res.statusCode === 200 && data === "pkg-node-http-ok:/probe" &&
                 readBack === body;
      console.log("PKGNODE", process.version, "port=" + port, "status=" + res.statusCode);
      console.log("PKGNODE body=" + data);
      console.log("PKGNODE OK", ok);
      finish(ok ? 0 : 1);
    });
  });
  req.on("error", (err) => {
    console.error("PKGNODE request error:", err.message);
    finish(3);
  });
  req.setTimeout(10000, () => {
    console.error("PKGNODE request timeout");
    req.destroy();
    finish(4);
  });
});

// If the event loop never completes the request, fail instead of hanging the
// serial gate.
setTimeout(() => {
  console.error("PKGNODE overall timeout");
  finish(5);
}, 20000).unref();
