pragma Singleton
import QtQuick

// FerrumOS shim: KSyntaxHighlighting is a KDE Frameworks library that is not
// part of the FerrumOS runtime.  The AI-chat code block imports it; returning
// a "none" definition makes the block render as plain monospace text instead
// of failing to load the whole shell.
QtObject {
    function definitionForName(name) { return "none" }
}
