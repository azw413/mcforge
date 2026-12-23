#include <dlfcn.h>
#include <stdio.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: %s LIBRARY\n", argv[0]);
        return 2;
    }
    void *library = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (library == NULL) {
        fprintf(stderr, "dlopen: %s\n", dlerror());
        return 3;
    }

    unsigned int (*sequence_len)(void) =
        (unsigned int (*)(void))dlsym(library, "initialiser_sequence_len");
    unsigned int (*sequence_at)(unsigned int) =
        (unsigned int (*)(unsigned int))dlsym(library, "initialiser_sequence_at");
    int (*parity_add)(int, int) =
        (int (*)(int, int))dlsym(library, "initialiser_parity_add");
    if (sequence_len == NULL || sequence_at == NULL || parity_add == NULL) {
        fprintf(stderr, "dlsym: %s\n", dlerror());
        return 4;
    }
    if (parity_add(7, 5) != 36) {
        fprintf(stderr, "parity_add returned the wrong result\n");
        return 5;
    }

    unsigned int count = sequence_len();
    printf("%u", count);
    for (unsigned int index = 0; index < count; ++index) {
        printf(" %u", sequence_at(index));
    }
    printf("\n");
    return 0;
}
