import QtQuick

// No-op shim; see Repository.qml.  Properties mirror the KSyntaxHighlighting
// QML type so existing bindings stay valid.
QtObject {
    property var textEdit
    property var repository
    property var definition
    property var theme
}
