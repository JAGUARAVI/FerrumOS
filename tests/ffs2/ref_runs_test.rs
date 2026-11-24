// Host property test for the FFS2 refcount run index.
//
// Every `refs_inc`/`refs_dec` in the kernel updates both the per-block refcount
// map and `RefcountRuns`.  A wrong run boundary would publish a corrupt
// refcount tree, so this test drives the index with random increments and
// decrements and compares it against a reference per-block map after every
// operation (and fully expands it periodically).
//
// Build/run: rustc -O --edition 2021 tests/ffs2/ref_runs_test.rs -o ...
#![allow(dead_code)]
extern crate alloc;

#[path = "../../kernel/src/ffs2_rw/ref_runs.rs"]
mod ref_runs;

use alloc::collections::BTreeMap;
use ref_runs::RefcountRuns;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn check(runs: &RefcountRuns, refs: &BTreeMap<u64, u32>, full: bool, fails: &mut u32) {
    if runs.block_count() != refs.len() as u64 {
        eprintln!(
            "FAIL block_count {} != refs.len {}",
            runs.block_count(),
            refs.len()
        );
        *fails += 1;
        return;
    }
    // Canonical shape: sorted, non-overlapping, adjacent runs differ in count.
    let mut prev_end = 0u64;
    let mut prev_count = 0u32;
    for (start, len, count) in runs.runs() {
        if len == 0 || count == 0 {
            eprintln!("FAIL zero run len={len} count={count} at {start}");
            *fails += 1;
            return;
        }
        if start < prev_end {
            eprintln!("FAIL overlapping run at {start} < {prev_end}");
            *fails += 1;
            return;
        }
        if start == prev_end && count == prev_count {
            eprintln!("FAIL non-canonical adjacent runs at {start}");
            *fails += 1;
            return;
        }
        prev_end = start + len as u64;
        prev_count = count;
    }
    if !full {
        return;
    }
    let mut expanded: BTreeMap<u64, u32> = BTreeMap::new();
    for (start, len, count) in runs.runs() {
        for b in start..start + len as u64 {
            if expanded.insert(b, count).is_some() {
                eprintln!("FAIL duplicate block {b} in runs");
                *fails += 1;
                return;
            }
        }
    }
    if &expanded != refs {
        eprintln!("FAIL expanded runs != reference refs");
        *fails += 1;
    }
}

fn main() -> std::process::ExitCode {
    let mut fails = 0u32;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let max_block = 512u64;
    let mut refs: BTreeMap<u64, u32> = BTreeMap::new();
    let mut runs = RefcountRuns::new();

    // Seed with 64 single-block runs, then rebuild through from_refs.
    for _ in 0..64 {
        let b = rng.below(max_block);
        if refs.insert(b, 1).is_none() {
            assert!(runs.inc(b));
        }
    }
    let rebuilt = RefcountRuns::from_refs(refs.iter().map(|(&b, &c)| (b, c)));
    check(&rebuilt, &refs, true, &mut fails);
    runs = rebuilt;

    let mut incs = 0u64;
    let mut decs = 0u64;
    let mut splits = 0u64;
    let mut prev_runs = runs.run_count();
    for step in 0..300_000u64 {
        // ~55% increments, 45% decrements; decrement only tracked blocks.
        let want_dec = !refs.is_empty() && rng.below(100) < 45;
        let b = (rng.below(max_block) / 4) * 4 + rng.below(4);
        if want_dec {
            // Bias to tracked blocks by walking forward to the next one.
            let b = refs
                .range(b..)
                .next()
                .map(|(&k, _)| k)
                .or_else(|| refs.iter().next().map(|(&k, _)| k))
                .unwrap_or(b);
            let before = *refs.get(&b).unwrap_or(&0);
            let got = runs.dec(b);
            let expect = before - 1;
            if got != Some(expect) {
                eprintln!("FAIL dec {b}: runs={got:?} expect={expect}");
                fails += 1;
            }
            if expect == 0 {
                refs.remove(&b);
            } else {
                refs.insert(b, expect);
            }
            decs += 1;
        } else {
            let before = refs.get(&b).copied().unwrap_or(0);
            if before >= 64 {
                continue;
            }
            if !runs.inc(b) {
                eprintln!("FAIL inc {b} rejected");
                fails += 1;
            }
            refs.insert(b, before + 1);
            incs += 1;
        }
        if runs.run_count() > prev_runs {
            splits += 1;
        }
        prev_runs = runs.run_count();
        check(&runs, &refs, step % 997 == 0, &mut fails);
        if fails > 0 {
            break;
        }
    }
    check(&runs, &refs, true, &mut fails);
    println!(
        "REF-RUNS incs={incs} decs={decs} final_blocks={} final_runs={} splits={splits} fails={fails}",
        runs.block_count(),
        runs.run_count()
    );

    // Phase 2: bulk contiguous allocations (the `alloc_data_run` path) mixed
    // with single decrements, checked against the same per-block model.
    let mut refs2: BTreeMap<u64, u32> = BTreeMap::new();
    let mut runs2 = RefcountRuns::new();
    let mut bulk = 0u64;
    for step in 0..80_000u64 {
        if refs2.len() < 384 && rng.below(100) < 55 {
            let start = rng.below(max_block);
            let len = 1 + rng.below(24);
            if start + len <= max_block
                && (start..start + len).all(|b| !refs2.contains_key(&b))
            {
                if !runs2.inc_run(start, len as u32) {
                    eprintln!("FAIL inc_run {start}+{len}");
                    fails += 1;
                }
                for b in start..start + len {
                    refs2.insert(b, 1);
                }
                bulk += 1;
            }
        } else if !refs2.is_empty() {
            let b = refs2
                .range(rng.below(max_block)..)
                .next()
                .map(|(&k, _)| k)
                .or_else(|| refs2.iter().next().map(|(&k, _)| k))
                .unwrap();
            let before = refs2[&b];
            if runs2.dec(b) != Some(before - 1) {
                eprintln!("FAIL bulk-dec {b}");
                fails += 1;
            }
            if before == 1 {
                refs2.remove(&b);
            } else {
                refs2.insert(b, before - 1);
            }
        }
        check(&runs2, &refs2, step % 251 == 0, &mut fails);
        if fails > 0 {
            break;
        }
    }
    check(&runs2, &refs2, true, &mut fails);
    println!(
        "REF-RUNS-BULK inc_runs={bulk} final_blocks={} final_runs={} fails={fails}",
        runs2.block_count(),
        runs2.run_count()
    );
    if fails == 0 {
        println!("REF-RUNS-OK");
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}
