// A CUDA program that keeps its context while the GPU sits idle: a kernel, a pause long enough for
// Linux to runtime-suspend the GPU (nvgpu's autosuspend delay is about 5 s), the same kernel again
// and a copy. Built by tests/gpu/orin/cuda-samples.sh, run by tests/gpu/run-orin-samples.sh.
//   idle [SECONDS]   (default 8)
#include <cstdio>
#include <cstdlib>
#include <unistd.h>
#include <cuda_runtime.h>

__global__ void add(int *v, int n, int k) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) v[i] += k + i;
}

static bool check(cudaError_t e, const char *what) {
    if (e != cudaSuccess) {
        printf("%s: %s\n", what, cudaGetErrorString(e));
        return false;
    }
    return true;
}

int main(int argc, char **argv) {
    int pause = argc > 1 ? atoi(argv[1]) : 8;
    const int n = 4096;
    int *d = nullptr, h[n];
    if (!check(cudaMalloc(&d, n * sizeof(int)), "cudaMalloc") || !check(cudaMemset(d, 0, n * sizeof(int)), "cudaMemset"))
        return 1;
    for (int round = 0; round < 3; round++) {
        add<<<n / 256, 256>>>(d, n, round + 1);
        if (!check(cudaDeviceSynchronize(), "kernel"))
            return 1;
        printf("round %d done, idle for %d s\n", round, pause);
        fflush(stdout);
        if (round < 2)
            sleep(pause);
    }
    if (!check(cudaMemcpy(h, d, sizeof h, cudaMemcpyDeviceToHost), "cudaMemcpy"))
        return 1;
    for (int i = 0; i < n; i++) {
        if (h[i] != 6 + 3 * i) {
            printf("element %d: %d, want %d\nTest FAILED\n", i, h[i], 6 + 3 * i);
            return 1;
        }
    }
    printf("Test PASSED\n");
    return 0;
}
