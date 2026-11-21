// M0 acceptance: real ES2024 language features executed by the ported Boa
// engine on FerrumOS (native int 0x80).  Output is deterministic.
class Point {
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
  dist() {
    return Math.sqrt(this.x * this.x + this.y * this.y);
  }
  get label() {
    return `(${this.x},${this.y})`;
  }
}

const add = (a, b) => a + b;
const p = new Point(3, 4);
const { a, b = 4 } = { a: 1 };
const [x, y] = [10, 20];
const tpl = `sum=${add(a, b)} point=${p.label} dist=${p.dist()}`;

const m = new Map([["a", 1], ["b", 2]]);
m.set("c", 3);
const s = new Set([1, 2, 2, 3, 3, 3]);

const big = 12345678901234567890n * 3n;
const re = /(\d+)-(\d+)/;
const found = re.exec("abc 12-34");
const json = JSON.stringify({ tpl, xy: x + y, map: [...m.keys()], set: [...s] });

const features = {
  class: p instanceof Point,
  arrow: add(2, 3) === 5,
  template: tpl === "sum=5 point=(3,4) dist=5",
  destructuring: a === 1 && b === 4 && x + y === 30,
  map: m.get("c") === 3 && m.size === 3,
  set: s.size === 3 && s.has(2),
  bigint: big.toString() === "37037036703703703670",
  regexp: found[1] === "12" && found[2] === "34",
  json: JSON.parse(json).tpl === tpl,
};

for (const [name, ok] of Object.entries(features)) {
  print(`${ok ? "PASS" : "FAIL"} ${name}`);
}
const failed = Object.values(features).filter((v) => !v).length;
print(`M0 ${failed === 0 ? "PASS" : "FAIL"}`);
if (failed !== 0) throw new Error("M0 feature check failed");
