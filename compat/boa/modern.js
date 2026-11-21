// Boa 0.21 modern-JavaScript probe for FerrumOS.
//
// Everything below is plain ECMAScript executed by boa_engine, except the
// host-provided `print` native function.  Required checks fail the run;
// ES2023/ES2024 extras are reported but tolerated so the summary shows the
// engine's real coverage instead of guessing.
//
// Output contract:
//   BOA-ES2024-OK            all required checks passed
//   BOA-ES2024-FAIL          at least one required check failed
//   optional-unsupported=... ES2023/2024 extras not implemented by this build
//   globalThis.__boa_status  "ok" / "fail" (boa-js exits nonzero on "fail")

const failures = [];
const passed = [];
const optionalMissing = [];

function check(name, fn) {
  try {
    fn();
    passed.push(name);
  } catch (e) {
    failures.push(name + ": " + (e && e.message ? e.message : String(e)));
  }
}

function optional(name, fn) {
  try {
    fn();
  } catch (e) {
    optionalMissing.push(name);
  }
}

function eq(actual, expected, what) {
  if (!Object.is(actual, expected)) {
    throw new Error((what || "value") + ": expected " + String(expected) +
                    ", got " + String(actual));
  }
}

check("class fields/private/static block", () => {
  const order = [];
  class Base { base = 1; }
  class C extends Base {
    x = 10;
    #secret = 32;
    static count = 0;
    static { order.push("static"); C.count = C.name.length; }
    constructor() { super(); this.y = this.#secret + this.x; }
    #hidden() { return this.#secret; }
    reveal() { return this.#hidden(); }
  }
  const c = new C();
  eq(c.base, 1, "inherited field");
  eq(c.y, 42, "private field");
  eq(c.reveal(), 32, "private method");
  eq(C.count, 1, "static block");
  eq(order[0], "static", "static block order");
});

check("arrow functions/lexical this", () => {
  const obj = { v: 7, f() { return (() => this.v)(); } };
  eq(obj.f(), 7, "lexical this");
  const add = (a, b = 1) => a + b;
  eq(add(2), 3, "default parameter");
  eq([1, 2, 3].map(x => x * x).join(","), "1,4,9", "arrow callback");
});

check("template literals", () => {
  const name = "Ferrum";
  const n = 42;
  eq(`OS:${name} ${n + 1}`, "OS:Ferrum 43");
  eq(String.raw`a\nb`, "a\\nb", "String.raw");
  eq(`line ${[1, 2].map(x => `<${x}>`).join("")}`, "line <1><2>");
});

check("destructuring", () => {
  const { a: { b = 5 } = {}, ...rest } = { a: {}, c: 1, d: 2 };
  eq(b, 5, "nested default");
  eq(rest.c, 1, "object rest");
  const [x, , y = 9, ...zs] = [1, 2, undefined, 4, 5];
  eq(x, 1);
  eq(y, 9, "array default");
  eq(zs.join(","), "4,5", "array rest");
  const f = ({ k = 1 } = {}, [m = 2] = []) => k + m;
  eq(f(), 3, "parameter destructuring");
});

check("spread", () => {
  const arr = [1, ...[2, 3], 4];
  eq(arr.join(","), "1,2,3,4");
  const o = { a: 1, ...{ b: 2 }, c: 3 };
  eq(o.b, 2, "object spread");
  eq(Math.max(...arr), 4, "call spread");
});

check("optional chaining/nullish coalescing", () => {
  const o = { a: { b: null } };
  eq(o?.a?.b ?? "fallback", "fallback", "?? on null");
  eq(o.missing?.deep, undefined, "optional property");
  eq(o.a?.["b"], null, "optional element");
  eq(o.m?.(1), undefined, "optional call");
  eq(0 ?? 5, 0, "?? keeps 0");
  eq("" ?? "x", "", "?? keeps empty string");
});

check("logical assignment/numeric separators", () => {
  let a = null;
  a ??= 5;
  eq(a, 5, "??=");
  let b = 0;
  b ||= 7;
  eq(b, 7, "||=");
  let c = 1;
  c &&= 9;
  eq(c, 9, "&&=");
  eq(1_000_000, 1000000, "numeric separator");
});

check("Array.prototype.at/Object.hasOwn", () => {
  eq([1, 2, 3].at(-1), 3);
  eq("abc".at(1), "b");
  eq(Object.hasOwn({ x: 1 }, "x"), true);
  eq(Object.hasOwn({}, "x"), false);
});

check("Map/Set", () => {
  const m = new Map([["a", 1], ["b", 2]]);
  eq(m.get("b"), 2);
  m.set("c", 3);
  eq([...m.keys()].join(""), "abc", "Map insertion order");
  const s = new Set([1, 2, 2, 3]);
  eq(s.size, 3);
  eq(s.has(2), true);
});

check("BigInt", () => {
  const big = 2n ** 64n;
  eq(big, 18446744073709551616n, "2n**64n");
  eq((big + 1n).toString(), "18446744073709551617");
  eq(typeof big, "bigint");
});

check("RegExp", () => {
  const re = /(?<year>\d{4})-(?<month>\d{2})/u;
  const match = re.exec("2026-11");
  eq(match.groups.year, "2026", "named group");
  eq(match.groups.month, "11");
  eq("a-b-c".replaceAll("-", ":"), "a:b:c");
  eq(/foo/i.test("FOO"), true);
});

check("JSON", () => {
  const parsed = JSON.parse('{"n":1,"a":[true,null,"x"]}');
  eq(parsed.a[2], "x");
  eq(JSON.stringify({ b: 2, a: 1 }), '{"b":2,"a":1}', "key order");
  eq(JSON.stringify(JSON.parse('{"n":1234567890123456}')), '{"n":1234567890123456}',
     "safe integer round-trip");
});

check("generators", () => {
  function* gen() { yield 1; yield* [2, 3]; return 4; }
  const it = gen();
  eq(it.next().value, 1);
  eq(it.next().value, 2);
  eq(it.next().value, 3, "yield*");
  const done = it.next();
  eq(done.value, 4, "return value");
  eq(done.done, true);
});

// --- ES2023/ES2024 extras: reported, not fatal -----------------------------

optional("Object.groupBy", () => {
  const g = Object.groupBy([1, 2, 3, 4], x => (x % 2 === 0 ? "even" : "odd"));
  eq(g.even.length, 2);
});
optional("Map.groupBy", () => {
  const g = Map.groupBy([1, 2, 3, 4], x => (x % 2 === 0 ? "even" : "odd"));
  eq(g.get("odd").length, 2);
});
optional("Promise.withResolvers", () => {
  const { promise, resolve } = Promise.withResolvers();
  resolve(7);
  eq(typeof promise.then, "function");
});
optional("Array.prototype.toSorted/toReversed", () => {
  const a = [3, 1, 2];
  eq(a.toSorted().join(""), "123");
  eq(a.toReversed().join(""), "321");
  eq(a.join(""), "312", "toSorted must not mutate");
});
optional("String.prototype.isWellFormed", () => {
  eq("ok".isWellFormed(), true);
  eq("ok".toWellFormed(), "ok");
});
optional("ArrayBuffer.prototype.transfer", () => {
  const b = new ArrayBuffer(4);
  new Uint8Array(b)[0] = 9;
  const c = b.transfer();
  eq(c.byteLength, 4);
  eq(b.byteLength, 0, "detached source");
  eq(new Uint8Array(c)[0], 9);
});
optional("RegExp v flag", () => {
  const re = new RegExp("[\\p{L}--[a-z]]", "v");
  eq(re.test("A"), true);
});
optional("structuredClone", () => {
  const c = structuredClone({ a: [1, 2], m: new Map([["k", 3]]) });
  eq(c.a[1], 2);
  eq(c.m.get("k"), 3);
});
optional("Array.prototype.findLast", () => {
  eq([1, 2, 3, 4].findLast(x => x % 2 === 0), 4);
});
optional("Object.entries/fromEntries", () => {
  const o = Object.fromEntries([["a", 1], ["b", 2]]);
  eq(Object.entries(o).length, 2);
});

// --- async: this only completes if Context::run_jobs() works --------------

(async () => {
  try {
    const v = await Promise.resolve(21).then(x => x * 2);
    eq(v, 42, "await");

    const all = await Promise.all([Promise.resolve(1), 2, Promise.resolve(3)]);
    eq(all.join(","), "1,2,3", "Promise.all");

    const any = await Promise.any([
      Promise.reject(new Error("no")),
      Promise.resolve("first"),
    ]);
    eq(any, "first", "Promise.any");

    const settled = await Promise.allSettled([
      Promise.reject(new Error("no")),
      Promise.resolve("yes"),
    ]);
    eq(settled[0].status, "rejected");
    eq(settled[1].value, "yes");

    const p = new Promise(resolve => {
      Promise.resolve().then(() => resolve("microtask"));
    });
    eq(await p, "microtask", "microtask ordering");

    async function* ag() { yield 1; yield 2; }
    const vals = [];
    for await (const x of ag()) vals.push(x);
    eq(vals.join(","), "1,2", "for await");
    passed.push("async/await+Promise");
  } catch (e) {
    failures.push("async/await: " + (e && e.message ? e.message : String(e)));
  }

  if (failures.length) {
    print("BOA-ES2024-FAIL");
    for (const f of failures) print("FAIL " + f);
    globalThis.__boa_status = "fail";
  } else {
    print("BOA-ES2024-OK");
    print("required-passed=" + passed.length);
    print("optional-unsupported=" +
          (optionalMissing.length ? optionalMissing.join(",") : "none"));
    globalThis.__boa_status = "ok";
  }
  return globalThis.__boa_status;
})();
