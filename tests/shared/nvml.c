// Daemon tests have no GPUs. The shared queue test opts into one simulated GPU.
#include <stdio.h>
#include <stdlib.h>

int nvmlInit_v2(void) { return 0; }
int nvmlShutdown(void) { return 0; }
int nvmlDeviceGetCount_v2(unsigned *count) {
    *count = getenv("TEST_NVML_STATE") ? 1 : 0;
    return 0;
}
int nvmlDeviceGetHandleByIndex_v2(unsigned i, void **device) {
    static int gpu;
    *device = &gpu;
    return i == 0 ? 0 : 2;
}
int nvmlDeviceGetUUID(void *device, char *uuid, unsigned length) {
    snprintf(uuid, length, "GPU-test");
    return 0;
}
int nvmlDeviceGetComputeRunningProcesses_v3(void *device, unsigned *count, void *processes) {
    const char *counter = getenv("TEST_NVML_CALLS");
    FILE *calls = counter ? fopen(counter, "a") : NULL;
    if (calls) {
        fputc('x', calls);
        fclose(calls);
    }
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
