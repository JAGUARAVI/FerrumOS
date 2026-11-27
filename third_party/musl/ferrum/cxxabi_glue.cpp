/* FerrumOS native C++ runtime glue.
 *
 * libc++abi's cxa_exception.cpp and cxa_personality.cpp reference two
 * internal handlers (std::__terminate / std::__unexpected) that libc++'s own
 * translation units normally define.  Because this build links libc++ and
 * libc++abi as separate archives without libc++'s CMake partitioning, those
 * two definitions are supplied here.  They are thin: the real policy lives in
 * std::terminate / std::unexpected, which libc++ defines.
 *
 * Nothing else belongs in this file: it exists so the exception machinery
 * links, not to paper over a missing ABI.
 */
#include <cstdlib>
#include <exception>

namespace std {

_LIBCPP_NORETURN void __terminate(void (*func)()) noexcept {
  try {
    func();
  } catch (...) {
  }
  abort();
}

_LIBCPP_NORETURN void __unexpected(void (*func)()) {
  func();
  abort();
}

} // namespace std
