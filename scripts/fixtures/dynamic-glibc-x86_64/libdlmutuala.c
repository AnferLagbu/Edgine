/* LC-2-b MUTUAL: 与 libdlmutualb.so 双向 DT_NEEDED 并互调符号。 */
extern int probe_mutual_b(int value);

int probe_mutual_a_base(void) {
    return 7;
}

int probe_mutual_a(int value) {
    return probe_mutual_b(value) + 1;
}