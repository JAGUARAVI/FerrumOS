# FerrumOS browser end-to-end test

`browser_test.py` boots a **copy** of `build/ferrum-bios.img` under QEMU TCG
(no KVM required), drives the browser over the serial input mirror, clicks a
real link with the synthetic PS/2 mouse, and captures evidence in `build/`:

| File | Contents |
|------|----------|
| `build/browser-about.png` | built-in `about:ferrum` demo: toolbar, URL bar, cards, links, scrollbar, status + clock |
| `build/browser-file.png` | `file:///etc/motd` read through SYS_OPEN/READ/CLOSE |
| `build/browser-http.png` | `http://10.0.2.2:8000/` served by Python, title `BROWSER-HTTP-OK`, green accent bar |
| `build/browser-tls.png` | explicit TLS-unsupported page |
| `build/browser-scroll-after.png` | PageDown scroll evidence |
| `build/browser-test.log` | full test log plus the serial transcript |

The test checks the rendered pixels (colour count, amber/blue/green accents,
bright text, dark surfaces), the serial page metadata (`status=`, `title=`,
`bytes=`), anchor navigation, Back, scrolling, HTTPS refusal, HTTP 200 and
Ctrl+Q returning to the shell.

## Run

```sh
./user/build.sh
make                       # or the manual user/build step pipeline
python3 tests/browser/browser_test.py
```

Expected final line: `RESULT: PASS`.

## HTTP fixture and port 8000

The fixture is the browser page in `tests/browser/site/`, served by Python's
`http.server` on host port **8000**. On this shared development VM another
service already owns `127.0.0.1:8000`, so the test binds the fixture to
`127.0.0.2:8000` and asks QEMU slirp to forward the guest's exact
`http://10.0.2.2:8000/` URL through `guestfwd` + `nc 127.0.0.2 8000`. The guest
therefore still uses the required address and port. If `127.0.0.1:8000` is free
on your machine, you can instead run:

```sh
python3 -m http.server 8000 --directory tests/browser/site
```

and drop the `guestfwd` part of the QEMU command.

Offline mode can be exercised with:

```sh
python3 tests/browser/browser_test.py --no-net
```

which boots with `-nic none`; `about:` and `file:` pages still work.
