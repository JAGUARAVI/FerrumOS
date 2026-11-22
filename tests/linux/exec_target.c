/* Static execve target for the FerrumOS process gate. */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(void)
{
    printf("EXEC-TARGET-OK pid=%d ppid=%d\n", (int)getpid(), (int)getppid());
    /* The cloexec-across-exec test leaves nothing at fd 3. */
    errno = 0;
    if (fcntl(3, F_GETFD) < 0 && errno == EBADF)
        printf("EXEC-CLOEXEC-OK\n");
    return 0;
}
