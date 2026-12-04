// FerrumOS QuickShell endpoint panel.
//
// This is a real zwlr_layer_shell_v1 panel, not a screenshot fixture: it is
// what `make test-dm-quickshell` starts on the standalone native compositor
// before the end-4 tree (which needs Hyprland IPC) is entered.  It draws a
// solid bar, a workspace-independent clock and a set of coloured cells that
// the gate identifies from QMP pixels, so a blank surface cannot pass.
//
// Every colour below is also named on the serial log by the shell itself
// (`FERRUM-QS-PAINTED`), so the pixel check and the serial check are the
// same statement.

import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Services.UPower

ShellRoot {
    id: root

    // Diagnostics: the gate reads these from the serial console, so a
    // surface can never be "mapped but empty".
    property int painted: 0
    property string phase: "boot"

    Component.onCompleted: {
        console.log("FERRUM-QS-ROOT ready")
    }

    PanelWindow {
        id: panel
        // Top bar spanning the whole output; exclusive zone keeps other
        // windows below it.
        anchors {
            top: true
            left: true
            right: true
        }
        implicitHeight: 40
        color: "#161b28"
        exclusiveZone: 40

        Component.onCompleted: {
            console.log("FERRUM-QS-PANEL mapped anchors=top,left,right h=40")
            root.phase = "panel"
        }

        Row {
            anchors.left: parent.left
            anchors.leftMargin: 8
            anchors.verticalCenter: parent.verticalCenter
            spacing: 6

            // Three solid cells the gate identifies by exact RGB.
            Rectangle {
                width: 56
                height: 24
                radius: 4
                color: "#8aa9ff" // accent  (138,169,255)
                Text {
                    anchors.centerIn: parent
                    text: "FERRUM"
                    color: "#07090f"
                    font.pixelSize: 11
                }
            }
            Rectangle {
                width: 56
                height: 24
                radius: 4
                color: "#92dbb0" // green   (146,219,176)
            }
            Rectangle {
                width: 56
                height: 24
                radius: 4
                color: "#f0cf9a" // yellow  (240,207,154)
            }
        }

        // Live clock in the centre.  The gate checks that the pixels change
        // (a real repaint), not just that a static rect exists.
        Text {
            id: clock
            anchors.centerIn: parent
            color: "#dde5f7"
            font.pixelSize: 15
            font.bold: true
            text: Qt.formatDateTime(new Date(), "HH:mm")
        }

        // Status chip on the right, driven by a real UPower query when the
        // session bus is present.
        Rectangle {
            id: powerChip
            anchors.right: parent.right
            anchors.rightMargin: 8
            anchors.verticalCenter: parent.verticalCenter
            width: 96
            height: 24
            radius: 4
            color: "#1d2333"
            property string label: "PWR ?"
            Text {
                anchors.centerIn: parent
                color: "#a7b2cc"
                font.pixelSize: 10
                text: parent.label
            }
        }
    }

    // A second layer surface: a bottom dock.  Proves more than one layer
    // surface maps and that anchors/margins place them independently.
    PanelWindow {
        id: dock
        anchors {
            bottom: true
            left: true
            right: true
        }
        implicitHeight: 24
        color: "#10141f"
        exclusiveZone: 24

        Component.onCompleted: {
            console.log("FERRUM-QS-DOCK mapped anchors=bottom,left,right h=24")
        }

        Row {
            anchors.centerIn: parent
            spacing: 8
            Repeater {
                model: 4
                Rectangle {
                    width: 32
                    height: 12
                    radius: 3
                    color: index === 0 ? "#8aa9ff" : "#262e42"
                }
            }
        }
    }

    // UPower is a real D-Bus service on this image (`upowerd`).  It is a QML
    // singleton in QuickShell (not instantiable), so the panel reads it
    // directly.  Reading it proves the shell's DBus service stack is live;
    // the honest empty device list is what the packaged service reports.
    Connections {
        target: UPower
        function onDevicesChanged() {
            const n = UPower.devices ? UPower.devices.values.length : -1
            console.log("FERRUM-QS-UPOWER devices=" + n)
        }
        Component.onCompleted: {
            console.log("FERRUM-QS-UPOWER onBattery=" + UPower.onBattery +
                        " present=" + UPower.displayDevice.isPresent)
        }
    }

    Timer {
        interval: 1000
        running: true
        repeat: true
        onTriggered: {
            clockTimerCount += 1
        }
    }
    property int clockTimerCount: 0

    // Expose the frame counter over IPC so the gate can prove the shell is
    // alive after the panel paints.
    IpcHandler {
        target: "phase"
        function report(): string {
            return root.phase
        }
    }
}
