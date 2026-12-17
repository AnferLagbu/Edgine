/* LC-1-d: musl 多级 NEEDED 链的末端库（/usr/lib/libtwo.so 或被覆盖副本）。
 *
 * 调用 libc strlen 以保留真实的 libc NEEDED；返回值由编译期宏区分默认库与
 * LD_LIBRARY_PATH 覆盖副本，便于主程序精确判别实际装载的是哪一份。
 * 成功只返回 CHAIN_TWO；失败返回 CHAIN_TWO + 1000。 */
#include <string.h>

#ifndef CHAIN_TWO
#define CHAIN_TWO 100
#endif

int chain_leaf(void) {
    return CHAIN_TWO + (strlen("edgine") == 6 ? 0 : 1000);
}