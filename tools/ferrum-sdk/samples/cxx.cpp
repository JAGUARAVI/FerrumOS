/* cxx.cpp -- C++ runtime sample: static constructors, new/delete, vtables,
 * function-local statics and __cxa_atexit.
 *
 * Build with:  ferrum-c++ cxx.cpp -o sdk-cxx
 * Flags used by the wrapper: -fno-exceptions -fno-rtti -fno-threadsafe-statics.
 *
 * Expected guest markers:
 *   FERRUM-SDK-CXX ctor preinit
 *   FERRUM-SDK-CXX ctor init
 *   FERRUM-SDK-CXX dtor
 *   FERRUM-SDK-CXX OK
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <new>

/* A class with a vtable: proves virtual dispatch survived the static link. */
class Shape {
public:
    Shape() : sides_(0) {}
    virtual ~Shape() {}
    virtual const char *name() const = 0;
    virtual int sides() const { return sides_; }

protected:
    int sides_;
};

class Triangle : public Shape {
public:
    Triangle() : Shape() { sides_ = 3; }
    const char *name() const override { return "triangle"; }
};

class Square : public Shape {
public:
    Square() : Shape() { sides_ = 4; }
    const char *name() const override { return "square"; }
};

/* A global whose constructor runs from .init_array.  The destructor is
 * registered through __cxa_atexit and must run before .fini_array. */
class Tracker {
public:
    Tracker(const char *tag) : tag_(tag) {
        printf("FERRUM-SDK-CXX ctor %s\n", tag_);
    }
    ~Tracker() { printf("FERRUM-SDK-CXX dtor %s\n", tag_); }
    const char *tag() const { return tag_; }

private:
    const char *tag_;
};

static Tracker g_tracker("init");

/* __attribute__((constructor)) is the C spelling of the same mechanism; it
 * exercises .init_array ordering against the C++ global above. */
extern "C" void __attribute__((constructor)) ctor_attr(void) {
    printf("FERRUM-SDK-CXX ctor attribute\n");
}

static int local_static_calls = 0;

static int &local_static(void) {
    /* -fno-threadsafe-statics means no __cxa_guard_* here; the initialiser
     * still runs exactly once. */
    static int value = 1234;
    local_static_calls++;
    return value;
}

int main(void) {
    int bad = 0;

    printf("FERRUM-SDK-CXX tracker=%s\n", g_tracker.tag());

    /* new/delete, including arrays and the nothrow form. */
    Shape *shapes[2];
    shapes[0] = new Triangle();
    shapes[1] = new Square();
    for (int i = 0; i < 2; i++) {
        printf("FERRUM-SDK-CXX shape %s sides=%d\n", shapes[i]->name(),
               shapes[i]->sides());
        if (shapes[i]->sides() != (i == 0 ? 3 : 4)) {
            bad = 1;
        }
    }
    for (int i = 0; i < 2; i++) {
        delete shapes[i];
    }

    int *arr = new int[64];
    for (int i = 0; i < 64; i++) {
        arr[i] = i * 3;
    }
    if (arr[63] != 189) {
        bad = 1;
    }
    delete[] arr;

    char *nothrow_buf = new (std::nothrow) char[128];
    if (nothrow_buf == nullptr) {
        printf("FERRUM-SDK-CXX nothrow new null\n");
        bad = 1;
    } else {
        memset(nothrow_buf, 'x', 128);
        delete[] nothrow_buf;
    }

    /* Local static initialisation runs once, on first call. */
    int &v1 = local_static();
    int &v2 = local_static();
    if (&v1 != &v2 || v1 != 1234 || local_static_calls != 2) {
        printf("FERRUM-SDK-CXX local static wrong\n");
        bad = 1;
    }

    /* atexit ordering: registered after the C++ global's destructor, so it
     * runs before it (LIFO). */
    atexit([]() { printf("FERRUM-SDK-CXX atexit\n"); });

    if (bad) {
        puts("FERRUM-SDK-CXX FAIL");
        return 1;
    }
    puts("FERRUM-SDK-CXX OK");
    return 0;
}
