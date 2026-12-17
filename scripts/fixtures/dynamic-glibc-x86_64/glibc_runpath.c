// LC-2-d: DT_RUNPATH 与 LD_LIBRARY_PATH 优先级探针.
//
// 无环境变量运行（argv[1] 为空或 "runpath"）：liblc2d_route.so 必须命中
// /opt/lc2d/runpath 的 301 副本而不是默认路径的 201 副本。
// 父进程注入 LD_LIBRARY_PATH=/opt/lc2d/override 并传 "ldpath" 时必须命中
// 401 副本（RUNPATH 场景下 LD_LIBRARY_PATH 优先于 DT_RUNPATH）。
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
    const char *case_name = ldpath_mode ? "LD_LIBRARY_PATH" : "RUNPATH";
    int expected = ldpath_mode ? 401 : 301;
    int got = lc2d_route();
    printf("[SEARCH] runpath mode=%s got=%d expected=%d\n", case_name, got,
           expected);
    if (got != expected) {
        return fail(case_name, got);
    }
    printf("[COMPAT] GLIBC SEARCH %s PASS\n", case_name);
    return 0;
}