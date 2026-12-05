/* qs_enginetest: QQmlEngine construction without a GUI platform.
 *
 * The endpoint panel is a QML tree loaded by `quickshell`, and the first
 * thing it does is construct a QQmlEngine and resolve its imports.  When the
 * panel stalls right after its log header, the interesting question is
 * whether the stall is in the QML runtime itself (import scanning, type
 * registration, the loader thread) or in the Wayland/Quick window that
 * follows.  This probe answers that by running QCoreApplication only: no
 * QGuiApplication, no platform plugin, no window.
 *
 * It exercises the same pieces the shell touches before its first surface:
 * engine construction, the default import paths, compiling an `Item` that
 * imports QtQuick, and loading a packaged `quickshell` QML module.
 */
#include <QCoreApplication>
#include <QDir>
#include <QQmlComponent>
#include <QQmlEngine>
#include <QUrl>
#include <cstdio>

static void mark(const char *what)
{
    printf("QS-ENGINE %s\n", what);
    fflush(stdout);
}

int main(int argc, char **argv)
{
    QCoreApplication app(argc, argv);
    mark("start");

    mark("before-engine");
    QQmlEngine engine;
    mark("engine-created");
    for (const auto &p : engine.importPathList())
        printf("QS-ENGINE   %s\n", p.toUtf8().constData());
    fflush(stdout);

    /* QtQuick itself: the panel's every window is QtQuick. */
    mark("compile Item import QtQuick");
    {
        QQmlComponent comp(&engine);
        comp.setData(QByteArrayLiteral(
            "import QtQuick\n"
            "Item { width: 10; height: 10 }\n"), QUrl());
        printf("QS-ENGINE QtQuick status=%d errors=%d\n",
               int(comp.status()), int(comp.errors().size()));
        for (const auto &e : comp.errors())
            printf("QS-ENGINE error %s\n", e.toString().toUtf8().constData());
        fflush(stdout);
        if (comp.status() != QQmlComponent::Ready)
            mark("QtQuick NOT READY");
        else
            mark("QtQuick ready");
    }

    /* The packaged QuickShell module the endpoint imports. */
    mark("compile Quickshell module");
    {
        QQmlComponent comp(&engine);
        comp.setData(QByteArrayLiteral(
            "import Quickshell\n"
            "QtObject { }\n"), QUrl("qrc:/qs_enginetest.qml"));
        printf("QS-ENGINE Quickshell status=%d errors=%d\n",
               int(comp.status()), int(comp.errors().size()));
        for (const auto &e : comp.errors())
            printf("QS-ENGINE error %s\n", e.toString().toUtf8().constData());
        fflush(stdout);
        if (comp.status() != QQmlComponent::Ready)
            mark("Quickshell NOT READY");
        else
            mark("Quickshell ready");
    }

    mark("DONE");
    return 0;
}
