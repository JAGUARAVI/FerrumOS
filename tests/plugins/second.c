/*
 * Second, independent real bash loadable builtin: walks bash's WORD_LIST and
 * returns a caller-visible status, proving a second dlopen'd object and the
 * struct layout.
 */
#include "bash_abi.h"

static int second_builtin(WORD_LIST *list) {
  extern int printf(const char *, ...);
  extern int fflush(void *);
  int argc = 0;
  WORD_LIST *w;
  for (w = list; w; w = w->next) {
    const char *s = (w->word && w->word->word) ? w->word->word : "(null)";
    printf("second: argv[%d]=%s\n", argc, s);
    argc++;
  }
  fflush((void *)0);
  return argc > 1 ? EXECUTION_FAILURE : EXECUTION_SUCCESS;
}

char *second_doc[] = {
  "FerrumOS second bash loadable builtin.",
  "",
  "Prints every WORD_LIST element; fails if more than one argument is given.",
  (char *)0
};

struct builtin second_struct = {
  "second",
  second_builtin,
  BUILTIN_ENABLED,
  second_doc,
  "second [args...]",
  0
};
