/* qs_vfsprobe: the Qt startup primitives that could block.
 * Each step prints before and after so a hang names the call.
 */
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QStorageInfo>
#include <QtGlobal>
#include <sys/inotify.h>
#include <sys/statfs.h>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <fcntl.h>
#include <unistd.h>

static void mark(const char *what)
{
    printf("QS-VFS %s\n", what);
    fflush(stdout);
}

int main()
{
    mark("start");

    struct statfs st;
    mark("statfs /disk");
    int rc = statfs("/disk", &st);
    printf("QS-VFS statfs rc=%d errno=%d f_type=%lx\n", rc, errno,
           (unsigned long)st.f_type);
    fflush(stdout);

    mark("inotify_init1");
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    printf("QS-VFS inotify fd=%d errno=%d\n", fd, errno);
    fflush(stdout);
    if (fd >= 0) {
        mark("inotify_add_watch /disk/lib/qt6/qml");
        int wd = inotify_add_watch(fd, "/disk/lib/qt6/qml", IN_ALL_EVENTS);
        printf("QS-VFS watch wd=%d errno=%d (%s)\n", wd, errno, strerror(errno));
        fflush(stdout);
        close(fd);
    }

    mark("QStorageInfo");
    QStorageInfo storage("/disk");
    printf("QS-VFS storage valid=%d ready=%d fs=%s\n", int(storage.isValid()),
           int(storage.isReady()), storage.fileSystemType().constData());
    fflush(stdout);

    mark("QDir entryList /disk/lib/qt6/qml/QtQuick");
    QDir qdir("/disk/lib/qt6/qml/QtQuick");
    printf("QS-VFS entries=%d\n", int(qdir.entryList(QDir::AllEntries).size()));
    fflush(stdout);

    mark("QFileInfo statx");
    QFileInfo fi("/disk/lib/qt6/qml/QtQuick/qmldir");
    printf("QS-VFS exists=%d size=%lld\n", int(fi.exists()),
           (long long)fi.size());
    fflush(stdout);

    mark("DONE");
    return 0;
}
