/*
 * Minimal, exact subset of the GNU bash 5.2 loadable-builtin ABI.
 *
 * Most distributions do not ship bash's -devel style headers, so these
 * declarations are copied from the real bash 5.2 headers (verified against
 * the Ubuntu bash-builtins 5.2.21 headers):
 *
 *   typedef struct word_desc { char *word; int flags; } WORD_DESC;
 *   typedef struct word_list { struct word_list *next; WORD_DESC *word; } WORD_LIST;
 *   typedef int sh_builtin_func_t (WORD_LIST *);
 *   struct builtin {
 *     char *name;
 *     sh_builtin_func_t *function;
 *     int flags;
 *     char * const *long_doc;
 *     const char *short_doc;
 *     char *handle;
 *   };
 *
 * Note that `WORD_LIST.word` is a WORD_DESC *, not a char *; that changed
 * before bash 5.0 and is the most common stale-ABI mistake.
 *
 * `enable -f FILE NAME` dlopen()s FILE and dlsym()s `NAME_struct`; the
 * optional hooks are `NAME_builtin_load` and `NAME_builtin_unload`.
 */
#ifndef FERRUM_BASH_ABI_H
#define FERRUM_BASH_ABI_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct word_desc {
  char *word;
  int flags;
} WORD_DESC;

typedef struct word_list {
  struct word_list *next;
  WORD_DESC *word;
} WORD_LIST;

typedef int sh_builtin_func_t (WORD_LIST *);

struct builtin {
  char *name;
  sh_builtin_func_t *function;
  int flags;
  char * const *long_doc;
  const char *short_doc;
  char *handle;
};

/* builtins.h flag bits (5.2). */
#define BUILTIN_ENABLED     0x01
#define BUILTIN_DELETED     0x02
#define STATIC_BUILTIN      0x04
#define SPECIAL_BUILTIN     0x08
#define ASSIGNMENT_BUILTIN  0x10
#define POSIX_BUILTIN       0x20
#define LOCALVAR_BUILTIN    0x40
#define ARRAYREF_BUILTIN    0x80

/* shell.h exit statuses used by builtins. */
#define EXECUTION_SUCCESS 0
#define EXECUTION_FAILURE 1
#define EX_USAGE          258

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_BASH_ABI_H */
