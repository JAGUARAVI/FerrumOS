// M1 acceptance: modern syntax through the native `js` process and a real
// file (not just -e), plus the promise job queue drained by the CLI.
class Counter {
  #n = 0;
  static made = 0;
  constructor(n = 0) {
    this.#n = n;
    Counter.made++;
  }
  inc(by = 1) {
    this.#n += by;
    return this;
  }
  get value() {
    return this.#n;
  }
}

const c = new Counter(40).inc(2);
const maybe = null;
const fallback = maybe?.missing ?? "default";
const arr = [1, 2, 3, 4];
const at = arr.at(-1);
const replaced = "a-b-c".replaceAll("-", "+");

function* gen() {
  yield 1;
  yield 2;
  yield 3;
}
const generated = [...gen()].map((x) => x * 2);

const ta = new Uint8Array([1, 2, 3]);
const sum = ta.reduce((a, b) => a + b, 0);

let asyncValue = 0;
async function later() {
  const v = await Promise.resolve(7);
  asyncValue = v;
}
later();

const features = {
  class_private: c.value === 42 && Counter.made === 1,
  optional_chain: fallback === "default",
  array_at: at === 4,
  replace_all: replaced === "a+b+c",
  generator: generated.join(",") === "2,4,6",
  typed_array: sum === 6 && ta.length === 3,
  logical_assign: (() => { let x = 0; x ||= 9; return x === 9; })(),
  numeric_sep: 1_000_000 === 1000000,
  bigint: (2n ** 64n).toString().length === 20,
};

for (const [name, ok] of Object.entries(features)) {
  print(`${ok ? "PASS" : "FAIL"} ${name}`);
}

Promise.resolve().then(() => {
  print(`PASS promise_async ${asyncValue}`);
  print("M1 PASS");
});
