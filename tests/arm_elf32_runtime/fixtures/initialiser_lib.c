#include <stddef.h>

static unsigned int sequence[8];
static unsigned int sequence_len;

static void record(unsigned int event) {
    if (sequence_len < sizeof(sequence) / sizeof(sequence[0])) {
        sequence[sequence_len++] = event;
    }
}

__attribute__((constructor)) static void first_original_ctor(void) {
    record(1);
}

__attribute__((constructor)) static void second_original_ctor(void) {
    record(2);
}

__attribute__((noinline, target("arm"))) void mark_injected_arm(void) {
    record(4);
}

__attribute__((noinline, target("thumb"))) void mark_injected_thumb(void) {
    record(4);
}

unsigned int initialiser_sequence_len(void) {
    return sequence_len;
}

unsigned int initialiser_sequence_at(unsigned int index) {
    return index < sequence_len ? sequence[index] : 0;
}

__attribute__((noinline)) int initialiser_parity_add(int a, int b) {
    return (a + b) * 3;
}
