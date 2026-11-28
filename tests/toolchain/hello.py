#!/usr/bin/env python3
"""In-guest CPython gate: JSON, math, comprehensions and a small workload."""
import json
import math
import sys
import time

t0 = time.perf_counter()
values = [i * i for i in range(1000)]
total = sum(values)
payload = {
    "name": "ferrum",
    "n": len(values),
    "sum": total,
    "sqrt": round(math.sqrt(total), 3),
}
encoded = json.dumps(payload, sort_keys=True)
print("PYTHON", sys.version.split()[0], encoded)
print("PYTHON-OK", total == 332833500 and payload["n"] == 1000)
t1 = time.perf_counter()
print("PYTHON-TIME %.6f" % (t1 - t0))
sys.exit(0 if total == 332833500 and payload["n"] == 1000 else 1)
