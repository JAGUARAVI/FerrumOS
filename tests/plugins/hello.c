/*
 * Real bash loadable builtin, no bash-internal calls.
 *
 * Built with `gcc -fPIC -shared`; bash's `enable -f /disk/plugins/hello.so
 * hello` dlopen()s this object and dlsym()s `hello_struct`.
 */
#include "bash_abi.h"

/* Use the raw syscall so the object has no libc dependency at all. */
static long raw_write(int fd, const void *buf, unsigned long len) {
  long ret;
  __asm__ volatile ("syscall"
                    : "=a"(ret)
                    : "a"(1L), "D"((long)fd), "S"(buf), "d"(len)
                    : "rcx", "r11", "memory");
  return ret;
}

static int hello_builtin(WORD_LIST *list) {
  (void)list;
  static const char msg[] = "hello: real bash loadable builtin OK\n";
  raw_write(1, msg, sizeof(msg) - 1);
  return EXECUTION_SUCCESS;
}

int hello_builtin_load(char *s) {
  (void)s;
  static const char msg[] = "hello: builtin_load hook OK\n";
  raw_write(1, msg, sizeof(msg) - 1);
  return 1;
}

void hello_builtin_unload(char *s) {
  (void)s;
  static const char msg[] = "hello: builtin_unload hook OK\n";
  raw_write(1, msg, sizeof(msg) - 1);
}

char *hello_doc[] = {
  "FerrumOS real-bash loadable builtin fixture.",
  "",
  "Prints a marker and returns success.  It deliberately calls no bash API.",
  (char *)0
};

struct builtin hello_struct = {
  "hello",
  hello_builtin,
  BUILTIN_ENABLED,
  hello_doc,
  "hello",
  0
};
