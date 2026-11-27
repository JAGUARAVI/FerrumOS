// Minimal C++ support for linking libc++abi into a Rust `std` program.
//
// libunwind's internal RTTI needs the `__cxxabiv1::__class_type_info` vtables,
// which libc++abi provides.  libc++abi also asks libc++ for the current
// new/unexpected/terminate handlers, but linking all of libc++ would duplicate
// the `std::bad_*` classes that libc++abi already defines.  Rust `std` uses
// panic=abort and never installs any of them, so these three symbols are
// enough.
//
// Declared by hand: including libc++'s <new>/<exception> drags in its config
// site, and these are the only declarations the shim needs.
namespace std {
typedef void (*new_handler)();
typedef void (*unexpected_handler)();
typedef void (*terminate_handler)();
new_handler get_new_handler() noexcept;
unexpected_handler get_unexpected() noexcept;
terminate_handler get_terminate() noexcept;
[[noreturn]] void terminate() noexcept;
[[noreturn]] void unexpected();
}  // namespace std

namespace std {
new_handler get_new_handler() noexcept { return nullptr; }
unexpected_handler get_unexpected() noexcept { return nullptr; }
terminate_handler get_terminate() noexcept { return nullptr; }
}  // namespace std

extern "C" void abort(void);

namespace std {
[[noreturn]] void terminate() noexcept { abort(); }
[[noreturn]] void unexpected() { abort(); }
}  // namespace std
