/* qs_qtprobe2: the Qt primitives the QuickShell panel exercises before its
 * first surface: font database, an offscreen QQuickWindow with a Rectangle
 * and a Text, and a QQuickRenderControl-less grab.
 */
#include <QGuiApplication>
#include <QFontDatabase>
#include <QImage>
#include <QPainter>
#include <QQmlApplicationEngine>
#include <QQmlComponent>
#include <QQmlEngine>
#include <QQuickItem>
#include <QQuickWindow>
#include <QTimer>
#include <QUrl>
#include <cstdio>

int main(int argc, char **argv)
{
    QGuiApplication app(argc, argv);
    printf("QS-QT2 platform=%s\n", QGuiApplication::platformName().toUtf8().constData());
    fflush(stdout);

    auto families = QFontDatabase::families();
    printf("QS-QT2 families=%d first=%s\n", int(families.size()),
           families.isEmpty() ? "" : families.first().toUtf8().constData());
    fflush(stdout);

    printf("QS-QT2 before-engine\n");
    fflush(stdout);
    QQmlEngine qi;
    printf("QS-QT2 engine-created\n");
    for (const auto &p : qi.importPathList())
        printf("QS-QT2   %s\n", p.toUtf8().constData());
    fflush(stdout);
    QQmlComponent itemComp(&qi);
    itemComp.setData(QByteArrayLiteral(
        "import QtQuick\n"
        "Item { width: 120; height: 40\n"
        "  Rectangle { anchors.fill: parent; color: '#8aa9ff' }\n"
        "  Text { anchors.centerIn: parent; text: 'ok'; color: 'black' }\n"
        "}\n"), QUrl());
    printf("QS-QT2 item-compile status=%d errors=%d\n",
           int(itemComp.status()), int(itemComp.errors().size()));
    for (const auto &e : itemComp.errors())
        printf("QS-QT2 error %s\n", e.toString().toUtf8().constData());
    fflush(stdout);
    QObject *item = itemComp.create();
    printf("QS-QT2 item-created %d\n", int(item != nullptr));
    fflush(stdout);

    QQmlApplicationEngine engine;
    engine.loadData(QByteArrayLiteral(
        "import QtQuick\n"
        "Window { width: 120; height: 40; visible: false\n"
        "  Rectangle { anchors.fill: parent; color: '#8aa9ff' }\n"
        "  Text { anchors.centerIn: parent; text: 'ok'; color: 'black' }\n"
        "}\n"));
    printf("QS-QT2 loaded root=%d\n", int(engine.rootObjects().size()));
    fflush(stdout);
    if (engine.rootObjects().isEmpty()) {
        printf("QS-QT2 DONE\n");
        return 1;
    }
    auto *window = qobject_cast<QQuickWindow *>(engine.rootObjects().first());
    if (!window) {
        printf("QS-QT2 no-window\n");
        return 1;
    }
    QImage image(120, 40, QImage::Format_ARGB32);
    image.fill(Qt::black);
    window->grabWindow();
    image.save("/tmp/qsqt2.ppm", "PPM");
    printf("QS-QT2 window=%dx%d exposed=%d\n", window->width(), window->height(),
           int(window->isExposed()));
    printf("QS-QT2 DONE\n");
    return 0;
}
