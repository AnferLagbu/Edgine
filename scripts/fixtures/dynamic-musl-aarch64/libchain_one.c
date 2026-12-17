/* LC-1-d: musl 多级 NEEDED 链的一级库（/lib/libone.so 或被覆盖副本）。
 *
 * 对 libtwo.so 的 chain_leaf 形成第二级 NEEDED；返回 CHAIN_ONE + chain_leaf()，
 * 使默认组合与 LD_LIBRARY_PATH 双层覆盖组合得到不同且可区分的总结果。 */
#ifndef CHAIN_ONE
#define CHAIN_ONE 1
#endif

extern int chain_leaf(void);

int chain_enter(void) {
    return CHAIN_ONE + chain_leaf();
}