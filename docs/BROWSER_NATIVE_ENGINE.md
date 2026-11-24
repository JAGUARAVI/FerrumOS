# Native browser engine (M1)

`/bin/browser` is a freestanding `no_std + alloc` Rust program on the native
FerrumOS ABI.  It does not exec a Linux task, link Blitz/GTK/WebKit, load a
shared library or call an external renderer.  The DOM, HTML tree builder, CSS
cascade, block/inline/flex layout, paint commands and JavaScript interpreter
are all in `user/browser/`.

## Pipeline

```
page bytes (file/HTTP/HTTPS)
        │
        ▼
  html.rs  ── tokenizer + forgiving tree builder ──►  dom.rs (node arena)
        │                                                │
        │                                                ├─ scripts() ──► js.rs
        │                                                │                (DOM bindings,
        │                                                │                 events, timers)
        ▼                                                ▼
  css.rs  ── selectors/cascade/inheritance ──►  computed Style per DOM node
                                                         │
                                                         ▼
                                             dom::flatten() → html::Node
                                                         │
                                                         ▼
                                       layout.rs → Cmd list (fill/text/image)
                                                         │
                                                         ▼
                                                gfx.rs → framebuffer
```

The browser runs the initial cascade once before scripts so
`getComputedStyle()` has values to read, executes inline `<script>` elements in
document order, drains zero-delay timers, then performs the final cascade,
flatten and layout.  DOM mutations from scripts, event listeners or timers call
`relayout()` (cascade, flatten, layout, repaint).

## DOM (`dom.rs`)

* Heap arena of up to 8192 nodes; ids are stable `u32` indices.
* Node kinds: document, element, text, comment, doctype and document-fragment;
  `createDocumentFragment()` plus `appendChild(fragment)` moves the fragment's
  children into the target (the fragment is left empty), while `innerHTML`
  parses a detached fragment and attaches it under the target element.
* Parent / first-child / last-child / next / previous links; cycle-safe
  `appendChild`, `insertBefore`, `removeChild`, `replaceChild` and deep/shallow
  `cloneNode`.
* Attributes are quoted/unquoted parameter values with entity decoding;
  `getAttribute`/`setAttribute`/`hasAttribute`/`removeAttribute`.
* `classList.add/remove/toggle/contains/item/length`.
* `textContent`/`innerText`, `innerHTML` getter/setter, `outerHTML`.
* `getElementById`, `getElementsByTagName`, `getElementsByClassName`,
  `querySelector`, `querySelectorAll`.
* Selector engine: tag, `*`, `.class`, `#id`, `[attr]`, `[attr=v]`,
  `[attr~=v]`, `[attr|=v]`, `[attr^=v]`, `[attr$=v]`, `[attr*=v]`, descendant,
  child, adjacent and general-sibling combinators, `:first-child`,
  `:last-child`, `:only-child`, `:nth-child()`, `:first-of-type`,
  `:last-of-type`, `:empty`, `:root`.
* Form state: input/textarea/select values, checkbox/radio checked, selected
  options, disabled/read-only flags.
* Every operation is bounds checked; a malformed page or a script that
  overflows the arena is refused rather than panicking.

## HTML (`html.rs`)

* Forgiving tokenizer for start/end tags, attributes (single, double and
  unquoted values), comments, doctype and character references.
* Implicit `html`/`head`/`body` skeleton; explicit structural tags merge into
  it instead of duplicating it.
* Void elements (`br`, `hr`, `img`, `input`, `meta`, `link`, `base`, `area`,
  `embed`, `source`, `track`, `wbr`, `col`).
* Raw text for `script`, `style`, `title`, `textarea`, `xmp` and `plaintext`;
  script/style text is preserved exactly and never parsed as markup.
* Implicit closes for `p`, headings, `li`, `dt`/`dd`, `option`, table sections,
  `tr`/`td`/`th`; an omitted `<tbody>` is created for direct `<tr>` children.
* Misnested formatting end tags close the nearest matching open element (the
  HTML5 adoption-agency algorithm is not implemented); EOF truncates the open
  stack but keeps the already linked tree.

## CSS (`css.rs`)

Supported declaration groups:

* origin/importance/specificity/source-order cascade, plus inline style;
  inheritance of colour, font, alignment and line-height.
* `color`, `background`/`background-color`, `border`/`border-*`,
  `border-color`, `border-width`, `border-radius`.
* `font-size` (px/em/rem/%/keywords mapped to the 1x–4x bitmap font),
  `font-weight`, `font-style`, `font` shorthand.
* `text-align`, `text-decoration`, `line-height`.
* `display` block/inline/inline-block/none/flex (and `inline-flex` as
  inline-block); `list-item`/`table` as block.
* margin/padding longhands and 1–4 value shorthands; width/height,
  min/max-width/height; percentages where meaningful.
* bounded flex: `display:flex`, `flex-direction: row|column`, `gap`,
  `justify-content: start|center|end|space-between`,
  `align-items: start|center|end|stretch` (stretch is treated as start for
  auto-height items) and `flex-grow` (used to share free row width).
* unknown at-rules (`@media`, `@font-face`, …), selectors and declarations are
  skipped safely.  The native browser has no external font stack or network
  CSS; it uses the embedded Spleen 8x16 bitmap.  GTK/Firefox use the separate
  fontconfig collection.

## JavaScript (`js.rs`)

A native recursive-descent interpreter, not an embedded external engine:

* `var`/`let`/`const` with function and block scopes, closures and recursion.
* functions, `arguments`, `return`, `this`, function expressions/declarations,
  `new`, prototypes and `instanceof`.
* ES6 class declarations and expressions: `constructor`, instance methods,
  static methods, `new`, `instanceof`, `constructor` and prototype methods.
  `extends`/`super` are deliberately rejected (`class extends is not
  supported`) rather than silently constructing an uninitialized parent.
* objects/array literals, property access, arrays, `length`, `push/pop/shift/
  unshift/join/slice/indexOf/map/forEach/filter/reduce/concat/reverse/sort`.
* string indexing and `length`, `charAt`, `charCodeAt`, `indexOf`,
  `lastIndexOf`, `slice`, `substring`, `substr`, `toUpperCase`, `toLowerCase`,
  `trim`, `split`, `replace`, `includes`, `startsWith`, `endsWith`, `repeat`,
  `concat`.
* numbers, `Math.abs/ceil/floor/round/max/min/pow/sqrt/random`, `toFixed`.
* `if`/`else`, `while`, `do/while`, `for`, `for-in`, `switch`, `break`,
  `continue`; `throw`, `try`/`catch`/`finally`.
* `Object.keys`, `hasOwnProperty`, `JSON.stringify`, `parseInt`, `parseFloat`,
  `isNaN`, `isFinite`.
* `setTimeout`, `clearTimeout`, `setInterval`, `clearInterval`.
* DOM bindings: document/element properties, `getElementById`,
  `createElement`/`createTextNode`/`createComment`, selectors, attributes,
  `classList`, `style`, `appendChild`/`insertBefore`/`removeChild`/
  `replaceChild`/`cloneNode`, `innerHTML`/`textContent`, form values,
  `addEventListener`/`removeEventListener`/`dispatchEvent`/`click`.
* `getComputedStyle(el)` exposes the computed colour, background, display,
  font, text alignment, line-height, box model, width/height and flex
  direction as CSS strings.
* errors are caught at the script/listener/timer boundary and reported as
  `[js] ...`; a bad script never takes down the page.

## Events and timers

Listeners bubble from the target element through its ancestors to `document`.
Text/comment targets are normalised to their parent element.  Event objects
carry `type`, `target`, `currentTarget`, `key`, `defaultPrevented`,
`preventDefault()` and `stopPropagation()`.  `onclick`-style properties are
also honoured.  The browser dispatches `click` for real pointer/unified input,
`keydown` for keyboard input, `input` when a focused text control changes, and
`submit` when a submit control or Enter is used.  A listener that calls
`preventDefault()` suppresses anchor navigation and form submission.

Timers are stored per page; `Browser::run` calls `js::tick()` on every loop
iteration.  A due timer callback may mutate the DOM; `relayout()` then reruns
the cascade and paint.

## Binary / ABI proof

`make test-browser-native-abi` (host-only) reads `build/user/browser.elf` and
checks:

* static `ET_EXEC` at `0x10000400000`, no `PT_INTERP`, no `PT_DYNAMIC`, no
  `NEEDED` library, no undefined symbols;
* size below the 6 MiB native image cap;
* no `blitz`, `libgtk`, `libwayland`, `ld-linux`, `libc.so.6`, `libX11` or
  `libwebkit` strings;
* no `blitz`, `dlopen`, `spawn_linux`, `linux::spawn` or `third_party/blitz`
  hook in `user/browser/*.rs`.

The heap allocator is `ferrum_heap` (the same allocator rustls uses); its
`brk` uses the native ABI syscall entry with `Task.abi == 0`, which the kernel
dispatches to the native table.  It is not a Linux task and does not load
glibc.  DOM/JS allocations are released per navigation by resetting the arena
and the JS heap vectors.

## Verification

```text
make test-browser-native       # this engine suite (BIOS, TCG, hostfs, QMP click)
make test-browser-native-abi   # static native ELF/ABI guard
make test-browser              # existing about/file/HTTP/scroll/screenshot flow
make test-browser-tls          # rustls certificate and HTTPS failure matrix
make test-browser-img          # PNG decode/paint
make test-dom                  # Boa-generated DOM rendered by this browser
make test                      # 34/34 serial cases
make verify
```

The native suite injects `tests/browser/native/engine.html` into FerrumFS and
opens it as `file:///disk/engine.html`.  The page logs `NATIVE PASS <name>`
markers through the native `console.log`, sets `document.title` to
`NATIVE-OK 71`, and the test verifies:

* 71/71 DOM/CSS/JS checks and zero `[browserjs] errors`;
* malformed HTML implicit closes, raw `<script>` text, comments and EOF;
* computed cascade (`#id` vs `.class`, `!important`, inline, inheritance),
  descendant/child/adjacent/attribute selectors and flex direction;
* DOM creation/insert/remove/replace/clone/innerHTML/selectors/classList;
* form values and programmatic `input`/`key`/`click`/`submit` events;
* closures, `new`/prototype/`this`, `instanceof`, try/catch/finally, arrays,
  strings, `Object.keys` and `JSON.stringify`;
* ES6 class constructor/instance/static methods and class expressions;
* 0 ms and delayed `setTimeout` callbacks, with a real QMP tablet click on an
  anchor whose listener calls `preventDefault()` (no navigation);
* framebuffer pixels for the red/green/blue flex row and the painted box.

Evidence is written to `build/browser-native.png`,
`build/browser-native-click.png` and `build/browser-native-test.log`.

Representative PASS lines from the native suite:

```text
  PASS  page title is NATIVE-OK 71
  PASS  native engine executed both inline scripts with zero errors
  PASS  native checks 71/71 passed
  PASS  delayed timer executed after the initial paint
  PASS  flex row places items left-to-right
  PASS  flex row items share a row
  PASS  real pointer click dispatched to native listener
  PASS  preventDefault() suppressed link navigation
  PASS  click listener visibly changed the page
RESULT: PASS
```

Flex evidence from the same run: red `(48,328)-(127,367)`, green
`(136,328)-(215,367)`, blue `(224,328)-(303,367)`; each item has 3200 exact
pixels and the `#paintbox` has 10560.  A real tablet click at `(82,549)`
reached the anchor listener and changed 305 viewport pixels without a
navigation.

## Explicit gaps

* No SpiderMonkey/V8/Boa/QuickJS embedding; this is not Firefox parity.  No
  `eval`, `Function(string)`, WebAssembly, JIT, regexp literals, template
  literals, destructuring, spread, `class extends`/`super`, async/await,
  generators, BigInt, modules or `fetch`/workers/service workers.
* No full HTML5 tree-construction adoption agency, foster parenting,
  `<template>` content, form submission encoding or external scripts/styles.
* No full CSS: no fontconfig/font shaping/CJK, no `@media`, `@supports`,
  `@font-face`, grid, absolute/fixed positioning, transforms, animations,
  gradients, `calc()`, `em` relative to the current font, or percentage
  padding/margins.  The renderer is the embedded Spleen 8x16 CP437 bitmap at
  integer scales.
* Flex is deliberately bounded: row/column with gap/justify/align/grow; no
  wrap, `flex-basis:auto` intrinsic sizing, nested flex measurement pass,
  reverse directions or order.
* No canvas/WebGL/GPU, no compositor, no IME, no accessibility tree, no
  history API, no cookies/storage/indexedDB and no CORS.
* `getComputedStyle` reports the subset above, not the full CSSOM.
* Events are bubbling only (no capture phase registration), with no mouse
  coordinates, focus/blur defaults, composition events or pointer events.
* Blitz remains a pinned headless Linux-ABI **reference renderer** only; it is
  never linked or invoked by `/bin/browser`.
