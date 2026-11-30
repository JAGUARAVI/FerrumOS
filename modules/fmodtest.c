/* In-tree test module: a /dev/fmodtest character device.
 *
 * The read stream is generated from live module state (greeting, counters,
 * last write), so a guest probe can prove the module's code and data are
 * actually resident and that unload removes the device.  Build with the flags
 * documented in fmod.h.
 */
#include "fmod.h"

static const char fmod_info[] __attribute__((section(".modinfo"), used)) =
    "name=fmodtest\0"
    "version=0.1\0"
    "license=FerrumOS\0"
    "author=FerrumOS\0"
    "description=/dev/fmodtest loadable test character device\0"
    "vermagic=6.1.0-ferrum\0"
    "parm=greeting:string\0";

static char greeting[64] = "default";
static char last_write[64];
static unsigned long read_calls;
static unsigned long write_calls;
static unsigned long last_len;
static long device_id = -1;
static char out_buf[320];

static char *fmod_copy(char *dst, const char *src, unsigned long max)
{
    unsigned long i = 0;
    while (src[i] && i + 1 < max) {
        dst[i] = src[i];
        i++;
    }
    dst[i] = 0;
    return dst + i;
}

static char *fmod_put_u64(char *p, unsigned long v)
{
    char tmp[24];
    int n = 0;
    if (v == 0) {
        *p++ = '0';
        return p;
    }
    while (v && n < 24) {
        tmp[n++] = (char)('0' + (v % 10));
        v /= 10;
    }
    while (n > 0)
        *p++ = tmp[--n];
    return p;
}

static long fmod_open(unsigned long dev)
{
    (void)dev;
    FMOD_LOG("fmodtest: open\n");
    return 0;
}

static void fmod_release(unsigned long dev)
{
    (void)dev;
    FMOD_LOG("fmodtest: release\n");
}

static long fmod_read(unsigned long dev, void *buf, unsigned long len,
                      unsigned long off)
{
    (void)dev;
    char *p = out_buf;
    p = fmod_copy(p, "fmodtest: greeting=", 64);
    p = fmod_copy(p, greeting, 64);
    p = fmod_copy(p, " reads=", 16);
    p = fmod_put_u64(p, read_calls);
    p = fmod_copy(p, " writes=", 16);
    p = fmod_put_u64(p, write_calls);
    p = fmod_copy(p, " last=", 16);
    if (last_len != 0) {
        unsigned long i;
        for (i = 0; i < last_len && i < 63; i++)
            *p++ = last_write[i];
    }
    *p++ = '\n';
    *p = 0;
    read_calls++;

    unsigned long total = (unsigned long)(p - out_buf);
    if (off >= total)
        return 0;
    unsigned long n = total - off;
    if (n > len)
        n = len;
    unsigned long i;
    for (i = 0; i < n; i++)
        ((char *)buf)[i] = out_buf[off + i];
    return (long)n;
}

static long fmod_write(unsigned long dev, const void *buf, unsigned long len,
                       unsigned long off)
{
    (void)dev;
    (void)off;
    write_calls++;
    last_len = len;
    if (last_len > 63)
        last_len = 63;
    unsigned long i;
    for (i = 0; i < last_len; i++)
        last_write[i] = ((const char *)buf)[i];
    last_write[last_len] = 0;
    FMOD_LOG("fmodtest: write\n");
    return (long)len;
}

static const struct fmod_fops fmod_ops = {
    fmod_open,
    fmod_release,
    fmod_read,
    fmod_write,
};

int fmod_init(void)
{
    const char *g = fmod_param_get("greeting", 8);
    if (g) {
        unsigned long i = 0;
        while (g[i] && i + 1 < sizeof(greeting)) {
            greeting[i] = g[i];
            i++;
        }
        greeting[i] = 0;
    }
    device_id = fmod_chardev_register("fmodtest", 8, &fmod_ops);
    if (device_id < 0)
        return (int)device_id;
    FMOD_LOG("fmodtest: init ok\n");
    return 0;
}

void fmod_exit(void)
{
    if (device_id >= 0)
        (void)fmod_chardev_unregister(device_id);
    device_id = -1;
    FMOD_LOG("fmodtest: exit\n");
}
