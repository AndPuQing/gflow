// Tests opt into one simulated GPU or an eight-GPU, two-node topology.
#include <stdio.h>
#include <stdlib.h>

static unsigned devices[8];
static void record_call(const char *counter, char kind) {
    FILE *calls = counter ? fopen(counter, "a") : NULL;
    if (calls) {
        fputc(kind, calls);
        fclose(calls);
    }
}

int nvmlInit_v2(void) { return 0; }
int nvmlShutdown(void) { return 0; }
int nvmlDeviceGetCount_v2(unsigned *count) {
    *count = getenv("TEST_NVML_TOPOLOGY") ? 8 : (getenv("TEST_NVML_STATE") ? 1 : 0);
    return 0;
}
int nvmlDeviceGetHandleByIndex_v2(unsigned i, void **device) {
    unsigned count;
    nvmlDeviceGetCount_v2(&count);
    if (i >= count) return 2;
    devices[i] = i;
    *device = &devices[i];
    return 0;
}
int nvmlDeviceGetUUID(void *device, char *uuid, unsigned length) {
    if (getenv("TEST_NVML_TOPOLOGY"))
        snprintf(uuid, length, "GPU-test-%u", *(unsigned *)device);
    else
        snprintf(uuid, length, "GPU-test");
    return 0;
}
int nvmlDeviceGetP2PStatus(void *a, void *b, unsigned capability, unsigned *status) {
    if (capability != 2) return 2; // NVML_P2P_CAPS_INDEX_NVLINK
    record_call(getenv("TEST_NVML_TOPOLOGY"), 'n');
    unsigned i = *(unsigned *)a, j = *(unsigned *)b;
    if (i == 0) return 3; // Missing P2P support still allows PCIe discovery.
    *status = ((i == 2 && j == 6) || (i == 6 && j == 2)) ? 0 : 5;
    return 0;
}
int nvmlDeviceGetTopologyCommonAncestor(void *a, void *b, unsigned *level) {
    record_call(getenv("TEST_NVML_TOPOLOGY"), 'p');
    unsigned i = *(unsigned *)a, j = *(unsigned *)b;
    if (i == 0 && j == 1) return 3; // One unknown path must not disable placement.
    // Even indices share one NUMA node, odd indices share another.
    *level = (i % 2 == j % 2) ? 40 : 50;
    if ((i == 0 && j == 4) || (i == 4 && j == 0)) *level = 10; // single switch
    return 0;
}
int nvmlDeviceGetComputeRunningProcesses_v3(void *device, unsigned *count, void *processes) {
    record_call(getenv("TEST_NVML_CALLS"), 'x');
    const char *path = getenv("TEST_NVML_STATE");
    FILE *file = path ? fopen(path, "r") : NULL;
    int state = file ? fgetc(file) : 'i';
    if (file) fclose(file);
    if (state == 'e') return 4; // permission denied
    if (state != 'b') {
        *count = 0;
        return 0;
    }
    *count = 1;
    if (!processes) return 7; // insufficient size
    *(unsigned *)processes = 12345;
    return 0;
}
