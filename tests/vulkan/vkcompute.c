/*
 * FerrumOS Vulkan V1 probe: headless compute with exact byte verification.
 *
 * Creates an instance, picks the first physical device, creates a compute
 * device and queue, maps a 256-byte host-visible storage buffer, runs two
 * compute dispatches from checked-in SPIR-V modules and verifies the exact
 * u32 patterns on the host.
 *
 * Pattern A: 64 words, data[i] = i * 2654435761 + 0x12345678
 * Pattern B: 32 words, data[i] = i * 2654435761 + 0x9e3779b9
 * The tail (words 32..63) must still contain pattern A, proving that the
 * second dispatch only touched its 32 invocations.
 *
 * This is still lavapipe (CPU) under the Linux ABI.  It is not GPU Vulkan,
 * not Venus, not a window and not a performance claim.
 */
#define _GNU_SOURCE
#include <vulkan/vulkan.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>

#define COUNT 64u
#define BYTES (COUNT * 4u)
#define MULK 2654435761u
#define SEED_A 0x12345678u
#define SEED_B 0x9e3779b9u
#define WAIT_NS (30ull * 1000ull * 1000ull * 1000ull)

static const char *type_name(VkPhysicalDeviceType t) {
    switch (t) {
    case VK_PHYSICAL_DEVICE_TYPE_CPU: return "CPU";
    case VK_PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU: return "INTEGRATED_GPU";
    case VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU: return "DISCRETE_GPU";
    case VK_PHYSICAL_DEVICE_TYPE_VIRTUAL_GPU: return "VIRTUAL_GPU";
    default: return "OTHER";
    }
}

static void *slurp(const char *path, size_t *len) {
    FILE *f = fopen(path, "rb");
    if (!f) {
        printf("VK-COMPUTE-FAIL open %s: %s\n", path, strerror(errno));
        return NULL;
    }
    if (fseek(f, 0, SEEK_END) != 0) { fclose(f); return NULL; }
    long n = ftell(f);
    if (n <= 0 || fseek(f, 0, SEEK_SET) != 0) { fclose(f); return NULL; }
    void *p = malloc((size_t)n);
    if (!p) { fclose(f); return NULL; }
    if (fread(p, 1, (size_t)n, f) != (size_t)n) { free(p); fclose(f); return NULL; }
    fclose(f);
    *len = (size_t)n;
    return p;
}

#define FAIL(stage, res) do { \
    printf("VK-COMPUTE-FAIL %s result=%d\n", (stage), (int)(res)); \
    goto cleanup; \
} while (0)

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    setvbuf(stderr, NULL, _IONBF, 0);
    const char *icd = argc > 1 ? argv[1] : "/disk/vulkan/lvp_icd.json";
    const char *spv_a_path = argc > 2 ? argv[2] : "/disk/vulkan/compute_a.spv";
    const char *spv_b_path = argc > 3 ? argv[3] : "/disk/vulkan/compute_b.spv";

    if (setenv("VK_DRIVER_FILES", icd, 1) != 0 ||
        setenv("VK_ICD_FILENAMES", icd, 1) != 0) {
        printf("VK-COMPUTE-FAIL setenv\n");
        return 2;
    }

    VkInstance inst = VK_NULL_HANDLE;
    VkDevice dev = VK_NULL_HANDLE;
    VkBuffer buf = VK_NULL_HANDLE;
    VkDeviceMemory mem = VK_NULL_HANDLE;
    VkDescriptorSetLayout dsl = VK_NULL_HANDLE;
    VkPipelineLayout pl = VK_NULL_HANDLE;
    VkShaderModule mod_a = VK_NULL_HANDLE, mod_b = VK_NULL_HANDLE;
    VkPipeline pipe_a = VK_NULL_HANDLE, pipe_b = VK_NULL_HANDLE;
    VkDescriptorPool pool = VK_NULL_HANDLE;
    VkCommandPool cmd_pool = VK_NULL_HANDLE;
    void *map = NULL;
    void *spv_a = NULL, *spv_b = NULL;
    size_t spv_a_len = 0, spv_b_len = 0;
    int rc = 2;

    VkApplicationInfo app;
    memset(&app, 0, sizeof(app));
    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "ferrum-vkcompute";
    app.applicationVersion = 1;
    app.pEngineName = "ferrum-vkcompute";
    app.engineVersion = 1;
    app.apiVersion = VK_API_VERSION_1_0;

    VkInstanceCreateInfo ici;
    memset(&ici, 0, sizeof(ici));
    ici.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    ici.pApplicationInfo = &app;
    VkResult vr = vkCreateInstance(&ici, NULL, &inst);
    if (vr != VK_SUCCESS) FAIL("vkCreateInstance", vr);

    uint32_t ndev = 0;
    vr = vkEnumeratePhysicalDevices(inst, &ndev, NULL);
    if (vr != VK_SUCCESS || ndev == 0) FAIL("vkEnumeratePhysicalDevices", vr);
    VkPhysicalDevice pdevs[8];
    uint32_t want = ndev > 8 ? 8 : ndev;
    vr = vkEnumeratePhysicalDevices(inst, &want, pdevs);
    if (vr != VK_SUCCESS || want == 0) FAIL("vkEnumeratePhysicalDevices(2)", vr);
    VkPhysicalDevice pdev = pdevs[0];

    VkPhysicalDeviceProperties props;
    vkGetPhysicalDeviceProperties(pdev, &props);
    printf("VK-COMPUTE-DEVICE name=\"%s\" type=%s api=%u.%u.%u\n",
           props.deviceName, type_name(props.deviceType),
           VK_VERSION_MAJOR(props.apiVersion), VK_VERSION_MINOR(props.apiVersion),
           VK_VERSION_PATCH(props.apiVersion));

    uint32_t nqf = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(pdev, &nqf, NULL);
    if (nqf == 0) { printf("VK-COMPUTE-FAIL no queue families\n"); goto cleanup; }
    VkQueueFamilyProperties qf[8];
    if (nqf > 8) nqf = 8;
    vkGetPhysicalDeviceQueueFamilyProperties(pdev, &nqf, qf);
    uint32_t qfi = UINT32_MAX;
    for (uint32_t i = 0; i < nqf; i++) {
        if (qf[i].queueCount > 0 &&
            (qf[i].queueFlags & (VK_QUEUE_COMPUTE_BIT | VK_QUEUE_GRAPHICS_BIT))) {
            qfi = i;
            break;
        }
    }
    if (qfi == UINT32_MAX) { printf("VK-COMPUTE-FAIL no compute queue\n"); goto cleanup; }

    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci;
    memset(&qci, 0, sizeof(qci));
    qci.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
    qci.queueFamilyIndex = qfi;
    qci.queueCount = 1;
    qci.pQueuePriorities = &prio;

    VkDeviceCreateInfo dci;
    memset(&dci, 0, sizeof(dci));
    dci.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
    dci.queueCreateInfoCount = 1;
    dci.pQueueCreateInfos = &qci;
    vr = vkCreateDevice(pdev, &dci, NULL, &dev);
    if (vr != VK_SUCCESS) FAIL("vkCreateDevice", vr);
    VkQueue queue;
    vkGetDeviceQueue(dev, qfi, 0, &queue);

    VkBufferCreateInfo bci;
    memset(&bci, 0, sizeof(bci));
    bci.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
    bci.size = BYTES;
    bci.usage = VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
    bci.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
    vr = vkCreateBuffer(dev, &bci, NULL, &buf);
    if (vr != VK_SUCCESS) FAIL("vkCreateBuffer", vr);

    VkMemoryRequirements mr;
    vkGetBufferMemoryRequirements(dev, buf, &mr);
    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(pdev, &mp);
    uint32_t mti = UINT32_MAX;
    for (uint32_t i = 0; i < mp.memoryTypeCount; i++) {
        if ((mr.memoryTypeBits & (1u << i)) &&
            (mp.memoryTypes[i].propertyFlags &
             (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)) ==
            (VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT)) {
            mti = i;
            break;
        }
    }
    if (mti == UINT32_MAX) { printf("VK-COMPUTE-FAIL no host-coherent memory\n"); goto cleanup; }

    VkMemoryAllocateInfo mai;
    memset(&mai, 0, sizeof(mai));
    mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
    mai.allocationSize = mr.size;
    mai.memoryTypeIndex = mti;
    vr = vkAllocateMemory(dev, &mai, NULL, &mem);
    if (vr != VK_SUCCESS) FAIL("vkAllocateMemory", vr);
    vr = vkBindBufferMemory(dev, buf, mem, 0);
    if (vr != VK_SUCCESS) FAIL("vkBindBufferMemory", vr);
    vr = vkMapMemory(dev, mem, 0, BYTES, 0, &map);
    if (vr != VK_SUCCESS) FAIL("vkMapMemory", vr);
    memset(map, 0xAA, BYTES);
    vkUnmapMemory(dev, mem);
    map = NULL;

    VkDescriptorSetLayoutBinding bind;
    memset(&bind, 0, sizeof(bind));
    bind.binding = 0;
    bind.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
    bind.descriptorCount = 1;
    bind.stageFlags = VK_SHADER_STAGE_COMPUTE_BIT;

    VkDescriptorSetLayoutCreateInfo dslci;
    memset(&dslci, 0, sizeof(dslci));
    dslci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO;
    dslci.bindingCount = 1;
    dslci.pBindings = &bind;
    vr = vkCreateDescriptorSetLayout(dev, &dslci, NULL, &dsl);
    if (vr != VK_SUCCESS) FAIL("vkCreateDescriptorSetLayout", vr);

    VkPipelineLayoutCreateInfo plci;
    memset(&plci, 0, sizeof(plci));
    plci.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO;
    plci.setLayoutCount = 1;
    plci.pSetLayouts = &dsl;
    vr = vkCreatePipelineLayout(dev, &plci, NULL, &pl);
    if (vr != VK_SUCCESS) FAIL("vkCreatePipelineLayout", vr);

    spv_a = slurp(spv_a_path, &spv_a_len);
    spv_b = slurp(spv_b_path, &spv_b_len);
    if (!spv_a || !spv_b || spv_a_len == 0 || spv_b_len == 0) goto cleanup;
    if (spv_a_len % 4 || spv_b_len % 4) {
        printf("VK-COMPUTE-FAIL SPIR-V size not word aligned\n");
        goto cleanup;
    }

    VkShaderModuleCreateInfo smci;
    memset(&smci, 0, sizeof(smci));
    smci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
    smci.codeSize = spv_a_len;
    smci.pCode = (const uint32_t *)spv_a;
    vr = vkCreateShaderModule(dev, &smci, NULL, &mod_a);
    if (vr != VK_SUCCESS) FAIL("vkCreateShaderModule(A)", vr);
    smci.codeSize = spv_b_len;
    smci.pCode = (const uint32_t *)spv_b;
    vr = vkCreateShaderModule(dev, &smci, NULL, &mod_b);
    if (vr != VK_SUCCESS) FAIL("vkCreateShaderModule(B)", vr);

    VkComputePipelineCreateInfo cpci;
    memset(&cpci, 0, sizeof(cpci));
    cpci.sType = VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO;
    cpci.stage.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
    cpci.stage.stage = VK_SHADER_STAGE_COMPUTE_BIT;
    cpci.stage.pName = "main";
    cpci.layout = pl;
    cpci.stage.module = mod_a;
    vr = vkCreateComputePipelines(dev, VK_NULL_HANDLE, 1, &cpci, NULL, &pipe_a);
    if (vr != VK_SUCCESS) FAIL("vkCreateComputePipelines(A)", vr);
    cpci.stage.module = mod_b;
    vr = vkCreateComputePipelines(dev, VK_NULL_HANDLE, 1, &cpci, NULL, &pipe_b);
    if (vr != VK_SUCCESS) FAIL("vkCreateComputePipelines(B)", vr);

    VkDescriptorPoolSize psz;
    memset(&psz, 0, sizeof(psz));
    psz.type = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
    psz.descriptorCount = 1;
    VkDescriptorPoolCreateInfo dpci;
    memset(&dpci, 0, sizeof(dpci));
    dpci.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO;
    dpci.maxSets = 1;
    dpci.poolSizeCount = 1;
    dpci.pPoolSizes = &psz;
    vr = vkCreateDescriptorPool(dev, &dpci, NULL, &pool);
    if (vr != VK_SUCCESS) FAIL("vkCreateDescriptorPool", vr);

    VkDescriptorSetAllocateInfo dsai;
    memset(&dsai, 0, sizeof(dsai));
    dsai.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO;
    dsai.descriptorPool = pool;
    dsai.descriptorSetCount = 1;
    dsai.pSetLayouts = &dsl;
    VkDescriptorSet set;
    vr = vkAllocateDescriptorSets(dev, &dsai, &set);
    if (vr != VK_SUCCESS) FAIL("vkAllocateDescriptorSets", vr);

    VkDescriptorBufferInfo dbi;
    memset(&dbi, 0, sizeof(dbi));
    dbi.buffer = buf;
    dbi.offset = 0;
    dbi.range = BYTES;
    VkWriteDescriptorSet wds;
    memset(&wds, 0, sizeof(wds));
    wds.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
    wds.dstSet = set;
    wds.dstBinding = 0;
    wds.descriptorCount = 1;
    wds.descriptorType = VK_DESCRIPTOR_TYPE_STORAGE_BUFFER;
    wds.pBufferInfo = &dbi;
    vkUpdateDescriptorSets(dev, 1, &wds, 0, NULL);

    VkCommandPoolCreateInfo cpi;
    memset(&cpi, 0, sizeof(cpi));
    cpi.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
    cpi.queueFamilyIndex = qfi;
    vr = vkCreateCommandPool(dev, &cpi, NULL, &cmd_pool);
    if (vr != VK_SUCCESS) FAIL("vkCreateCommandPool", vr);

    VkCommandBufferAllocateInfo cbai;
    memset(&cbai, 0, sizeof(cbai));
    cbai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
    cbai.commandPool = cmd_pool;
    cbai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY;
    cbai.commandBufferCount = 2;
    VkCommandBuffer cbs[2];
    vr = vkAllocateCommandBuffers(dev, &cbai, cbs);
    if (vr != VK_SUCCESS) FAIL("vkAllocateCommandBuffers", vr);

    VkFenceCreateInfo fci;
    memset(&fci, 0, sizeof(fci));
    fci.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
    VkFence fence;
    vr = vkCreateFence(dev, &fci, NULL, &fence);
    if (vr != VK_SUCCESS) FAIL("vkCreateFence", vr);

    VkCommandBufferBeginInfo cbbi;
    memset(&cbbi, 0, sizeof(cbbi));
    cbbi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
    cbbi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;

    vr = vkBeginCommandBuffer(cbs[0], &cbbi);
    if (vr != VK_SUCCESS) FAIL("vkBeginCommandBuffer(A)", vr);
    vkCmdBindPipeline(cbs[0], VK_PIPELINE_BIND_POINT_COMPUTE, pipe_a);
    vkCmdBindDescriptorSets(cbs[0], VK_PIPELINE_BIND_POINT_COMPUTE, pl, 0, 1, &set, 0, NULL);
    vkCmdDispatch(cbs[0], COUNT, 1, 1);
    vr = vkEndCommandBuffer(cbs[0]);
    if (vr != VK_SUCCESS) FAIL("vkEndCommandBuffer(A)", vr);

    VkSubmitInfo si;
    memset(&si, 0, sizeof(si));
    si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    si.commandBufferCount = 1;
    si.pCommandBuffers = &cbs[0];
    vr = vkQueueSubmit(queue, 1, &si, fence);
    if (vr != VK_SUCCESS) FAIL("vkQueueSubmit(A)", vr);
    vr = vkWaitForFences(dev, 1, &fence, VK_TRUE, WAIT_NS);
    if (vr != VK_SUCCESS) FAIL("vkWaitForFences(A)", vr);

    vr = vkMapMemory(dev, mem, 0, BYTES, 0, &map);
    if (vr != VK_SUCCESS) FAIL("vkMapMemory(read A)", vr);
    uint32_t *data = (uint32_t *)map;
    int bad = 0;
    for (uint32_t i = 0; i < COUNT; i++) {
        uint32_t want = i * MULK + SEED_A;
        if (data[i] != want) {
            printf("VK-COMPUTE-MISMATCH pattern=A i=%u got=%08x want=%08x\n",
                   i, data[i], want);
            bad++;
        }
    }
    if (bad) { printf("VK-COMPUTE-FAIL pattern A (%d words)\n", bad); goto cleanup; }
    printf("VK-COMPUTE-OK pattern=A count=%u seed=%08x\n", COUNT, SEED_A);
    vkUnmapMemory(dev, mem); map = NULL;

    vr = vkResetFences(dev, 1, &fence);
    if (vr != VK_SUCCESS) FAIL("vkResetFences", vr);
    vr = vkBeginCommandBuffer(cbs[1], &cbbi);
    if (vr != VK_SUCCESS) FAIL("vkBeginCommandBuffer(B)", vr);
    vkCmdBindPipeline(cbs[1], VK_PIPELINE_BIND_POINT_COMPUTE, pipe_b);
    vkCmdBindDescriptorSets(cbs[1], VK_PIPELINE_BIND_POINT_COMPUTE, pl, 0, 1, &set, 0, NULL);
    /* Pattern B uses a 32-invocation workgroup (see spirv_compute.py
     * --local-size 32), so one group touches exactly words 0..31. */
    vkCmdDispatch(cbs[1], 1, 1, 1);
    vr = vkEndCommandBuffer(cbs[1]);
    if (vr != VK_SUCCESS) FAIL("vkEndCommandBuffer(B)", vr);
    si.pCommandBuffers = &cbs[1];
    vr = vkQueueSubmit(queue, 1, &si, fence);
    if (vr != VK_SUCCESS) FAIL("vkQueueSubmit(B)", vr);
    vr = vkWaitForFences(dev, 1, &fence, VK_TRUE, WAIT_NS);
    if (vr != VK_SUCCESS) FAIL("vkWaitForFences(B)", vr);

    vr = vkMapMemory(dev, mem, 0, BYTES, 0, &map);
    if (vr != VK_SUCCESS) FAIL("vkMapMemory(read B)", vr);
    data = (uint32_t *)map;
    bad = 0;
    for (uint32_t i = 0; i < COUNT / 2; i++) {
        uint32_t want = i * MULK + SEED_B;
        if (data[i] != want) {
            printf("VK-COMPUTE-MISMATCH pattern=B i=%u got=%08x want=%08x\n",
                   i, data[i], want);
            bad++;
        }
    }
    if (bad) { printf("VK-COMPUTE-FAIL pattern B (%d words)\n", bad); goto cleanup; }
    printf("VK-COMPUTE-OK pattern=B count=%u seed=%08x\n", COUNT / 2, SEED_B);

    bad = 0;
    for (uint32_t i = COUNT / 2; i < COUNT; i++) {
        uint32_t want = i * MULK + SEED_A;
        if (data[i] != want) bad++;
    }
    if (bad) { printf("VK-COMPUTE-FAIL tail changed (%d words)\n", bad); goto cleanup; }
    printf("VK-COMPUTE-TAIL-OK unchanged=%u\n", COUNT / 2);
    printf("VK-COMPUTE-PASS\n");
    rc = 0;

cleanup:
    if (dev != VK_NULL_HANDLE)
        vkDeviceWaitIdle(dev);
    if (map) vkUnmapMemory(dev, mem);
    if (dev != VK_NULL_HANDLE) {
        if (pipe_b) vkDestroyPipeline(dev, pipe_b, NULL);
        if (pipe_a) vkDestroyPipeline(dev, pipe_a, NULL);
        if (mod_b) vkDestroyShaderModule(dev, mod_b, NULL);
        if (mod_a) vkDestroyShaderModule(dev, mod_a, NULL);
        if (pool) vkDestroyDescriptorPool(dev, pool, NULL);
        if (pl) vkDestroyPipelineLayout(dev, pl, NULL);
        if (dsl) vkDestroyDescriptorSetLayout(dev, dsl, NULL);
        if (buf) vkDestroyBuffer(dev, buf, NULL);
        if (mem) vkFreeMemory(dev, mem, NULL);
        vkDestroyDevice(dev, NULL);
    }
    if (inst != VK_NULL_HANDLE) vkDestroyInstance(inst, NULL);
    free(spv_a);
    free(spv_b);
    return rc;
}
