/* Long-running static Linux child for the native kill/wait path. */
#include <unistd.h>

int main(void) {
    for (;;) sleep(1);
}
