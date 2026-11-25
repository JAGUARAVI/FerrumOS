/* FerrumOS SDK fcntl.h */
#ifndef FERRUM_FCNTL_H
#define FERRUM_FCNTL_H

#include <ferrum/abi.h>
#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif

#define O_RDONLY    FERRUM_O_RDONLY
#define O_WRONLY    FERRUM_O_WRONLY
#define O_RDWR      FERRUM_O_RDWR
#define O_ACCMODE   FERRUM_O_ACCMODE
#define O_CREAT     FERRUM_O_CREAT
#define O_NOCTTY    FERRUM_O_NOCTTY
#define O_TRUNC     FERRUM_O_TRUNC
#define O_APPEND    FERRUM_O_APPEND
#define O_NONBLOCK  FERRUM_O_NONBLOCK
#define O_DIRECTORY FERRUM_O_DIRECTORY
#define O_NOFOLLOW  FERRUM_O_NOFOLLOW
#define O_CLOEXEC   FERRUM_O_CLOEXEC

int open(const char *path, int flags, ...);
int creat(const char *path, mode_t mode);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_FCNTL_H */
