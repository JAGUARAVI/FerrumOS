// In-guest Clang++ gate for C++17 threads and exceptions on the Linux ABI.
//
// libstdc++'s std::thread is backed by glibc pthreads, which in turn uses
// clone/futex.  This gate proves the thread path, a condition variable, a
// typed exception and STL containers all work in one in-guest-compiled
// program.
#include <atomic>
#include <condition_variable>
#include <cstdio>
#include <functional>
#include <map>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

int main()
{
    std::mutex mu;
    std::condition_variable cv;
    bool ready = false;
    std::atomic<int> done{0};
    long counter = 0;

    std::vector<std::thread> pool;
    for (int i = 0; i < 4; ++i) {
        pool.emplace_back([&, i] {
            for (int k = 0; k < 500; ++k) {
                std::lock_guard<std::mutex> g(mu);
                counter += i + 1;
            }
        });
    }
    std::thread waiter([&] {
        std::unique_lock<std::mutex> lk(mu);
        cv.wait(lk, [&] { return ready; });
        done = 1;
    });
    for (auto &t : pool)
        t.join();
    {
        std::lock_guard<std::mutex> g(mu);
        ready = true;
    }
    cv.notify_one();
    waiter.join();

    std::map<std::string, int> m{{"alpha", 1}, {"beta", 2}};
    std::function<int(int)> twice = [](int x) { return x * 2; };
    std::string what;
    bool caught = false;
    try {
        throw std::runtime_error("cxx-thread-boom");
    } catch (const std::exception &e) {
        caught = true;
        what = e.what();
    }

    std::printf("CXXTHREAD counter=%ld done=%d map=%zu twice=%d caught=%s\n",
                counter, done.load(), m.size(), twice(21), what.c_str());
    std::printf("CXXTHREAD OK\n");
    return (counter == 5000 && done.load() == 1 && m.size() == 2 &&
            twice(21) == 42 && caught && what == "cxx-thread-boom")
               ? 0
               : 1;
}
