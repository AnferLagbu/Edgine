// LC-2-d: 传统 DT_RPATH 探针。
//
// 默认运行与注入 LD_LIBRARY_PATH=/opt/lc2d/override 并传 "ldpath" 两种口径
// 都要求命中 /opt/lc2d/runpath 的 301 副本：DT_RPATH 先于 LD_LIBRARY_PATH
// 搜索（与 DT_RUNPATH 相反），证明 loader 区分两种 tag.
#define _GNU_SOURCE
#include <stdio.h>
#include <string.h>

extern int lc2d_route(void);

static int fail(const char *case_name, int got) {
    printf("[COMPAT] GLIBC SEARCH %s FAIL: got=%d\n", case_name, got);
    printf("[SEARCH] FAIL: %s\n", case_name);
    return 1;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    int ldpath_mode = (argc > 1 && strcmp(argv[1], "ldpath") == 0);
    const char *case_name =
        ldpath_mode ? "RPATH_PRECEDENCE" : "RPATH";
    int got = lc2d_route();
    printf("[SEARCH] rpath mode=%s got=%d expected=301\n", case_name, got);
    if (got != 301) {
        return fail(case_name, got);
    }
    printf("[COMPAT] GLIBC SEARCH %s PASS\n", case_name);
    return 0;
}