/* Failure-path module: registers a device, then returns -ENOMEM from init.
 * The loader must unregister the device and free the image; the probe checks
 * that no /dev node, /proc/modules row or /sys/module entry survives. */
#include "fmod.h"

static const char fmod_fail_info[] __attribute__((section(".modinfo"), used)) =
    "name=fmodfail\0"
    "version=0.1\0"
    "license=FerrumOS\0"
    "vermagic=6.1.0-ferrum\0";

static const struct fmod_fops fmod_fail_ops = {0, 0, 0, 0};

int fmod_init(void)
{
    long id = fmod_chardev_register("fmodfail", 8, &fmod_fail_ops);
    if (id < 0)
        return (int)id;
    FMOD_LOG("fmodfail: init failing after registration\n");
    return -12; /* ENOMEM */
}

void fmod_exit(void)
{
    FMOD_LOG("fmodfail: exit should not run on failed init\n");
}
