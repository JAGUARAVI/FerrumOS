#!/usr/bin/env python3
"""FerrumFS2 persistent snapshots (M2 kernel slice).

The test builds a host FFS2 image, creates snapshots through the kernel shell,
mutates the live filesystem, mounts the snapshot read-only, and checks exact old
and new bytes.  It also proves:

  * snapshot records survive a clean remount;
  * `ffs2snap delete` sweeps only blocks no remaining snapshot needs;
  * a snapshot view is EROFS and cannot be deleted while mounted;
  * host `fsck.ffs2 --check` and `ffs2-read --snapshot NAME cat` accept
    kernel-created snapshots and retain the old data;
  * the host writer refuses a snapshot volume explicitly, and accepts the
    image again after the last snapshot is deleted;
  * power cuts before/after superblock publication leave a strictly clean
    image in either the old or the new state, and a torn primary/backup pair
    is recovered by `fsck --recover` with the snapshot intact.

QEMU runs TCG on this host, so every crash scenario is one boot.  The suite
deliberately does not claim rollback, writable snapshots or host snapshot
creation.
"""

import os
import re
import shutil
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import ffs2_rw_test as H  # noqa: E402  (shared QEMU/host-tool helpers)

MKDIR = H.MKDIR
WRITE = H.WRITE
READ = H.READ
FSCK = H.FSCK
PROMPT = H.PROMPT
PANIC = H.PANIC
CRASH_MARK = H.CRASH_MARK

_counter = [0]


def run_cmd(q, text, timeout=300):
    """Run a shell line and wait for a following echo marker.

    The marker removes the serial timing ambiguity where a TCG guest prints the
    prompt before the last output bytes of the command.
    """
    _counter[0] += 1
    mark = f"__SNAP_M{_counter[0]}__"
    q.send_nowait(text + "\necho " + mark)
    out = q.read_until(mark.encode(), timeout)
    q.read_until(PROMPT, 10)
    s = H.strip(out)
    if not out:
        raise RuntimeError(f"`{text}` produced no output before {mark}")
    if PANIC.search(out):
        raise RuntimeError(f"`{text}` produced a panic marker:\n{s[-800:]}")
    return s


def fsck(image, recover=False):
    r = H.run([FSCK, "--check"] + (["--recover"] if recover else []) + ["--image", image])
    return r


def snapshot_count(image, recover=False):
    r = fsck(image, recover=recover)
    if r.returncode != 0:
        return None
    m = re.search(r"snapshots (\d+)", r.stdout.decode())
    return int(m.group(1)) if m else None


def live_cat(image, path):
    return H.read_cat(image, path)


def snap_cat(image, label, path):
    r = H.run([READ, "--image", image, "--snapshot", label, "cat", path])
    if r.returncode != 0:
        raise RuntimeError(
            f"ffs2-read --snapshot {label} cat {path} failed: {r.stderr.decode()}"
        )
    return r.stdout


def snap_list(image):
    r = H.run([READ, "--image", image, "snapshots"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-read snapshots failed: {r.stderr.decode()}")
    return r.stdout.decode("utf-8", "replace")


def make_fixture(work):
    old = b"OLD-DATA-0123456789\n" * 100
    nested = b"snapshot-nested\n"
    data = bytes((i * 17 + 3) & 0xFF for i in range(9000))
    for name, blob in (("old.txt", old), ("nested.txt", nested), ("data.bin", data)):
        with open(os.path.join(work, name), "wb") as f:
            f.write(blob)
    image = os.path.join(work, "fixture.img")
    r = H.run([MKDIR, "--size-mb", "64", "--label", "SNAPM2", "--out", image])
    if r.returncode != 0:
        raise RuntimeError(f"mkfs.ffs2 failed:\n{r.stderr.decode()}")
    script = os.path.join(work, "fixture.script")
    with open(script, "w") as f:
        f.write(f"create /old.txt\nwritefile /old.txt 0 {os.path.join(work, 'old.txt')}\n")
        f.write(f"writefile /data.bin 0 {os.path.join(work, 'data.bin')}\n")
        f.write(f"create /sub/nested.txt\nwritefile /sub/nested.txt 0 {os.path.join(work, 'nested.txt')}\n")
        f.write("verify\n")
    r = H.run([WRITE, "--image", image, "--script", script, "--quiet"])
    if r.returncode != 0:
        raise RuntimeError(f"ffs2-write fixture failed:\n{r.stderr.decode()}")
    return {"image": image, "old": old, "nested": nested, "data": data}


def start(image, mount_opts=""):
    q = H.Qemu(image)
    q.start()
    out = H.strip(q.read_until(PROMPT, 300))
    if not out:
        q.stop()
        raise RuntimeError("boot did not reach the shell prompt")
    m = run_cmd(q, f"mount ffs2 ata1s /mnt/ffs2 {mount_opts}".strip())
    if "ferrumfs2" not in m:
        q.stop()
        raise RuntimeError(f"FFS2 mount failed:\n{m[-800:]}")
    return q


def crash_run(base, work, name, action, stage):
    image = os.path.join(work, f"{name}-crash{stage}.img")
    shutil.copyfile(base, image)
    q = start(image)
    try:
        out = run_cmd(q, f"ffs2crash {stage}")
        if f"armed stage {stage}" not in out:
            raise RuntimeError(f"ffs2crash {stage} did not arm:\n{out}")
        q.send_nowait(action)
        mark = CRASH_MARK + str(stage).encode()
        got = q.read_until(mark, 180)
        if mark not in got:
            raise RuntimeError(
                f"{name} stage {stage}: marker never arrived; tail:\n{H.strip(q.buf)[-800:]}"
            )
        time.sleep(0.3)
    finally:
        q.kill()
        q.stop()
    return image


def main():
    H.ensure_tools()
    work = tempfile.mkdtemp(prefix="ferrum-ffs2snap-")
    passes = []
    failures = []
    notes = []

    def ok(msg):
        passes.append(msg)
        print(f"PASS {msg}", flush=True)

    def fail(msg):
        failures.append(msg)
        print(f"FAIL {msg}", flush=True)

    def require(cond, msg):
        if cond:
            ok(msg)
            return True
        fail(msg)
        return False

    try:
        fx = make_fixture(work)
        old, nested, data = fx["old"], fx["nested"], fx["data"]
        base_gen = H.selected_generation(fx["image"])

        # ---------------------------------------------------------------
        # 1. create -> mutate -> mount snapshot -> verify old -> delete.
        # ---------------------------------------------------------------
        image = os.path.join(work, "lifecycle.img")
        shutil.copyfile(fx["image"], image)
        q = start(image)
        try:
            out = run_cmd(q, "ffs2snap create /mnt/ffs2 snap1")
            require("created id=1" in out and "gen=" in out,
                    "snapshot create publishes one deterministic record")
            dup = run_cmd(q, "ffs2snap create /mnt/ffs2 snap1")
            require("Exists" in dup, "duplicate snapshot label is rejected")

            run_cmd(q, "write /mnt/ffs2/old.txt NEW-LIVE-CONTENT")
            run_cmd(q, "ffs2trunc /mnt/ffs2/data.bin 4096")
            run_cmd(q, "rm /mnt/ffs2/sub/nested.txt")
            run_cmd(q, "mkdir /mnt/ffs2/after-snapshot")
            run_cmd(q, "write /mnt/ffs2/after-snapshot/new.txt brand-new")

            listing = run_cmd(q, "ffs2snap list /mnt/ffs2")
            require("snap1" in listing and "live" in listing,
                    "snapshot list reports id/generation/state/label")

            mnt = run_cmd(q, "mount ffs2 ata1s@snap1 /mnt/snap ro")
            require("ferrumfs2, ro" in mnt, "snapshot mounts read-only")
            got = run_cmd(q, "cat /mnt/snap/old.txt")
            require(got.count("OLD-DATA-0123456789") >= 1 and "NEW-LIVE" not in got,
                    "snapshot retains old file data after live overwrite")
            got = run_cmd(q, "cat /mnt/snap/data.bin")
            st = run_cmd(q, "stat /mnt/snap/data.bin")
            require("size=9000" in st,
                    "snapshot retains the pre-truncate extent size")
            got = run_cmd(q, "cat /mnt/snap/sub/nested.txt")
            require("snapshot-nested" in got,
                    "snapshot retains a file deleted from the live tree")
            ls = run_cmd(q, "ls /mnt/snap")
            require("after-snapshot" not in ls and "data.bin" in ls,
                    "snapshot directory listing is the captured generation")
            erofs = run_cmd(q, "write /mnt/snap/newfile X")
            require("ReadOnly" in erofs, "snapshot mount rejects mutation with EROFS")
            busy = run_cmd(q, "ffs2snap delete /mnt/ffs2 snap1")
            require("Busy" in busy, "delete refuses a snapshot that is still mounted")
            um = run_cmd(q, "umount /mnt/snap")
            require("detached" in um, "read-only snapshot detaches despite contents")
            dele = run_cmd(q, "ffs2snap delete /mnt/ffs2 snap1")
            require("deleted snap1" in dele, "snapshot delete commits")
            empty = run_cmd(q, "ffs2snap list /mnt/ffs2")
            require("0 snapshot(s)" in empty, "snapshot list is empty after delete")
            live = run_cmd(q, "cat /mnt/ffs2/old.txt")
            require("NEW-LIVE-CONTENT" in live, "live file remains the new content")
            q.shutdown()
        finally:
            q.stop()

        gen = H.selected_generation(image)
        require(gen > base_gen, "snapshot lifecycle advanced the superblock generation")
        r = fsck(image)
        require(r.returncode == 0, "fsck.ffs2 --check clean after snapshot lifecycle")
        require(snapshot_count(image) == 0,
                "no snapshot record remains after delete")
        require(live_cat(image, "/old.txt") == b"NEW-LIVE-CONTENT\n",
                "host reader sees the exact post-delete live content")
        wb = H.host_write_back(image, work, "after-delete")
        ok(f"host writer accepts the image after the last snapshot is deleted ({wb})")
        notes.append("lifecycle: " + " | ".join(
            x for x in (listing + "\n" + dele).splitlines() if "ffs2snap" in x
        )[:300])

        # ---------------------------------------------------------------
        # 2. Persistence, two snapshots, host-reader cross-checks.
        # ---------------------------------------------------------------
        image = os.path.join(work, "persist.img")
        shutil.copyfile(fx["image"], image)
        q = start(image)
        try:
            run_cmd(q, "ffs2snap create /mnt/ffs2 snap1")
            run_cmd(q, "write /mnt/ffs2/old.txt NEW-DATA-A")
            run_cmd(q, "ffs2trunc /mnt/ffs2/data.bin 4096")
            run_cmd(q, "ffs2snap create /mnt/ffs2 snap2")
            run_cmd(q, "write /mnt/ffs2/old.txt NEW-DATA-B")
            q.shutdown()
        finally:
            q.stop()
        r = fsck(image)
        require(r.returncode == 0, "fsck clean with two live snapshots")
        require(snapshot_count(image) == 2, "host fsck counts two snapshot records")
        require(snap_cat(image, "snap1", "/old.txt") == old,
                "host snapshot reader returns exact snap1 old bytes")
        require(snap_cat(image, "snap1", "/data.bin") == data,
                "host snapshot reader returns exact pre-truncate extent bytes")
        require(snap_cat(image, "snap2", "/old.txt") == b"NEW-DATA-A\n",
                "host snapshot reader returns exact snap2 bytes")
        require(live_cat(image, "/old.txt") == b"NEW-DATA-B\n",
                "host live reader returns exact new bytes")
        listing = snap_list(image)
        require("snap1" in listing and "snap2" in listing,
                "host snapshot list names both records")
        # The writer must refuse snapshots explicitly rather than drop tree 8.
        wimg = os.path.join(work, "writer-refuses.img")
        shutil.copyfile(image, wimg)
        with open(os.path.join(work, "empty.script"), "w") as f:
            f.write("verify\n")
        wr = H.run([WRITE, "--image", wimg, "--script", os.path.join(work, "empty.script"),
                    "--quiet"])
        require(wr.returncode != 0 and b"snapshot" in (wr.stderr + wr.stdout),
                "host writer refuses a snapshot volume explicitly")

        # Clean remount: both records and all reads survive.
        q = start(image)
        try:
            listing = run_cmd(q, "ffs2snap list /mnt/ffs2")
            require("snap1" in listing and "snap2" in listing,
                    "snapshot records persist across remount")
            run_cmd(q, "mount ffs2 ata1s@snap1 /mnt/s1 ro")
            require("OLD-DATA-0123456789" in run_cmd(q, "cat /mnt/s1/old.txt"),
                    "snap1 old data persists across remount")
            run_cmd(q, "umount /mnt/s1")
            run_cmd(q, "mount ffs2 ata1s@snap2 /mnt/s2 ro")
            require("NEW-DATA-A" in run_cmd(q, "cat /mnt/s2/old.txt"),
                    "snap2 middle data persists across remount")
            run_cmd(q, "umount /mnt/s2")
            dele = run_cmd(q, "ffs2snap delete /mnt/ffs2 snap1")
            require("deleted snap1" in dele, "deleting one snapshot keeps the other")
            listing = run_cmd(q, "ffs2snap list /mnt/ffs2")
            require("snap2" in listing and "snap1" not in listing,
                    "snapshot list reflects the single remaining record")
            q.shutdown()
        finally:
            q.stop()
        r = fsck(image)
        require(r.returncode == 0 and snapshot_count(image) == 1,
                "fsck clean with snap2 retained after deleting snap1")
        require(snap_cat(image, "snap2", "/old.txt") == b"NEW-DATA-A\n",
                "retained snapshot still returns its exact bytes")

        q = start(image)
        try:
            run_cmd(q, "ffs2snap delete /mnt/ffs2 snap2")
            require("0 snapshot(s)" in run_cmd(q, "ffs2snap list /mnt/ffs2"),
                    "last snapshot delete empties the catalog")
            q.shutdown()
        finally:
            q.stop()
        r = fsck(image)
        require(r.returncode == 0 and snapshot_count(image) == 0,
                "fsck clean after deleting the last snapshot")
        require(live_cat(image, "/old.txt") == b"NEW-DATA-B\n",
                "live data is intact after all snapshots are deleted")
        H.host_write_back(image, work, "persist-after-delete")
        ok("host writer accepts the image after deleting the last persistent snapshot")

        # ---------------------------------------------------------------
        # 3. Crash and torn-superblock matrix.
        # ---------------------------------------------------------------
        # Base with one snapshot and unchanged old data.
        snap_base = os.path.join(work, "snap-base.img")
        shutil.copyfile(fx["image"], snap_base)
        q = start(snap_base)
        try:
            run_cmd(q, "ffs2snap create /mnt/ffs2 c1")
            q.shutdown()
        finally:
            q.stop()
        require(fsck(snap_base).returncode == 0 and snapshot_count(snap_base) == 1,
                "crash base image is strict-clean with one snapshot")

        for stage, expect_new in ((3, False), (5, True)):
            image = crash_run(fx["image"], work, "create", 
                              "ffs2snap create /mnt/ffs2 crashc", stage)
            r = fsck(image)
            count = snapshot_count(image)
            if stage == 5:
                require(r.returncode == 0 and count == 1 and expect_new,
                        "crash create stage 5 publishes the snapshot atomically")
                require(snap_cat(image, "crashc", "/old.txt") == old,
                        "post-crash snapshot retains the pre-create bytes")
            else:
                require(r.returncode == 0 and count == 0 and not expect_new,
                        "crash create stage 3 leaves the old generation without a record")
                require(live_cat(image, "/old.txt") == old,
                        "pre-publication create crash leaves live data unchanged")

        for stage, expect_new in ((3, False), (5, True)):
            image = crash_run(snap_base, work, "delete",
                              "ffs2snap delete /mnt/ffs2 c1", stage)
            r = fsck(image)
            count = snapshot_count(image)
            if stage == 5:
                require(r.returncode == 0 and count == 0 and expect_new,
                        "crash delete stage 5 publishes removal and the sweep atomically")
            else:
                require(r.returncode == 0 and count == 1 and not expect_new,
                        "crash delete stage 3 keeps the snapshot record and pins")
                require(snap_cat(image, "c1", "/old.txt") == old,
                        "pre-publication delete crash leaves snapshot bytes readable")

        image = crash_run(snap_base, work, "write",
                          "write /mnt/ffs2/old.txt NEW-AFTER-CRASH", 5)
        r = fsck(image)
        require(r.returncode == 0 and snapshot_count(image) == 1,
                "crash live write with a snapshot is strict-clean")
        require(live_cat(image, "/old.txt") == b"NEW-AFTER-CRASH\n",
                "post-crash live write has the new bytes")
        require(snap_cat(image, "c1", "/old.txt") == old,
                "generation pinning keeps the snapshot old bytes after live COW")

        image = crash_run(fx["image"], work, "torn",
                          "ffs2snap create /mnt/ffs2 tornc", 4)
        strict = fsck(image)
        rec = fsck(image, recover=True)
        require(strict.returncode != 0, "torn primary/backup pair is refused strictly")
        require(rec.returncode == 0 and snapshot_count(image, recover=True) == 1,
                "fsck --recover selects the new generation with the snapshot intact")
        require(snap_cat(image, "tornc", "/old.txt") == old,
                "recovered snapshot still returns the captured bytes")

        # Duplicate-key/deterministic id: only one record per label.
        require("snap1" not in snap_list(image),
                "recovered image does not invent unrelated snapshot names")

        print()
        print("FerrumFS2 snapshot M2 test")
        print(f"  {len(passes)} PASS, {len(failures)} FAIL")
        for n in notes:
            print(f"  note: {n}")
        if failures:
            for f in failures:
                print(f"  FAIL: {f}")
            return 1
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as e:
        print(f"FATAL: {e}")
        sys.exit(2)
