#!/disk/bin/dash
# Interactive CPython REPL driven through stdin.  The gate runs this script
# inside FerrumOS; the prompts and evaluated results below are CPython's own
# interactive echo, not a script's prints.
printf 'x = 6 * 7\nx\nname = "fer" + "rum"\nname\nimport math\nmath.isqrt(144)\n[n * n for n in range(5)]\nexit()\n' |
    exec /disk/tc/python/bin/python3.12 -i