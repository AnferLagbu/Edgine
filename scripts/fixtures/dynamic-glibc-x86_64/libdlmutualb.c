/* LC-2-b MUTUAL: 与 libdlmutuala.so 双向 DT_NEEDED 并互调符号。 */
extern int probe_mutual_a_base(void);

int probe_mutual_b(int value) {
    return value + probe_mutual_a_base();
}