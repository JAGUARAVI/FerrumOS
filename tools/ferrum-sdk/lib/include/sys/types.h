/* FerrumOS SDK freestanding sys/types.h.
 *
 * Types are the x86_64 LP64 shapes.  They exist so `<unistd.h>`/`<sys/stat.h>`
 * read normally; they are not evidence of a full POSIX type system.
 */
#ifndef FERRUM_SYS_TYPES_H
#define FERRUM_SYS_TYPES_H

#include <stddef.h>
#include <stdint.h>

typedef long ssize_t;
typedef long off_t;
typedef int pid_t;
typedef unsigned int mode_t;
typedef unsigned int uid_t;
typedef unsigned int gid_t;
typedef unsigned long dev_t;
typedef unsigned long ino_t;
typedef unsigned long nlink_t;

#endif /* FERRUM_SYS_TYPES_H */
