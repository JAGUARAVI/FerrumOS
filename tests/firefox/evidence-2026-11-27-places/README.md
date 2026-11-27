# Places profile evidence (stream B)

Two gate runs on the same kernel/harness, differing only in whether the staged
profile ships `places.sqlite`.

| | run 2 (`prof2`) | run 3 (`prof3`) |
|---|---|---|
| staged `places.sqlite` | absent (guest created it -> 0 bytes) | 1 703 936 bytes, user_version 88, 20 tables |
| `PlacesUtils.sys.mjs:1633 TypeError ... executeBeforeShutdown, db is undefined` | **1 occurrence** (line 3755) | **0 occurrences** |
| gate result | FAIL, 0 red pixels | FAIL, 0 red pixels |
| toplevel | mapped 1128x752 | mapped 1128x752 |

Conclusion: staging a real Places database makes Places open cleanly (the
TypeError disappears and the guest's file is still a valid database after the
run), but it does **not** change the pixels.  Places is a symptom, not the
cause of the blank page, which confirms the earlier A/B that disabled Places
prefs outright.

Guest database after the run (`ffs2-read` out of the boot image):
`PRAGMA quick_check` = ok, `PRAGMA user_version` = 88, 20 tables,
2 bookmarks, and a `moz_bookmarks`-`moz_places` join returns 2 rows.
