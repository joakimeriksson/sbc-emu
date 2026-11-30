/* Force-included by tests/gpu/orin/cuda-samples.sh when clang compiles a CUDA file. nvcc gives
 * host code the integer and floating-point min()/max() of CUDA's math_functions.hpp; clang's CUDA
 * headers declare them for the device only, so samples that call them on the host would not
 * compile. These are the host versions, with nvcc's mixed-signedness rules left out. */
#ifdef __CUDA__
#define SBC_MINMAX(T)                                                        \
    static inline __host__ T min(T a, T b) { return a < b ? a : b; }         \
    static inline __host__ T max(T a, T b) { return a > b ? a : b; }
SBC_MINMAX(int)
SBC_MINMAX(unsigned int)
SBC_MINMAX(long)
SBC_MINMAX(unsigned long)
SBC_MINMAX(long long)
SBC_MINMAX(unsigned long long)
SBC_MINMAX(float)
SBC_MINMAX(double)
#undef SBC_MINMAX
#endif
