/*
 * Real bash loadable builtin that calls bash's exported helper API.
 *
 * `builtin_error` is exported by the host bash dynamic symbol table (bash is
 * linked with -rdynamic on this distribution).  `printf` comes from libc,
 * which is already loaded in the shell's global scope, so resolving it through
 * the plugin's DT_NEEDED libc.so.6 entry is legitimate.
 */
#include "bash_abi.h"

extern int builtin_error(const char *, ...);
extern int printf(const char *, ...);
extern int fflush(void *);

static int api_builtin(WORD_LIST *list) {
  const char *arg = "(none)";
  if (list && list->word && list->word->word) {
    arg = list->word->word;
  }
  printf("api: printf from plugin arg=%s\n", arg);
  fflush((void *)0);
#ifdef FERRUM_BASH_BUILTIN_ERROR
  builtin_error("api: builtin_error from plugin arg=%s", arg);
#endif
  return EXECUTION_SUCCESS;
}

char *api_doc[] = {
  "FerrumOS bash loadable builtin calling builtin_error/printf.",
  "",
  (char *)0
};

struct builtin api_struct = {
  "api",
  api_builtin,
  BUILTIN_ENABLED,
  api_doc,
  "api [word]",
  0
};
