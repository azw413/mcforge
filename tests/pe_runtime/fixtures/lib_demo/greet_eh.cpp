// C++ exception crossing frames, for the unwind-data phase
// (PeAppendedSection.md, Phase 3). `greet_eh_middle` is the non-leaf
// function a test will move into the appended section: the exception
// thrown in `greet_eh_thrower` must unwind through it to the catch in
// `greet_eh`. If the moved copy has no exception-table entry, Windows
// (and Wine) can't unwind it and the process terminates.
#include <stdint.h>
#include <stdexcept>

extern "C" {

__attribute__((noinline)) int32_t greet_eh_thrower(int32_t n) {
    if (n < 0) {
        throw std::runtime_error("negative");
    }
    return n + 1;
}

__attribute__((noinline)) int32_t greet_eh_middle(int32_t n) {
    // Work on both sides of the call so this frame has real unwind data
    // (a stack frame and saved state), not a leaf.
    volatile int32_t scale = 3;
    int32_t r = greet_eh_thrower(n);
    return r * scale;
}

__declspec(dllexport) int32_t greet_eh(int32_t n) {
    try {
        return greet_eh_middle(n);
    } catch (const std::exception &) {
        return -1;
    }
}

}
