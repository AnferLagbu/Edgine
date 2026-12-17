/* LC-2-d: 默认路径 NEEDED 链中间节点，依赖 liblc2d_leaf.so. */
extern int lc2d_leaf(void);

int lc2d_mid(void) {
    return 20 + lc2d_leaf();
}