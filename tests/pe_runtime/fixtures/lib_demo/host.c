// Host for libgreet.dll. Loads the DLL at runtime (LoadLibrary +
// GetProcAddress) rather than through the import table, so that in
// `rebase` mode it can first reserve the DLL's preferred base address and
// force the loader to relocate it — exercising base relocations.
//
// Usage: host.exe [rebase] [mode]
//
//   (no mode)  double=42 offset=107
//   single     double=42
//   ctor       ctor_marker=1
//   table      table=42,63,441        greet_via_table(0..2, 21)
//   switch     switch=10,21,32,43,54,65,76,87,-1
//   baseaddr   baseaddr=100           greet_base_addr()
//   throw      eh=12,-1               greet_eh(3), greet_eh(-1)
//   walk       walk=1                 greet_walk(): stack walk finds its caller
//   tail       tail=26                greet_tail()
//
// With `rebase`, the first line is `rebased=1` if the DLL loaded away
// from its preferred base (the point of the mode) and `rebased=0` if not.
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <windows.h>

// Must match `--image-base` in build.sh.
#define GREET_PREFERRED_BASE ((void *)0x180000000ULL)

typedef int32_t (*fn1)(int32_t);
typedef int32_t (*fn2)(int32_t, int32_t);
typedef int32_t (*fn0)(void);

static HMODULE lib;

static FARPROC sym(const char *name) {
    FARPROC p = GetProcAddress(lib, name);
    if (!p) {
        printf("missing symbol %s\n", name);
        exit(2);
    }
    return p;
}

int main(int argc, char **argv) {
    int arg = 1;
    int rebase = 0;
    if (argc > arg && strcmp(argv[arg], "rebase") == 0) {
        rebase = 1;
        arg++;
    }
    const char *mode = argc > arg ? argv[arg] : "";

    if (rebase) {
        // Occupy the preferred base so the loader must place the DLL
        // elsewhere and apply its base relocations.
        void *hold = VirtualAlloc(GREET_PREFERRED_BASE, 0x100000, MEM_RESERVE, PAGE_NOACCESS);
        if (hold != GREET_PREFERRED_BASE) {
            printf("could not reserve preferred base\n");
            return 3;
        }
    }

    lib = LoadLibraryA("libgreet.dll");
    if (!lib) {
        printf("LoadLibrary failed: %lu\n", GetLastError());
        return 2;
    }
    if (rebase) {
        printf("rebased=%d\n", (void *)lib != GREET_PREFERRED_BASE);
    }

    if (strcmp(mode, "ctor") == 0) {
        printf("ctor_marker=%d\n", *(int32_t *)sym("greet_ctor_marker"));
    } else if (strcmp(mode, "table") == 0) {
        fn2 via = (fn2)sym("greet_via_table");
        printf("table=%d,%d,%d\n", via(0, 21), via(1, 21), via(2, 21));
    } else if (strcmp(mode, "switch") == 0) {
        fn1 sw = (fn1)sym("greet_switch");
        printf("switch=");
        for (int i = 0; i <= 8; i++) {
            printf(i ? ",%d" : "%d", sw(i));
        }
        printf("\n");
    } else if (strcmp(mode, "baseaddr") == 0) {
        printf("baseaddr=%d\n", ((fn0)sym("greet_base_addr"))());
    } else if (strcmp(mode, "tail") == 0) {
        printf("tail=%d\n", ((fn0)sym("greet_tail"))());
    } else if (strcmp(mode, "walk") == 0) {
        printf("walk=%d\n", ((fn0)sym("greet_walk"))());
    } else if (strcmp(mode, "throw") == 0) {
        fn1 eh = (fn1)sym("greet_eh");
        printf("eh=%d,%d\n", eh(3), eh(-1));
    } else if (strcmp(mode, "single") == 0) {
        printf("double=%d\n", ((fn1)sym("greet_double"))(21));
    } else {
        printf("double=%d offset=%d\n",
               ((fn1)sym("greet_double"))(21),
               ((fn1)sym("greet_offset"))(7));
    }
    return 0;
}
