// LC-2-d: glibc 默认库路径、真实 libm/libz 与多级 NEEDED 链探针.
//
// 主程序无 RPATH/RUNPATH，只显式 NEEDED libc.so.6、libm.so.6、libz.so.1 与
// liblc2d_top.so；top -> mid -> leaf 的二级 NEEDED 也必须全部经 loader 默认
// 搜索路径解析。cache 只登记无关的 liblc2d_cache.so，故本腿成功同时证明
// 默认路径 fallback 与多级 NEEDED 递归解析（不依赖 cache 命中）.
//
// 成功打印三枚独立标记：
//   [COMPAT] GLIBC SEARCH LIBM_Z PASS
//   [COMPAT] GLIBC SEARCH MULTI_NEEDED PASS
//   [COMPAT] GLIBC SEARCH DEFAULT PASS
// 任一失败打印对应 FAIL 与 [SEARCH] FAIL 并退出 1.

#define _GNU_SOURCE
#include <stdio.h>

extern double cos(double);
extern double sqrt(double);
extern const char *zlibVersion(void);
extern unsigned long crc32(unsigned long crc, const unsigned char *buf,
                           unsigned int len);
extern int lc2d_top(void);

static int fail(const char *case_name) {
    printf("[COMPAT] GLIBC SEARCH %s FAIL\n", case_name);
    printf("[SEARCH] FAIL: %s\n", case_name);
    return 1;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);

    double c = cos(0.0);
    double s = sqrt(9.0);
    const char *ver = zlibVersion();
    unsigned long crc = crc32(0UL, (const unsigned char *)"123456789", 9U);
    printf("[SEARCH] libm cos=%g sqrt=%g zlib=%s crc=%08lx\n",
           c, s, ver ? ver : "(null)", crc);
    if (c != 1.0 || s != 3.0 || ver == NULL || ver[0] != '1'
        || crc != 0xCBF43926UL) {
        return fail("LIBM_Z");
    }
    printf("[COMPAT] GLIBC SEARCH LIBM_Z PASS\n");

    int top = lc2d_top();
    printf("[SEARCH] chain top=%d expected=121\n", top);
    if (top != 121) {
        return fail("MULTI_NEEDED");
    }
    printf("[COMPAT] GLIBC SEARCH MULTI_NEEDED PASS\n");

    printf("[COMPAT] GLIBC SEARCH DEFAULT PASS\n");
    return 0;
}