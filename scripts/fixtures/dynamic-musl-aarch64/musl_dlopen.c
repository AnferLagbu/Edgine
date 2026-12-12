/* LC-1-b: 真实 musl 动态程序的 dlopen/dlsym/dlclose/重装载探针。
 *
 * 覆盖:
 *   1. dlopen("/lib/libdlprobe.so", RTLD_NOW | RTLD_LOCAL);
 *   2. dlsym 解析 probe_add/probe_get/probe_strlen，首次调用得到 12;
 *   3. 缺失符号返回 NULL，并由 dlerror 给出错误;
 *   4. dlclose 成功后重新 dlopen，句柄与符号查找仍然可用;
 *   5. 第二次 dlclose 成功。
 *
 * 注意：musl 的 dlclose 是兼容性 no-op（不卸载映射），因此重装载后
 * probe_counter 保持 12；本探针按这个真实语义断言，不伪造“重新初始化”。
 *
 * 成功只打印 "[COMPAT] MUSL DLOPEN PASS"；失败打印
 * "[COMPAT] MUSL DLOPEN FAIL: <tag> rc=<n>" 并非零退出。 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>

#define PROBE_PATH "/lib/libdlprobe.so"

typedef int (*add_fn)(int);
typedef int (*get_fn)(void);
typedef int (*strlen_fn)(const char *);

static void fail(const char *tag, int rc) {
    printf("[COMPAT] MUSL DLOPEN FAIL: %s rc=%d\n", tag, rc);
}

static void *open_probe(void) {
    dlerror();
    void *handle = dlopen(PROBE_PATH, RTLD_NOW | RTLD_LOCAL);
    if (handle == NULL) {
        printf("[MUSL] DLOPEN open failed errno=%d error=%s\n", errno,
               dlerror());
    }
    return handle;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("[MUSL] DLOPEN begin path=%s\n", PROBE_PATH);

    void *handle = open_probe();
    if (handle == NULL) {
        fail("dlopen", errno);
        return 1;
    }

    dlerror();
    add_fn add = (add_fn)dlsym(handle, "probe_add");
    const char *add_error = dlerror();
    get_fn get = (get_fn)dlsym(handle, "probe_get");
    const char *get_error = dlerror();
    strlen_fn probe_strlen = (strlen_fn)dlsym(handle, "probe_strlen");
    const char *strlen_error = dlerror();
    if (add == NULL || get == NULL || probe_strlen == NULL) {
        printf("[MUSL] DLOPEN dlsym add=%p get=%p strlen=%p errors=%s/%s/%s\n",
               (void *)add, (void *)get, (void *)probe_strlen,
               add_error ? add_error : "(null)",
               get_error ? get_error : "(null)",
               strlen_error ? strlen_error : "(null)");
        fail("dlsym", 0);
        return 1;
    }

    int first = add(7);
    int value = get();
    int length = probe_strlen("edgine");
    printf("[MUSL] DLOPEN first=%d value=%d strlen=%d\n", first, value,
           length);
    if (first != 12 || value != 12 || length != 6) {
        fail("probe-value", value);
        return 1;
    }

    dlerror();
    void *missing = dlsym(handle, "probe_missing_symbol");
    const char *missing_error = dlerror();
    printf("[MUSL] DLOPEN missing=%p error=%s\n", missing,
           missing_error ? missing_error : "(null)");
    if (missing != NULL || missing_error == NULL) {
        fail("missing-symbol", 0);
        return 1;
    }

    errno = 0;
    int close_rc = dlclose(handle);
    printf("[MUSL] DLOPEN dlclose rc=%d\n", close_rc);
    if (close_rc != 0) {
        fail("dlclose", errno);
        return 1;
    }

    handle = open_probe();
    if (handle == NULL) {
        fail("reload", errno);
        return 1;
    }
    add = (add_fn)dlsym(handle, "probe_add");
    get = (get_fn)dlsym(handle, "probe_get");
    probe_strlen = (strlen_fn)dlsym(handle, "probe_strlen");
    if (add == NULL || get == NULL || probe_strlen == NULL) {
        fail("reload-dlsym", 0);
        return 1;
    }
    value = get();
    printf("[MUSL] DLOPEN reload value=%d (musl dlclose no-op)\n", value);
    if (value != 12) {
        fail("reload-value", value);
        return 1;
    }
    if (dlclose(handle) != 0) {
        fail("second-dlclose", errno);
        return 1;
    }

    printf("[COMPAT] MUSL DLOPEN PASS\n");
    return 0;
}
