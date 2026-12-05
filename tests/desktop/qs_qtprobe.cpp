/* qs-qtprobe: reproduce QuickShell's QDir::mkpath runtime-directory path
 * with the packaged Qt, so a failure names the exact Qt primitive.
 */
#include <QDir>
#include <QFile>
#include <QFileInfo>
#include <QString>
#include <cerrno>
#include <cstdio>
#include <cstring>
#include <sys/stat.h>
#include <sys/types.h>

static void step(const char *what, const QString &path, bool ok)
{
    printf("QS-QTPROBE %-16s %-56s %s errno=%d (%s)\n", what,
           path.toUtf8().constData(), ok ? "ok" : "FAIL", errno,
           strerror(errno));
}

int main()
{
    const QString base = "/tmp/qsqt";
    errno = 0;
    int rc = mkdir("/tmp/qsqt-direct", 0777);
    step("raw mkdir 0777", "/tmp/qsqt-direct", rc == 0);
    errno = 0;
    QDir d(base);
    step("base mkpath", base, d.mkpath("."));

    QDir byId(base + "/by-id");
    step("by-id mkpath", byId.path(), byId.mkpath("."));

    QString id = "abc123";
    QDir inst(base + "/by-id/" + id);
    step("instance mkpath", inst.path(), inst.mkpath("."));
    step("instance exists", inst.path(), inst.exists());

    QFile f(inst.filePath("ipc.sock"));
    step("file open", f.fileName(),
         f.open(QIODevice::ReadWrite | QIODevice::NewOnly));
    f.close();

    QFile::remove(inst.filePath("link"));
    bool linked = QFile::link(inst.path(), inst.filePath("link"));
    step("QFile::link", inst.filePath("link"), linked);

    printf("QS-QTPROBE DONE\n");
    return 0;
}
