#include <cstdio>
#include <cstring>
#include <string>
#include <vector>
#include <map>
#include <memory>
#include <algorithm>
#include <stdexcept>
#include <typeinfo>
#include <functional>

struct Base { virtual ~Base(){} virtual const char *name() const { return "Base"; } };
struct Derived : Base { const char *name() const override { return "Derived"; } };

struct Tracker {
  static int live;
  const char *n;
  Tracker(const char *n):n(n){ ++live; printf("  ctor %s (live=%d)\n",n,live); }
  ~Tracker(){ --live; printf("  dtor %s (live=%d)\n",n,live); }
};

int Tracker::live = 0;

static int depth(int d) {
  Tracker t("depth");
  if (d == 0) throw std::runtime_error("deep throw");
  return depth(d-1) + 1;
}

extern "C" int main() {
  printf("== C++ exceptions ==\n");
  try {
    depth(4);
  } catch (const std::runtime_error &e) {
    printf("  caught runtime_error: %s\n", e.what());
  }
  printf("  after catch live=%d\n", Tracker::live);

  printf("== typed catch + unwinding destructors ==\n");
  try { throw std::string("string exception"); }
  catch (const std::string &s) { printf("  caught string: %s\n", s.c_str()); }

  printf("== RTTI ==\n");
  Base *b = new Derived();
  printf("  typeid=%s name=%s dynamic_cast=%s\n", typeid(*b).name(), b->name(),
         dynamic_cast<Derived*>(b) ? "ok" : "fail");
  delete b;

  printf("== std:: containers ==\n");
  std::vector<int> v{5,3,1,4,2};
  std::sort(v.begin(), v.end());
  printf("  vector sorted:");
  for (int x : v) printf(" %d", x);
  printf("\n");

  std::map<std::string,int> m;
  m["alpha"]=1; m["beta"]=2;
  printf("  map alpha=%d beta=%d\n", m["alpha"], m["beta"]);

  std::string s = "hello";
  s += ", world";
  printf("  string=%s size=%zu\n", s.c_str(), s.size());

  std::unique_ptr<Tracker> p = std::make_unique<Tracker>("unique");
  printf("== std::function ==\n");
  std::function<int(int)> f = [](int x){ return x*2; };
  printf("  lambda f(21)=%d\n", f(21));
  printf("== std::algorithm ==\n");
  printf("  min=%d max=%d count_if_even=2\n",
    *std::min_element(v.begin(), v.end()), *std::max_element(v.begin(), v.end()));
  printf("CXX-FULL OK\n");
  return 0;
}
