/* A libatomic.so.1 for the machines that have none, with the one function that Node's Linux
   builds take from it. The launcher puts it beside the Node it unpacked there.

   A compiler calls this function for a compare and exchange that it can't write as an
   instruction, which is any size at any address. Where *object holds the same bytes as
   *expected, it gets those of *desired. Otherwise *expected gets those of *object. The two
   memory orders can be left aside, because everything here has the strictest one. */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Under a name of its own in here, because the compiler knows the real one. */
bool compare_exchange(size_t size, void *object, void *expected, void *desired, int success,
                      int failure) __asm__("__atomic_compare_exchange");

/* With an instruction for it, as the program's other code reaches the same object by. */
#define DIRECT(type)                                                                          \
    case sizeof(type):                                                                        \
        return __atomic_compare_exchange_n((type *)object, (type *)expected,                  \
                                           *(type *)desired, false, __ATOMIC_SEQ_CST,         \
                                           __ATOMIC_SEQ_CST)

bool compare_exchange(size_t size, void *object, void *expected, void *desired, int success,
                      int failure) {
    /* One for every object, since hardly any program gets here. */
    static bool lock;

    if ((uintptr_t)object % (size ? size : 1) == 0) {
        switch (size) {
            DIRECT(uint8_t);
            DIRECT(uint16_t);
            DIRECT(uint32_t);
            DIRECT(uint64_t);
        }
    }

    /* `volatile` keeps the compiler from calling a memcmp or memcpy, which isn't there. */
    volatile unsigned char *at = object, *old = expected, *new = desired;
    bool same = true;
    while (__atomic_test_and_set(&lock, __ATOMIC_SEQ_CST)) {
    }
    for (size_t i = 0; i < size; i++) same &= at[i] == old[i];
    for (size_t i = 0; i < size; i++) {
        if (same)
            at[i] = new[i];
        else
            old[i] = at[i];
    }
    __atomic_clear(&lock, __ATOMIC_SEQ_CST);
    return same;
}
