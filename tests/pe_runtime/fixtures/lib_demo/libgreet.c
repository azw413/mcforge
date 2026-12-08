// PE (x64 Windows) variant of the runtime fixture's libgreet.
// Same observable API as the ELF and Mach-O fixtures so tests can share
// expected output, plus PE-specific cases (see PeAppendedSection.md):
//
//   greet_double(n)      = n * 2
//   greet_offset(n)      = n + greet_base          (greet_base mutable)
//   greet_ctor_marker    |= 0x1 in DllMain on process attach
//   greet_table[]        function pointers in .data: each slot is an
//                        absolute address, so it carries a base
//                        relocation the loader applies on rebase
//   greet_via_table(i,n) calls through greet_table
//   greet_switch(n)      dense switch: compiles to a jump table
//   greet_base_addr()    materialises &greet_base as a 64-bit immediate
//                        (movabs), which puts a base relocation inside
//                        .text — the case where an in-place code edit
//                        collides with a loader fix-up
//   greet_tail()         greet_tail_owner() * 10 + greet_tail_user() = 26.
//                        greet_tail_user jumps into the *middle* of
//                        greet_tail_owner (a shared tail), so the owner's
//                        body can be moved but not scrubbed.
//   greet_walk()         1 if a stack walk from greet_walk_leaf, through
//                        greet_walk_middle (a function a test moves), finds
//                        greet_walk's frame exactly where it belongs. The walk unwinds each frame by
//                        its exception-table entry, so it fails
//                        deterministically if a moved non-leaf function has
//                        none.
//
// The C++ exception case lives in greet_eh.cpp.
#include <stdint.h>
#include <windows.h>

#define EXPORT __declspec(dllexport)

EXPORT int32_t greet_base = 100;
EXPORT int32_t greet_ctor_marker = 0;

EXPORT int32_t greet_double(int32_t n) {
    return n * 2;
}

EXPORT int32_t greet_offset(int32_t n) {
    return n + greet_base;
}

static int32_t triple(int32_t n) { return n * 3; }
static int32_t square(int32_t n) { return n * n; }

typedef int32_t (*greet_fn)(int32_t);
EXPORT greet_fn greet_table[3] = { greet_double, triple, square };

EXPORT int32_t greet_via_table(int32_t index, int32_t n) {
    return greet_table[index](n);
}

EXPORT int32_t greet_switch(int32_t n) {
    switch (n) {
    case 0: return 10;
    case 1: return 21;
    case 2: return 32;
    case 3: return 43;
    case 4: return 54;
    case 5: return 65;
    case 6: return 76;
    case 7: return 87;
    default: return -1;
    }
}

// `movabs` of a data address: the linker emits an IMAGE_REL_BASED_DIR64
// base relocation covering the immediate, inside .text.
EXPORT int32_t greet_base_addr(void) {
    int32_t *p;
    __asm__ volatile ("movabsq $greet_base, %0" : "=r"(p));
    return *p;
}

// Hand-written so the interior jump is guaranteed. The SEH directives give
// both functions exception-table entries (and so a known extent).
__asm__(
    ".text\n"
    ".globl greet_tail_owner\n"
    ".def greet_tail_owner; .scl 2; .type 32; .endef\n"
    ".seh_proc greet_tail_owner\n"
    "greet_tail_owner:\n"
    ".seh_endprologue\n"
    "    movl $1, %eax\n"
    "greet_tail_shared:\n"
    "    addl $1, %eax\n"
    "    ret\n"
    ".seh_endproc\n"
    ".globl greet_tail_user\n"
    ".def greet_tail_user; .scl 2; .type 32; .endef\n"
    ".seh_proc greet_tail_user\n"
    "greet_tail_user:\n"
    ".seh_endprologue\n"
    "    movl $5, %eax\n"
    "    jmp greet_tail_shared\n"
    ".seh_endproc\n");
int32_t greet_tail_owner(void);
int32_t greet_tail_user(void);

EXPORT int32_t greet_tail(void) {
    return greet_tail_owner() * 10 + greet_tail_user();
}

__attribute__((noinline)) EXPORT int32_t greet_walk(void);

__attribute__((noinline)) int32_t greet_walk_leaf(void) {
    // A correct walk is: [0] in greet_walk_leaf, [1] in greet_walk_middle
    // (wherever it lives), [2] in greet_walk. Require that exact frame: an
    // unwinder that mis-steps through [1] can resynchronise from stale stack
    // contents and still list greet_walk's return address later, out of
    // order.
    void *frames[8];
    USHORT count = RtlCaptureStackBackTrace(0, 8, frames, NULL);
    char *walk = (char *)greet_walk; // its return address is within 64 bytes
    return count > 2 && (char *)frames[2] > walk && (char *)frames[2] < walk + 64;
}

__attribute__((noinline)) int32_t greet_walk_middle(void) {
    // A real stack frame (locals), so unwinding it needs its unwind info.
    volatile int32_t pad[8];
    pad[0] = 1;
    int32_t found = greet_walk_leaf();
    return found * pad[0];
}

__attribute__((noinline)) EXPORT int32_t greet_walk(void) {
    return greet_walk_middle();
}

BOOL WINAPI DllMain(HINSTANCE instance, DWORD reason, LPVOID reserved) {
    (void)instance;
    (void)reserved;
    if (reason == DLL_PROCESS_ATTACH) {
        greet_ctor_marker |= 0x1;
    }
    return TRUE;
}
