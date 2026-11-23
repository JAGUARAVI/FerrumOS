/*
 * FerrumOS Vulkan V0 probe.
 *
 * Creates a Vulkan instance through the real Khronos loader, selects the
 * lavapipe (Mesa llvmpipe) ICD by absolute guest path, enumerates physical
 * devices and prints machine-checkable markers.
 *
 * This is a Linux-ABI guest program: it is dynamically linked against the
 * staged host loader and lavapipe closure.  It proves loader + ICD discovery
 * and device enumeration only.  It does not create a device, queue, swapchain
 * or render anything.
 *
 * Exit codes: 0 = at least one device, 2 = loader/instance failure,
 * 3 = no physical device.
 */
#define _GNU_SOURCE
#include <vulkan/vulkan.h>

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static const char *type_name(VkPhysicalDeviceType t) {
    switch (t) {
    case VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU: return "INTEGRATED_GPU";
    case VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU:   return "DISCRETE_GPU";
    case VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU:    return "VIRTUAL_GPU";
    case VK_PHYSICAL_DEVICE_TYPE_CPU:            return "CPU";
    default:                                     return "OTHER";
    }
}

int main(int argc, char **argv) {
    const char *icd = "/disk/vulkan/lvp_icd.json";
    if (argc > 1)
        icd = argv[1];

    /* The loader reads these at vkCreateInstance time.  Setting them here
     * keeps the gate independent of the guest shell's environment support
     * while still exercising the loader's real ICD discovery path. */
    if (setenv("VK_DRIVER_FILES", icd, 1) != 0 ||
        setenv("VK_ICD_FILENAMES", icd, 1) != 0) {
        printf("VK-PROBE-FAIL setenv failed\n");
        return 2;
    }

    uint32_t loader = 0;
    VkResult vr = vkEnumerateInstanceVersion(&loader);
    if (vr != VK_SUCCESS) {
        printf("VK-PROBE-FAIL vkEnumerateInstanceVersion=%d\n", (int)vr);
        return 2;
    }
    printf("VK-PROBE-LOADER %u.%u.%u\n", VK_VERSION_MAJOR(loader),
           VK_VERSION_MINOR(loader), VK_VERSION_PATCH(loader));

    VkApplicationInfo app;
    memset(&app, 0, sizeof(app));
    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "ferrum-vkprobe";
    app.applicationVersion = 1;
    app.pEngineName = "ferrum-vkprobe";
    app.engineVersion = 1;
    app.apiVersion = VK_API_VERSION_1_0;

    VkInstanceCreateInfo ci;
    memset(&ci, 0, sizeof(ci));
    ci.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    ci.pApplicationInfo = &app;

    VkInstance inst = VK_NULL_HANDLE;
    vr = vkCreateInstance(&ci, NULL, &inst);
    printf("VK-PROBE-INSTANCE result=%d\n", (int)vr);
    if (vr != VK_SUCCESS) {
        printf("VK-PROBE-FAIL vkCreateInstance=%d icd=%s\n", (int)vr, icd);
        return 2;
    }

    uint32_t count = 0;
    vr = vkEnumeratePhysicalDevices(inst, &count, NULL);
    printf("VK-PROBE-DEVICES count=%u result=%d\n", count, (int)vr);
    if (vr != VK_SUCCESS || count == 0) {
        vkDestroyInstance(inst, NULL);
        printf("VK-PROBE-FAIL no physical devices\n");
        return 3;
    }

    VkPhysicalDevice devs[8];
    uint32_t want = count > 8 ? 8 : count;
    vr = vkEnumeratePhysicalDevices(inst, &want, devs);
    if (vr != VK_SUCCESS || want == 0) {
        vkDestroyInstance(inst, NULL);
        printf("VK-PROBE-FAIL enumerate=%d\n", (int)vr);
        return 3;
    }

    char first_name[VK_MAX_PHYSICAL_DEVICE_NAME_SIZE];
    uint32_t first_api = 0;
    VkPhysicalDeviceType first_type = VK_PHYSICAL_DEVICE_TYPE_OTHER;

    for (uint32_t i = 0; i < want; i++) {
        VkPhysicalDeviceProperties p;
        vkGetPhysicalDeviceProperties(devs[i], &p);
        printf("VK-PROBE-DEV %u name=\"%s\" type=%s api=%u.%u.%u driver=%u\n",
               i, p.deviceName, type_name(p.deviceType),
               VK_VERSION_MAJOR(p.apiVersion), VK_VERSION_MINOR(p.apiVersion),
               VK_VERSION_PATCH(p.apiVersion), p.driverVersion);
        if (i == 0) {
            snprintf(first_name, sizeof(first_name), "%s", p.deviceName);
            first_api = p.apiVersion;
            first_type = p.deviceType;
        }
    }

    printf("VK-PROBE-OK devices=%u name=\"%s\" api=%u.%u.%u type=%s\n",
           want, first_name, VK_VERSION_MAJOR(first_api),
           VK_VERSION_MINOR(first_api), VK_VERSION_PATCH(first_api),
           type_name(first_type));

    vkDestroyInstance(inst, NULL);
    return 0;
}
