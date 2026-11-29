// Installed-package C++17 gate: STL containers/algorithms, exceptions, RTTI,
// virtual dispatch, std::function, iostream and file I/O.
#include <algorithm>
#include <cstdio>
#include <fstream>
#include <functional>
#include <iomanip>
#include <map>
#include <memory>
#include <numeric>
#include <sstream>
#include <stdexcept>
#include <string>
#include <unordered_map>
#include <vector>

struct Error : std::runtime_error {
    explicit Error(const std::string &m) : std::runtime_error(m) {}
};

struct Shape {
    virtual ~Shape() = default;
    virtual double area() const = 0;
    virtual const char *name() const = 0;
};

struct Square : Shape {
    explicit Square(double s) : side(s) {}
    double area() const override { return side * side; }
    const char *name() const override { return "square"; }
    double side;
};

struct Circle : Shape {
    explicit Circle(double r) : radius(r) {}
    double area() const override { return 3.141592653589793 * radius * radius; }
    const char *name() const override { return "circle"; }
    double radius;
};

int main(int argc, char **argv)
{
    const std::string path =
        argc > 1 ? argv[1] : "/disk/tc/out/pkgcxx.txt";
    std::vector<std::string> words{"delta", "alpha", "gamma", "beta"};
    std::sort(words.begin(), words.end());

    std::unordered_map<std::string, int> index;
    for (std::size_t i = 0; i < words.size(); ++i)
        index[words[i]] = static_cast<int>(i) + 1;

    std::vector<std::unique_ptr<Shape>> shapes;
    shapes.emplace_back(new Square(3.0));
    shapes.emplace_back(new Circle(2.0));
    double area = 0.0;
    for (const auto &s : shapes)
        area += s->area();

    std::ostringstream line;
    line << "PKGCXX words=";
    for (std::size_t i = 0; i < words.size(); ++i)
        line << (i ? "," : "") << words[i];
    line << " sum=" << std::accumulate(index.begin(), index.end(), 0,
                                       [](int a, const auto &kv) {
                                           return a + kv.second;
                                       })
         << " area=" << std::fixed << std::setprecision(2) << area;

    std::string caught;
    int code = 0;
    try {
        throw Error("cxx-pkg-boom");
    } catch (const std::exception &e) {
        caught = e.what();
        code = 7;
    }

    std::ofstream out(path, std::ios::binary | std::ios::trunc);
    if (!out)
        return 2;
    out << line.str() << " caught=" << caught << "\n";
    out.close();

    std::ifstream in(path, std::ios::binary);
    std::string back;
    std::getline(in, back);
    const bool rtti = dynamic_cast<Square *>(shapes[0].get()) != nullptr;
    const double square = std::function<double(double)>(
        [](double x) { return x * x; })(4.0);

    std::printf("%s rtti=%s fn=%.0f\n", back.c_str(), rtti ? "yes" : "no",
                square);
    std::printf("PKGCXX OK\n");
    return code == 7 && caught == "cxx-pkg-boom" && rtti && square == 16.0 &&
                   area > 21.0 && words.front() == "alpha" &&
                   back.find("PKGCXX") == 0
               ? 0
               : 1;
}
