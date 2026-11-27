#include <cstdio>
#include <thread>
#include <mutex>
#include <vector>
#include <condition_variable>
#include <atomic>
extern "C" int main(){
  std::mutex m; int counter=0;
  std::vector<std::thread> ts;
  for (int i=0;i<4;i++)
    ts.emplace_back([&]{ for(int k=0;k<500;k++){ std::lock_guard<std::mutex> g(m); counter++; } });
  for (auto &t: ts) t.join();
  std::printf("counter=%d\n", counter);
  std::atomic<int> done{0};
  std::condition_variable cv; bool ready=false;
  std::thread w([&]{ std::unique_lock<std::mutex> lk(m); cv.wait(lk,[&]{return ready;}); done=1; });
  { std::lock_guard<std::mutex> g(m); ready=true; } cv.notify_one();
  w.join();
  std::printf("cv done=%d\n", done.load());
  std::printf("CXX-THREADS OK\n");
  return 0;
}
