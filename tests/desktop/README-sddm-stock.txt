Stock SDDM/Qt probe (2026-11-28)
================================

The shipping display manager is /bin/dm (native).  This probe records why the
real Ubuntu 24.04 SDDM 0.20 / Qt 5.15.13 binaries are not the DM yet.  It is a
bounded feasibility probe, not a gate and not a login claim.

Probe rootfs
------------
Ubuntu 24.04 packages were downloaded and extracted into /tmp/sddm-root:
  sddm, sddm-theme-debian-maui, qtwayland5, qml-module-qtquick2,
  qml-module-qtquick-controls, libqt5quick5, libqt5dbus5, libqt5qml5,
  libqt5gui5, libqt5core5a, libqt5network5, libqt5svg5, libqt5waylandclient5,
  libqt5waylandcompositor5, libdbus-1-3, libgssapi-krb5-2, libicu74,
  libpam0g, libxkbcommon0, libxcb1, libx11-6, libxau6, libxdmcp6,
  libglib2.0-0, libsystemd0, libudev1, libcap2, libgcrypt20 and their
  transitive libraries.
The closure is staged under /disk/sddm (bin, lib, plugins, qml, usr) by
tests/desktop's host-side image builder.  The 24 Debian packages are not
committed; host glibc libdbus/libgssapi/icu libraries fill the closure.

Probe image
-----------
A disposable 512 MiB hybrid image is built with the current kernel and FFS2
seed, the staged /sddm closure, and /bin/sddm-launch.  sddm-launch sets
LD_LIBRARY_PATH=/disk/sddm/lib:/disk/lib, Qt plugin/QML paths,
QT_QPA_PLATFORM=wayland, QT_QUICK_BACKEND=software, XDG_RUNTIME_DIR=/tmp/sddm-run,
and FONTCONFIG paths, then execs sddm, sddm-greeter --test-mode, or the daemon.
The native /bin/wayland-native compositor runs on /tmp/sddm-run/wayland-0.

QEMU cases (BIOS, KVM on the test host; TCG also works):
  run /bin/mkdir /tmp/sddm-run
  run /bin/chmod 700 /tmp/sddm-run
  spawn /disk/bin/wayland-native --socket /tmp/sddm-run/wayland-0 \
        --width 1280 --height 800
  linux-spawn /disk/bin/sddm-launch sddm       # sddm --example-config
  linux-spawn /disk/bin/sddm-launch daemon     # sddm
  linux-spawn /disk/bin/sddm-launch greeter    # sddm-greeter --test-mode

Observed result
---------------
1. Qt core and the loader work.  `sddm --example-config` prints the complete
   0.20 configuration, including:
     [General] DisplayServer=x11 HaltCommand=/bin/systemctl poweroff
     [Wayland] SessionCommand=/etc/sddm/wayland-session
     [X11] SessionCommand=/etc/sddm/Xsession
   The binary is not a stub and Qt5DBus/Qt5Qml/Qt5Quick/plugins load.

2. The daemon starts and tries to reach a greeter socket:
     linux: sendmsg FAIL fd=4 data=106 fds=0 ctrl=0x0 -> -111
   (ECONNREFUSED; there is no systemd/logind socket activation and no
   sddm-helper session broker.)

3. The real greeter cannot initialize a Qt platform plugin:
     qt.qpa.plugin: Could not load the Qt platform plugin "wayland" in
       "/disk/sddm/plugins/platforms" even though it was found.
     This application failed to start because no Qt platform plugin could be
       initialized.
     Available platform plugins are: eglfs, linuxfb, minimal, minimalegl,
       offscreen, vnc, wayland-egl, wayland, wayland-xcomposite-egl,
       wayland-xcomposite-glx, xcb.
   The Linux loader also reports repeated zero-length mmap attempts while
   resolving the Qt Wayland client:
     linux: mmap FAIL len=0x0 prot=1 flags=0x1 fd=3 fsize=0x4a40 off=0x0 -> -22
   Linux returns EINVAL for a zero-length mmap; the Qt Wayland client must be
   fixed or its missing closure supplied before this can reach SDDM's auth
   path.  The stock greeter therefore paints no pixels.

Why this cannot be the shipped DM yet
-------------------------------------
* Ferrum's libpam.so.0 is a native-ABI shared object.  SDDM's sddm-helper is a
  Linux-ABI process and expects a Linux PAM DSO and libc; the two ABIs cannot
  share the PAM conversation.  A Linux-ABI PAM bridge is not implemented.
* SDDM 0.20's daemon assumes systemd-logind `org.freedesktop.login1`
  CreateSession/ReleaseSession, seat and VT semantics, plus a system D-Bus
  service manager.  Ferrum has a bounded logind D-Bus façade for its native
  DM, not systemd's implementation, and no VT/TTY ownership.
* The X11 display server path needs Xorg (or an equivalent) and a VT; Ferrum
  ships rootless Xwayland for the native X11 session, not an Xorg server.
* Qt's greeter platform plugin closure is incomplete on this image; the exact
  failure is above, not hidden.

The supported GDM/SDDM-class path is /bin/dm: typed username, PAM (native
libpam), kernel/logind session, installed Sway/GTK or Xwayland session, and
logout, gated by `make test-dm-sddm` and `make test-dm-x11`.  No stock-SDDM
login, greeter screenshot, systemd, VT or Xorg parity is claimed.
