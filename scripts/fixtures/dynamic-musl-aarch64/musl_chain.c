/* LC-1-d: musl 多级 NEEDED 链探针。
 *
 * 主程序只直接依赖 libone.so（由 musl loader 在 /lib 解析），libone.so 再依赖
 * libtwo.so（默认由 /usr/lib 解析）。不带参数时期望默认库组合返回 101；
 * 带参数 `override`（由父进程注入 LD_LIBRARY_PATH=/opt/lc1d/override）时期望
 * 一级与二级都从覆盖目录装载，返回 202。任何中间组合 102/201 都会判失败。
 *
 * 成功只打印 "[COMPAT] MUSL CHAIN default|override PASS"；失败打印
 * "[COMPAT] MUSL CHAIN FAIL: <tag> got=<n> expected=<n>" 并非零退出。 */
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>

extern int chain_enter(void);

static void fail(const char *tag, int got, int expected) {
    printf("[COMPAT] MUSL CHAIN FAIL: %s got=%d expected=%d\n", tag, got,
           expected);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);

    int override = 0;
    if (argc > 1) {
        if (strcmp(argv[1], "override") == 0) {
            override = 1;
        } else {
            fail("argv", argc, 1);
            return 2;
        }
    }

    const char *mode = override ? "override" : "default";
    int expected = override ? 202 : 101;

    printf("[MUSL] CHAIN begin mode=%s\n", mode);
    int got = chain_enter();
    printf("[MUSL] CHAIN result mode=%s got=%d expected=%d\n", mode, got,
           expected);
    if (got != expected) {
        fail(mode, got, expected);
        return 1;
    }

    printf("[COMPAT] MUSL CHAIN %s PASS\n", mode);
    return 0;
}