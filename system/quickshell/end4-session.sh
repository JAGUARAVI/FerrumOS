#!/bin/sh
# end4-session: launch the packaged end-4 (dots-hyprland illogical-impulse)
# QuickShell configuration on the Wayland display the session launcher
# supplied.
#
# The configuration lives in the package, not in $HOME: end-4's installer
# copies it to ~/.config/quickshell/ii on Arch, but a FerrumOS package owns
# its files.  QuickShell resolves `qs.modules...` imports against the
# config root, so pointing `-p` at the packaged tree is the whole
# adaptation.
set -eu

CONFIG=${END4_CONFIG:-/disk/share/quickshell/ii}
if [ ! -f "$CONFIG/shell.qml" ]; then
    echo "end4-session: missing $CONFIG/shell.qml" >&2
    exit 1
fi

# QuickShell's QML importer looks at QML_IMPORT_PATH/QML2_IMPORT_PATH for the
# Qt tree and its own modules.  The packaged layout is /disk/lib/qt6/qml;
# qt.conf next to the libraries points Qt at plugins/qml relative to lib/.
: "${QML_IMPORT_PATH:=/disk/lib/qt6/qml}"
: "${QML2_IMPORT_PATH:=$QML_IMPORT_PATH}"
export QML_IMPORT_PATH QML2_IMPORT_PATH
: "${QT_QPA_PLATFORM:=wayland}"
export QT_QPA_PLATFORM
# The compositor has no GL/dmabuf import; QtQuick renders through the
# software (raster) scenegraph into wl_shm buffers.
: "${QT_QUICK_BACKEND:=software}"
export QT_QUICK_BACKEND
# QuickShell links the host/glibc libpam.so.0, while /disk/lib/libpam.so.0
# is the native FerrumOS PAM library used by sddm/dm-auth.  The host copy is
# packaged in /disk/lib/host, so prefer that directory only for this process.
: "${LD_LIBRARY_PATH:=/disk/lib:/lib:/disk/lib64:/lib64}"
LD_LIBRARY_PATH="/disk/lib/host:$LD_LIBRARY_PATH"
export LD_LIBRARY_PATH

exec /disk/bin/quickshell -p "$CONFIG"
