/* Fully static Linux-ABI C++17 gate: templates, STL containers, exceptions,
 * RTTI, std::function, std::sort and std::thread, linked with -static so the
 * result has no PT_INTERP and no DT_NEEDED.
 *
 * The in-guest toolchain carries libc.a/libstdc++.a/libgcc.a/libm.a and the
 * nonshared/pthread/dl objects, which is what makes an offline deployment
 * possible: a guest-built binary runs on a system with no /disk/lib at all.
 */
#include <algorithm>
#include <cstdio>
#include <functional>
#include <map>
#include <numeric>
#include <stdexcept>
#include <string>
#include <thread>
#include <typeinfo>
#include <vector>

template <typename T> T twice(T v) { return v + v; }

template <> std::string twice<std::string>(std::string v) { return v + v; }

struct Account {
    virtual ~Account() = default;
    virtual long balance() const = 0;
};

struct Savings : Account {
    long b;
    explicit Savings(long v) : b(v) {}
    long balance() const override { return b; }
};

static long add_range(long lo, long hi)
{
    std::vector<long> v;
    for (long i = lo; i < hi; ++i)
        v.push_back(i);
    return std::accumulate(v.begin(), v.end(), 0L);
}

int main()
{
    std::map<std::string, int> counts;
    for (const char *w : {"pear", "apple", "pear", "fig", "apple", "pear"})
        ++counts[w];

    std::vector<int> nums{5, 3, 9, 1, 7};
    std::sort(nums.begin(), nums.end());

    std::string doubled = twice(std::string("ab"));
    const int n = twice(21);

    bool caught = false;
    std::string what;
    try {
        throw std::runtime_error("static-boom");
    } catch (const std::exception &e) {
        caught = true;
        what = e.what();
    }

    std::unique_ptr<Account> acc(new Savings(4200));
    const bool rtti = dynamic_cast<Savings *>(acc.get()) != nullptr &&
                      std::string(typeid(*acc).name()).find("Savings") !=
                          std::string::npos;

    std::function<long(long, long)> sum = add_range;
    long threaded = 0;
    std::thread t([&threaded]() { threaded = add_range(1, 101); });
    t.join();

    const long total = sum(1, 101);
    std::printf("STATIC counts=%zu sorted=%d%d%d%d%d doubled=%s twice=%d "
                "caught=%s rtti=%s balance=%ld thread=%ld total=%ld\n",
                counts.size(), nums[0], nums[1], nums[2], nums[3], nums[4],
                doubled.c_str(), n, what.c_str(), rtti ? "yes" : "no",
                acc->balance(), threaded, total);
    const bool ok = counts["pear"] == 3 && counts.size() == 3 &&
                    nums[0] == 1 && nums[4] == 9 && doubled == "abab" &&
                    n == 42 && caught && rtti && acc->balance() == 4200 &&
                    threaded == 5050 && total == 5050;
    std::printf("STATIC %s\n", ok ? "OK" : "FAIL");
    return ok ? 0 : 1;
}
