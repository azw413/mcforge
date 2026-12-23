/* Tiny Android ARMv7 constructor-carrier fixture.
 * Rebuild with tools/build_armv7_initialiser_fixtures.py.
 */
static volatile unsigned int constructor_marker;

#ifndef OMIT_CONSTRUCTORS
__attribute__((constructor)) static void first_original_ctor(void) {
    constructor_marker |= 1u;
}

__attribute__((constructor)) static void second_original_ctor(void) {
    constructor_marker |= 2u;
}
#endif

__attribute__((noinline)) int initialiser_parity_add(int a, int b) {
    return (a + b) * 3;
}

unsigned int initialiser_constructor_marker(void) {
    return constructor_marker;
}
