// LC-2-d: 仅命中 /etc/ld.so.cache 的库探针.
//
// liblc2d_cache.so 只存在于 /opt/lc2d/cachelib 并登记在 ld.so.cache 中；
// 不在默认库路径、无 RPATH/RUNPATH、无 LD_LIBRARY_PATH。正常启动成功返回
// 501 即证明 cache 命中；父进程还会用 loader --inhibit-cache 跑负控制.
#define _GNU_SOURCE
#include <stdio.h>

extern int lc2d_cache_value(void);

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    int got = lc2d_cache_value();
    printf("[SEARCH] cache got=%d expected=501\n", got);
    if (got != 501) {
        printf("[COMPAT] GLIBC SEARCH CACHE FAIL: got=%d\n", got);
        printf("[SEARCH] FAIL: CACHE\n");
        return 1;
    }
    printf("[COMPAT] GLIBC SEARCH CACHE PASS\n");
    return 0;
}