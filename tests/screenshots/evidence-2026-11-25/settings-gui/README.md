# Settings GUI evidence — 25 Nov 2026

Gate: `make test-settings-gui` on combined main with NET-M1b, e1000e
MSI-X/offload and the basic VFS tools. The native `ferrum-desktop` opens a
real 660x480 xdg_toplevel titled `Settings` (`ferrum.settings`) with four
panes: System, Network, Appearance, About.

Verified by QMP/serial: `Super+,` and the launcher open the window; Tab/Enter
and Shift+Tab drive focus; hostname Apply persists `fern-gui`; invalid
hostname/IP are rejected with the store unchanged; DHCP->static and
static->DHCP apply and Revert restore runtime/store; the Ember palette changes
a known top-bar pixel from `(22,27,40)` to `(36,27,23)`; About shows the
release/ABI/root-not-a-security-boundary text; Esc/Meta+W close cleanly.
After desktop exit, `settings show` read back
`hostname=fern-gui net.mode=dhcp theme=ember` and `net.ip=10.0.2.40`.

Frames: system, network, appearance, ember-applied, about, closed.

Limits: QEMU TCG + QMP only; no GTK/Qt/WebKit, Linux ABI, D-Bus settings
daemon, PAM/authentication, user separation or policy-kit claim. The serial
console and desktop run as uid 0; this window is explicitly not a security
boundary. QMP can drop the first pointer event under TCG; the harness retries
only after the real shell marker, never by assuming a click succeeded.
