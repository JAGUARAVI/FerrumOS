/* Host-independent xkbcommon probe for the FerrumOS GTK bring-up.
 * It answers one question: does xkb_context_new()/xkb_keymap parsing return
 * a usable object on the guest, and what does stat() say about XKB_CONFIG_ROOT?
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/mman.h>
#include <unistd.h>
#include <xkbcommon/xkbcommon.h>

int main(void)
{
    struct stat st;
    const char *root = "/disk/share/X11/xkb";
    const char *map_path = "/disk/share/xkb/us.xkb";
    struct xkb_context *ctx;
    struct xkb_keymap *map = NULL;
    char *buf = NULL;
    ssize_t n;
    int fd;

    printf("XKB-PROBE root=%s\n", root);
    setenv("XKB_CONFIG_ROOT", root, 1);
    setenv("XKB_CONFIG_EXTRA_PATH", root, 1);
    printf("XKB-PROBE env=%s\n", getenv("XKB_CONFIG_ROOT") ?: "(null)");
    if (stat(root, &st) == 0)
        printf("XKB-PROBE stat=ok mode=%o isdir=%d\n", st.st_mode & 07777,
               S_ISDIR(st.st_mode));
    else
        printf("XKB-PROBE stat=fail errno=%d %s\n", errno, strerror(errno));
    if (stat(map_path, &st) == 0)
        printf("XKB-PROBE map-stat=ok size=%ld\n", (long)st.st_size);
    else
        printf("XKB-PROBE map-stat=fail errno=%d %s\n", errno, strerror(errno));

    ctx = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
    printf("XKB-PROBE ctx=%p\n", (void *)ctx);
    if (!ctx) {
        printf("XKB-PROBE-CTX-FAIL\n");
        return 1;
    }
    printf("XKB-PROBE includes=%u\n", xkb_context_num_include_paths(ctx));

    fd = open(map_path, O_RDONLY);
    if (fd < 0) {
        printf("XKB-PROBE open-map-fail errno=%d\n", errno);
        return 2;
    }
    buf = malloc(1 << 20);
    n = read(fd, buf, 1 << 20);
    close(fd);
    if (n <= 0) {
        printf("XKB-PROBE read-map-fail n=%ld errno=%d\n", (long)n, errno);
        return 2;
    }
    printf("XKB-PROBE map-bytes=%ld\n", (long)n);
    map = xkb_keymap_new_from_string(ctx, buf, XKB_KEYMAP_FORMAT_TEXT_V1, 0);
    printf("XKB-PROBE keymap=%p\n", (void *)map);
    if (!map) {
        printf("XKB-PROBE-MAP-FAIL\n");
        return 3;
    }
    printf("XKB-PROBE-KEYMAP-OK min=%u max=%u\n",
           xkb_keymap_min_keycode(map), xkb_keymap_max_keycode(map));
    xkb_keymap_unref(map);

    {
        struct xkb_rule_names names = {
            .rules = "evdev", .model = "pc105", .layout = "us",
            .variant = "", .options = "",
        };
        map = xkb_keymap_new_from_names(ctx, &names, 0);
        printf("XKB-PROBE names-keymap=%p\n", (void *)map);
        if (map) { xkb_keymap_unref(map); }
        else printf("XKB-PROBE-NAMES-FAIL\n");
    }

    /* Reproduce GTK's exact path: mmap the keymap fd MAP_SHARED and parse a
     * null-terminated XKB string from the mapping. */
    fd = open(map_path, O_RDONLY);
    if (fd < 0) {
        printf("XKB-PROBE mmap-open-fail errno=%d\n", errno);
        return 4;
    }
    {
        void *m = mmap(NULL, (size_t)n, PROT_READ, MAP_SHARED, fd, 0);
        if (m == MAP_FAILED) {
            printf("XKB-PROBE mmap-fail errno=%d %s\n", errno, strerror(errno));
            close(fd);
            return 4;
        }
        printf("XKB-PROBE mmap=%p first=%02x last=%02x\n",
               m, ((unsigned char *)m)[0], ((unsigned char *)m)[n - 1]);
        map = xkb_keymap_new_from_string(ctx, (const char *)m,
                                         XKB_KEYMAP_FORMAT_TEXT_V1, 0);
        printf("XKB-PROBE mmap-keymap=%p\n", (void *)map);
        if (map) {
            struct xkb_keymap *r = xkb_keymap_ref(map);
            printf("XKB-PROBE mmap-ref=%p\n", (void *)r);
            xkb_keymap_unref(r);
            xkb_keymap_unref(map);
        }
        munmap(m, (size_t)n);
        close(fd);
        if (!map) {
            printf("XKB-PROBE-MMAP-MAP-FAIL\n");
            return 5;
        }
    }
    xkb_context_unref(ctx);
    printf("XKB-PROBE-OK\n");
    return 0;
}
