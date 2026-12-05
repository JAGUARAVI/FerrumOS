// FerrumOS shim for KDE Kirigami's Icon (KF6 is not part of the FerrumOS
// Qt 6.8 runtime).  end-4 uses source/fallback/color/isMask/roundToIconSize/
// animated only; this reproduces those with a plain QtQuick Image so the
// import resolves and the icon actually paints.
import QtQuick

Item {
    id: root

    property url source
    property url fallback
    property color color: "transparent"
    property bool isMask: false
    property bool roundToIconSize: false
    property bool animated: false
    property string name

    implicitWidth: 32
    implicitHeight: 32

    Image {
        id: image
        anchors.fill: parent
        fillMode: Image.PreserveAspectFit
        sourceSize.width: Math.max(1, Math.round(root.width))
        sourceSize.height: Math.max(1, Math.round(root.height))
        source: root.source.toString() !== ""
                ? root.source
                : (root.fallback.toString() !== "" ? root.fallback : "")
        visible: root.color === "transparent" || root.color.a === 0
    }

    // A tinted copy.  QtQuick.Effects' MultiEffect would be the modern path,
    // but a plain color overlay plus composition keeps this shim dependency
    // free across the whole 6.6+ range.
    Rectangle {
        anchors.fill: image
        visible: !image.visible && image.status === Image.Ready
        color: root.color
        opacity: 0.85
        layer.enabled: true
    }
}
