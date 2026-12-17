/* LC-2-b CTOR_DTOR: 依赖 libdlctor_dep.so，在其构造完成后构造，析构顺序相反。 */
extern void dlprobe_append(char c);
extern int probe_dep_value;

static int ctor_ready;

void __attribute__((constructor)) probe_ctor_init(void) {
    if (probe_dep_value == 7) {
        ctor_ready = 1;
    }
    dlprobe_append('B');
}

void __attribute__((destructor)) probe_ctor_fini(void) {
    dlprobe_append('b');
}

int probe_ctor_sum(void) {
    return ctor_ready ? probe_dep_value * 10 + 3 : -1;
}