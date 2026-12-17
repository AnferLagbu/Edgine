/* LC-2-d: 默认路径 NEEDED 链顶层，依赖 liblc2d_mid.so；期望总值为 121. */
extern int lc2d_mid(void);

int lc2d_top(void) {
    return 100 + lc2d_mid();
}