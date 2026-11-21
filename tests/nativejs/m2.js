// M2 acceptance: native timers, fetch over SYS_SOCKET, and bounded storage.
const base = "http://10.0.2.2:8010/m2.txt";

localStorage.setItem("k", "v42");
localStorage.setItem("k2", "second");
sessionStorage.setItem("s", "session");
print(`PASS storage ${localStorage.getItem("k")} len=${localStorage.length} key0=${localStorage.key(0)}`);
print(`PASS session ${sessionStorage.getItem("s")} local_sees=${localStorage.getItem("s")}`);

const t0 = performance.now();
setTimeout(() => {
  const dt = performance.now() - t0;
  print(`PASS timer ${dt >= 20 && dt < 5000} dt=${Math.round(dt)}`);
}, 30);

let ticks = 0;
const interval = setInterval(() => {
  ticks++;
  if (ticks === 3) {
    clearInterval(interval);
    print(`PASS interval ${ticks}`);
  }
}, 5);

queueMicrotask(() => print("PASS microtask"));
print(`PASS performance ${performance.now() >= 0}`);
const now = new Date();
print(`PASS date ${now.getUTCFullYear() >= 2024 && now.getTime() > 0} ${now.getUTCFullYear()}`);

fetch(base)
  .then((r) => {
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.text();
  })
  .then((body) => {
    print(`PASS fetch ${body.trim()}`);
    print("M2 PASS");
  })
  .catch((e) => {
    print(`FAIL fetch ${e}`);
    throw e;
  });
