/* FerrumOS SDK freestanding unistd.h (the part the native ABI implements). */
#ifndef FERRUM_UNISTD_H
#define FERRUM_UNISTD_H

#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
#include <ferrum/abi.h>
#include <fcntl.h>

#ifdef __cplusplus
extern "C" {
#endif

#define STDIN_FILENO  0
#define STDOUT_FILENO 1
#define STDERR_FILENO 2

#define SEEK_SET 0
#define SEEK_CUR 1
#define SEEK_END 2

ssize_t read(int fd, void *buf, size_t len);
ssize_t write(int fd, const void *buf, size_t len);
int close(int fd);
off_t lseek(int fd, off_t offset, int whence);
int dup2(int oldfd, int newfd);
int pipe(int fds[2]);
int isatty(int fd);
int unlink(const char *path);
int rmdir(const char *path);
int chmod(const char *path, mode_t mode);

int getpid(void);
int getppid(void);
unsigned sleep_ms(unsigned ms);
unsigned sleep(unsigned seconds);
int usleep(unsigned usec);
void _exit(int code) __attribute__((noreturn));

/* Native extensions (documented as such; not POSIX). */
long ferrum_write(int fd, const void *buf, size_t len);
long ferrum_read(int fd, void *buf, size_t len);
long ferrum_open_len(const void *path, size_t len, int flags);
long ferrum_stat_path(const void *path, size_t len, struct ferrum_fsstat *out);
long ferrum_stat_meta_path(const void *path, size_t len,
                           struct ferrum_fsmeta *out);
long ferrum_readdir_len(const void *path, size_t len, struct ferrum_dirent *out,
                        size_t max);
int ferrum_yield(void);
int spawn(const char *path);
int wait_pid(int pid);
int kill(int pid, int sig_or_code);
long uptime_ms(void);
long clock_gettime_ns(int clockid);
int getrandom(void *buf, size_t len);
int uname_text(char *buf, size_t len);
int stat_meta(const char *path, struct ferrum_fsmeta *out);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_UNISTD_H */
