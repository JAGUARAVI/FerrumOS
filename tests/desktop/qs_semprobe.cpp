/* qs_semprobe: the cross-thread wake-up Qt::BlockingQueuedConnection uses.
 *
 * LogManager::initFs() dispatches ThreadLogging::initFs to the logging thread
 * with Qt::BlockingQueuedConnection.  That connection posts a QMetaCallEvent
 * carrying a QSemaphore and the caller blocks in QSemaphore::acquire().
 * If the release wake-up is lost, the caller sleeps forever even though the
 * logging thread has finished and printed its last line.
 *
 * This probe exercises:
 *   1. QSemaphore release-from-thread -> acquire on main
 *   2. QMetaObject::invokeMethod(Qt::BlockingQueuedConnection) into a QThread
 */
#include <QCoreApplication>
#include <QObject>
#include <QSemaphore>
#include <QThread>
#include <cstdio>
#include <thread>

class Worker : public QObject {
    Q_OBJECT
public:
    int calls = 0;
public slots:
    void ping()
    {
        calls++;
        printf("QS-SEM slot ping %d\n", calls);
        fflush(stdout);
    }
};

int main(int argc, char **argv)
{
    QCoreApplication app(argc, argv);

    printf("QS-SEM semaphore start\n");
    fflush(stdout);
    QSemaphore sem;
    std::thread t([&sem]() {
        std::this_thread::sleep_for(std::chrono::milliseconds(100));
        printf("QS-SEM releasing\n");
        fflush(stdout);
        sem.release();
    });
    sem.acquire();
    printf("QS-SEM semaphore acquired\n");
    fflush(stdout);
    t.join();

    printf("QS-SEM blocking-queued start\n");
    fflush(stdout);
    QThread thread;
    Worker worker;
    worker.moveToThread(&thread);
    QObject::connect(&thread, &QThread::started, [&worker]() {
        printf("QS-SEM worker thread started\n");
        fflush(stdout);
        printf("QS-SEM worker slot direct %d\n", worker.calls);
        fflush(stdout);
    });
    thread.start();
    bool ok = QMetaObject::invokeMethod(&worker, "ping",
                                        Qt::BlockingQueuedConnection);
    printf("QS-SEM invoke ok=%d calls=%d\n", int(ok), worker.calls);
    fflush(stdout);
    thread.quit();
    thread.wait();
    printf("QS-SEM DONE\n");
    return 0;
}

#include "qs_semprobe.moc"
