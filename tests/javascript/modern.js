// QuickJS ES2020 conformance smoke test for FerrumOS.
//
// Everything except the final two lines runs synchronously.  The trailing
// promise chain must be drained by the engine's job queue (qjs calls
// js_std_loop after the script), so QJS-ES2020-OK is only printed when
// microtasks actually execute.  qjs script mode does this; no --std needed.

class Counter {
    #value;
    constructor(x) {
        this.#value = x;
    }
    double() {
        return this.#value * 2;
    }
}
print(`ES2020 class ${new Counter(21).double()}`);

const add = (a, b) => a + b;
print(`ES2020 arrow ${add(20, 22)}`);

const name = "FerrumOS";
print(`ES2020 template hello ${name} ${add(40, 2)}`);

const [first, second, ...rest] = [1, 2, 3, 4, 5];
const { x, y: renamed = 10 } = { x: 3 };
print(`ES2020 destructuring ${first} ${second} ${x} ${renamed} [${rest}]`);

const merged = [...[1, 2], ...[3, 4]];
print(`ES2020 spread ${merged.join(",")}`);

const m = new Map([["a", 1], ["b", 2]]);
m.set("c", 3);
print(`ES2020 map ${m.size} ${[...m.keys()].join(",")}`);

const s = new Set([1, 2, 2, 3]);
print(`ES2020 set ${s.size} ${[...s].join(",")}`);

// 16 MiB is larger than the free part of the 4..16 MiB Linux low window, so
// this also exercises FerrumOS's high anonymous mmap arena through glibc's
// malloc fallback.
const buf = new ArrayBuffer(16 * 1024 * 1024);
const bytes = new Uint8Array(buf);
bytes[0] = 7;
bytes[bytes.length - 1] = 9;
print(`ES2020 typedarray ${buf.byteLength} ${bytes[0]} ${bytes[bytes.length - 1]}`);

const big = 18446744073709551616n;
const big2 = BigInt("9007199254740993");
print(`ES2020 bigint ${big} ${big2} ${big + 1n}`);

const re = /^([a-z]+)-(\d+)$/;
const match = re.exec("abc-123");
print(`ES2020 regexp ${match[1]} ${Number(match[2])} ${re.test("abc-123")}`);

const roundTrip = JSON.parse(JSON.stringify({ a: 1, b: [2, 3] }));
print(`ES2020 json ${JSON.stringify(roundTrip)} ${roundTrip.b[1]}`);

const maybeNull = null;
const maybeObj = { seven: () => 7 };
print(`ES2020 optional ${maybeNull?.anything ?? "null"} ${maybeObj?.seven()}`);

const zero = 0;
const nada = null;
print(`ES2020 nullish ${zero ?? 99} ${nada ?? 5}`);

function* powers() {
    yield 1;
    yield 2;
    yield 4;
}
print(`ES2020 generator ${[...powers()].join(",")}`);

Promise.resolve(21)
    .then((v) => {
        print(`ES2020 promise microtask ${v * 2}`);
    })
    .then(() => {
        print("QJS-ES2020-OK");
    });
