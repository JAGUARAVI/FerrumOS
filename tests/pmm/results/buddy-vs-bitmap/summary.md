# PMM A/B: buddy-vs-bitmap

QEMU TCG, 1024 MiB guest, identical pmmbench workload. Values are guest-TSC nanoseconds per operation (cpo100/100 / tsc_hz), minimum of five in-kernel rounds. Lower is better.

- baseline TSC 2.509 GHz, candidate 2.513 GHz (drift 0.2%, 1 attempt(s))

| workload | baseline ns/op | buddy ns/op | baseline/buddy |
|---|---:|---:|---:|
| alloc_page+free_page | 304.8 | 298.0 | 1.02x |
| alloc/free batch | 306.1 | 731.4 | 0.42x |
| alloc_contig 4 MiB | 82312.1 | 16538.8 | 4.98x |
| alloc_contig 64 MiB | 1313972.6 | 241285.8 | 5.45x |
| 64 GiB PROT_NONE lazy reserve | 12909.5 | 12569.0 | 1.03x |
| 4 KiB PROT_NONE control | 1597.4 | 1431.8 | 1.12x |
