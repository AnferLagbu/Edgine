// D7 L1 + LC-2-b: 上游 glibc loader 的共享对象 dlopen 广度探针.
//
// 基础腿（D7 L1）:
//   1. dlopen("/lib64/libdlprobe.so", RTLD_NOW|RTLD_LOCAL) 返回句柄;
//   2. dlsym 解析 probe_add/probe_get, 首次调用得到 12;
//   3. dlclose 真正卸载后重新 dlopen, 全局 probe_counter 重新初始化为 5;
//   4. dlsym 失败路径返回 NULL, 不误报成功.
//
// LC-2-b 五个独立场景, 每个打印 "[COMPAT] GLIBC DLOPEN <case> PASS":
//   GLOBAL       RTLD_GLOBAL 符号提升: 未加载 provider 时 consumer 失败,
//                加载后 consumer 可解析; RTLD_DEFAULT 也能查到提升符号.
//   CTOR_DTOR    构造/析构顺序: 依赖先构造 (A) 后被依赖者 (B), dlclose 时
//                反向析构 (b) 后 (a); 日志由主程序导出的 dlprobe_append 收集.
//   TLS_UNLOAD   共享对象 __thread 初值 10 -> 加 5 得 15 -> dlclose ->
//                重新 dlopen 后回到 10, 证明模块 TLS 被卸载并重新初始化.
//   MISSING_DEP  装载 DT_NEEDED=libdlmissingdep.so.1 的对象时返回 NULL,
//                dlerror 指明缺失依赖, 进程继续运行.
//   MUTUAL       两个共享对象通过 DT_NEEDED 互相引用并互调符号,
//                dlopen 其中任一个可完成闭环装载与重定位.
//
// 任一场景失败打印 "[COMPAT] GLIBC DLOPEN <case> FAIL" 与 "[DLOPEN] FAIL" 并退出 1;
// 全部通过打印 "[DLOPEN] PASS".

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>

typedef int (*add_fn)(int);
typedef int (*get_fn)(void);
typedef int (*cadd_fn)(int);

/* 新共享对象放 loader 默认搜索路径：x86_64 是 /lib64，aarch64 是 /lib；
 * 它们彼此之间的 DT_NEEDED 依赖也依赖这条默认搜索路径，不能像基础腿
 * libdlprobe.so 那样两边共用绝对路径 /lib64。 */
#if defined(__aarch64__)
#define LC2B_LIB_DIR "/lib"
#else
#define LC2B_LIB_DIR "/lib64"
#endif

#define CTOR_LOG_CAP 32
char dlprobe_ctor_log[CTOR_LOG_CAP];
int dlprobe_ctor_log_len;

void dlprobe_append(char c) {
    if (dlprobe_ctor_log_len >= 0 && dlprobe_ctor_log_len < CTOR_LOG_CAP) {
        dlprobe_ctor_log[dlprobe_ctor_log_len] = c;
        dlprobe_ctor_log_len += 1;
    }
}

static int fail_case(const char *name) {
    printf("[COMPAT] GLIBC DLOPEN %s FAIL\n", name);
    printf("[DLOPEN] FAIL: %s\n", name);
    return 1;
}

static void *open_probe(void) {
    errno = 0;
    void *h = dlopen("/lib64/libdlprobe.so", RTLD_NOW | RTLD_LOCAL);
    if (h == NULL) {
        printf("[DLOPEN] FAIL: dlopen errno=%d dlerror=%s\n", errno, dlerror());
        return NULL;
    }
    return h;
}

static int run_base_case(void) {
    void *h = open_probe();
    if (h == NULL) return 1;

    add_fn add = (add_fn)dlsym(h, "probe_add");
    get_fn get = (get_fn)dlsym(h, "probe_get");
    if (add == NULL || get == NULL) {
        printf("[DLOPEN] FAIL: dlsym add=%p get=%p dlerror=%s\n",
               (void *)add, (void *)get, dlerror());
        return 1;
    }

    int first = add(7);
    int value = get();
    printf("[DLOPEN] first=%d value=%d\n", first, value);
    if (first != 12 || value != 12) {
        printf("[DLOPEN] FAIL: unexpected first/value\n");
        return 1;
    }

    void *missing = dlsym(h, "probe_missing_symbol");
    if (missing != NULL) {
        printf("[DLOPEN] FAIL: missing symbol resolved\n");
        return 1;
    }

    errno = 0;
    int close_rc = dlclose(h);
    if (close_rc != 0) {
        printf("[DLOPEN] FAIL: dlclose rc=%d errno=%d dlerror=%s\n",
               close_rc, errno, dlerror());
        return 1;
    }

    h = open_probe();
    if (h == NULL) return 1;
    add = (add_fn)dlsym(h, "probe_add");
    get = (get_fn)dlsym(h, "probe_get");
    if (add == NULL || get == NULL) {
        printf("[DLOPEN] FAIL: reload dlsym failed\n");
        return 1;
    }
    value = get();
    if (value != 5) {
        printf("[DLOPEN] FAIL: unload did not reset counter value=%d\n", value);
        return 1;
    }
    if (dlclose(h) != 0) {
        printf("[DLOPEN] FAIL: second dlclose\n");
        return 1;
    }
    return 0;
}

static int run_global_case(void) {
    const char *name = "GLOBAL";
    dlerror();
    void *h_bad = dlopen(LC2B_LIB_DIR "/libdlconsumer.so", RTLD_NOW | RTLD_LOCAL);
    if (h_bad != NULL) {
        dlclose(h_bad);
        printf("[DLOPEN] GLOBAL FAIL: consumer loaded without provider\n");
        return fail_case(name);
    }
    const char *missing_err = dlerror();
    if (missing_err == NULL) {
        printf("[DLOPEN] GLOBAL FAIL: failed dlopen without dlerror\n");
        return fail_case(name);
    }

    void *h_global = dlopen(LC2B_LIB_DIR "/libdlglobal.so", RTLD_NOW | RTLD_GLOBAL);
    if (h_global == NULL) {
        printf("[DLOPEN] GLOBAL FAIL: provider dlopen dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    void *h_consumer = dlopen(LC2B_LIB_DIR "/libdlconsumer.so", RTLD_NOW | RTLD_LOCAL);
    if (h_consumer == NULL) {
        printf("[DLOPEN] GLOBAL FAIL: consumer dlopen dlerror=%s\n", dlerror());
        dlclose(h_global);
        return fail_case(name);
    }

    get_fn consumer = (get_fn)dlsym(h_consumer, "probe_consumer_value");
    get_fn global = (get_fn)dlsym(RTLD_DEFAULT, "probe_global_value");
    if (consumer == NULL || global == NULL) {
        printf("[DLOPEN] GLOBAL FAIL: dlsym consumer=%p global=%p dlerror=%s\n",
               (void *)consumer, (void *)global, dlerror());
        dlclose(h_consumer);
        dlclose(h_global);
        return fail_case(name);
    }
    int consumer_value = consumer();
    int global_value = global();
    dlclose(h_consumer);
    dlclose(h_global);
    if (consumer_value != 42 || global_value != 41) {
        printf("[DLOPEN] GLOBAL FAIL: consumer=%d global=%d\n",
               consumer_value, global_value);
        return fail_case(name);
    }

    printf("[COMPAT] GLIBC DLOPEN GLOBAL PASS\n");
    return 0;
}

static int run_ctor_dtor_case(void) {
    const char *name = "CTOR_DTOR";
    dlprobe_ctor_log_len = 0;
    void *h = dlopen(LC2B_LIB_DIR "/libdlctor.so", RTLD_NOW | RTLD_LOCAL);
    if (h == NULL) {
        printf("[DLOPEN] CTOR_DTOR FAIL: dlopen dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    if (dlprobe_ctor_log_len != 2
        || dlprobe_ctor_log[0] != 'A' || dlprobe_ctor_log[1] != 'B') {
        printf("[DLOPEN] CTOR_DTOR FAIL: ctor log len=%d first=%c second=%c\n",
               dlprobe_ctor_log_len, dlprobe_ctor_log[0], dlprobe_ctor_log[1]);
        dlclose(h);
        return fail_case(name);
    }

    get_fn sum = (get_fn)dlsym(h, "probe_ctor_sum");
    if (sum == NULL) {
        printf("[DLOPEN] CTOR_DTOR FAIL: dlsym probe_ctor_sum dlerror=%s\n", dlerror());
        dlclose(h);
        return fail_case(name);
    }
    int value = sum();
    int close_rc = dlclose(h);
    if (close_rc != 0) {
        printf("[DLOPEN] CTOR_DTOR FAIL: dlclose rc=%d dlerror=%s\n",
               close_rc, dlerror());
        return fail_case(name);
    }
    if (value != 73) {
        printf("[DLOPEN] CTOR_DTOR FAIL: probe_ctor_sum=%d\n", value);
        return fail_case(name);
    }
    if (dlprobe_ctor_log_len != 4
        || dlprobe_ctor_log[2] != 'b' || dlprobe_ctor_log[3] != 'a') {
        printf("[DLOPEN] CTOR_DTOR FAIL: dtor log len=%d third=%c fourth=%c\n",
               dlprobe_ctor_log_len, dlprobe_ctor_log[2], dlprobe_ctor_log[3]);
        return fail_case(name);
    }

    printf("[COMPAT] GLIBC DLOPEN CTOR_DTOR PASS\n");
    return 0;
}

static int run_tls_unload_case(void) {
    const char *name = "TLS_UNLOAD";
    void *h = dlopen(LC2B_LIB_DIR "/libdltls.so", RTLD_NOW | RTLD_LOCAL);
    if (h == NULL) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: first dlopen dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    get_fn get = (get_fn)dlsym(h, "probe_tls_get");
    cadd_fn add = (cadd_fn)dlsym(h, "probe_tls_add");
    if (get == NULL || add == NULL) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: first dlsym get=%p add=%p dlerror=%s\n",
               (void *)get, (void *)add, dlerror());
        dlclose(h);
        return fail_case(name);
    }
    int initial = get();
    int after_add = add(5);
    if (initial != 10 || after_add != 15) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: initial=%d after_add=%d\n",
               initial, after_add);
        dlclose(h);
        return fail_case(name);
    }
    if (dlclose(h) != 0) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: first dlclose dlerror=%s\n", dlerror());
        return fail_case(name);
    }

    h = dlopen(LC2B_LIB_DIR "/libdltls.so", RTLD_NOW | RTLD_LOCAL);
    if (h == NULL) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: reload dlopen dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    get = (get_fn)dlsym(h, "probe_tls_get");
    if (get == NULL) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: reload dlsym dlerror=%s\n", dlerror());
        dlclose(h);
        return fail_case(name);
    }
    int reloaded = get();
    if (dlclose(h) != 0) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: second dlclose dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    if (reloaded != 10) {
        printf("[DLOPEN] TLS_UNLOAD FAIL: reloaded=%d expected=10\n", reloaded);
        return fail_case(name);
    }

    printf("[COMPAT] GLIBC DLOPEN TLS_UNLOAD PASS\n");
    return 0;
}

static int run_missing_dep_case(void) {
    const char *name = "MISSING_DEP";
    dlerror();
    void *h = dlopen(LC2B_LIB_DIR "/libdlmissing.so", RTLD_NOW | RTLD_LOCAL);
    if (h != NULL) {
        dlclose(h);
        printf("[DLOPEN] MISSING_DEP FAIL: dlopen unexpectedly succeeded\n");
        return fail_case(name);
    }
    const char *err = dlerror();
    if (err == NULL || strstr(err, "libdlmissingdep.so.1") == NULL) {
        printf("[DLOPEN] MISSING_DEP FAIL: dlerror=%s\n", err == NULL ? "(null)" : err);
        return fail_case(name);
    }

    printf("[COMPAT] GLIBC DLOPEN MISSING_DEP PASS\n");
    return 0;
}

static int run_mutual_case(void) {
    const char *name = "MUTUAL";
    void *h = dlopen(LC2B_LIB_DIR "/libdlmutuala.so", RTLD_NOW | RTLD_LOCAL);
    if (h == NULL) {
        printf("[DLOPEN] MUTUAL FAIL: dlopen dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    cadd_fn a = (cadd_fn)dlsym(h, "probe_mutual_a");
    cadd_fn b = (cadd_fn)dlsym(h, "probe_mutual_b");
    if (a == NULL || b == NULL) {
        printf("[DLOPEN] MUTUAL FAIL: dlsym a=%p b=%p dlerror=%s\n",
               (void *)a, (void *)b, dlerror());
        dlclose(h);
        return fail_case(name);
    }
    int a_value = a(5);
    int b_value = b(5);
    if (dlclose(h) != 0) {
        printf("[DLOPEN] MUTUAL FAIL: dlclose dlerror=%s\n", dlerror());
        return fail_case(name);
    }
    if (a_value != 13 || b_value != 12) {
        printf("[DLOPEN] MUTUAL FAIL: a=%d b=%d\n", a_value, b_value);
        return fail_case(name);
    }

    printf("[COMPAT] GLIBC DLOPEN MUTUAL PASS\n");
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("[DLOPEN] begin\n");

    if (run_base_case() != 0) return 1;
    if (run_global_case() != 0) return 1;
    if (run_ctor_dtor_case() != 0) return 1;
    if (run_tls_unload_case() != 0) return 1;
    if (run_missing_dep_case() != 0) return 1;
    if (run_mutual_case() != 0) return 1;

    printf("[DLOPEN] PASS\n");
    return 0;
}