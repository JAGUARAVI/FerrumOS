// In-guest Clang++ C++17 gate: vector/string/map, exceptions, RTTI,
// virtual dispatch, std::function and a lambda.
#include <algorithm>
#include <cstdio>
#include <functional>
#include <map>
#include <stdexcept>
#include <string>
#include <typeinfo>
#include <vector>

struct Shape {
    virtual ~Shape() = default;
    virtual const char *name() const = 0;
};

struct Circle : Shape {
    const char *name() const override { return "circle"; }
};

int main()
{
    std::vector<std::string> v{"gamma", "alpha", "beta"};
    std::sort(v.begin(), v.end());

    std::map<std::string, int> m;
    for (std::size_t i = 0; i < v.size(); ++i)
        m[v[i]] = static_cast<int>(i) + 1;

    std::string joined;
    for (const auto &s : v) {
        if (!joined.empty())
            joined += ",";
        joined += s;
    }

    bool caught = false;
    std::string what;
    try {
        throw std::runtime_error("cxx17-boom");
    } catch (const std::exception &e) {
        caught = true;
        what = e.what();
    }

    Shape *shape = new Circle();
    const bool rtti =
        dynamic_cast<Circle *>(shape) != nullptr &&
        std::string(typeid(*shape).name()).find("Circle") != std::string::npos;

    std::function<int(int)> square = [](int x) { return x * x; };

    int sum = 0;
    for (const auto &kv : m)
        sum += kv.second;

    std::printf("CXX17 vector=%s map=%zu sum=%d caught=%s rtti=%s fn=%d\n",
                joined.c_str(), m.size(), sum, what.c_str(),
                rtti ? "yes" : "no", square(7));
    std::printf("CXX17 OK\n");

    delete shape;
    return (joined == "alpha,beta,gamma" && m.size() == 3 && sum == 6 &&
            caught && what == "cxx17-boom" && rtti && square(7) == 49)
               ? 0
               : 1;
}
