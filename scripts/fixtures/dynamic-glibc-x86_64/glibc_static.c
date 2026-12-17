#define _GNU_SOURCE
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/random.h>
#include <unistd.h>

/* LC-2-a: 静态 glibc 探针。不经过动态 loader，直接验证 TLS 初始化、brk 堆扩展、
 * stdio 输出与 getrandom 系统调用路径；任何一段失败都以非零退出并打印 FAIL。 */

#define TLS_INITIAL 0x1122334455667788ULL
#define TLS_MASK 0x00ff00ff00ff00ffULL

static __thread uint64_t g_tls_slot = TLS_INITIAL;

static int tls_check(void) {
    if (g_tls_slot != TLS_INITIAL) {
        return 0;
    }
    g_tls_slot ^= TLS_MASK;
    if (g_tls_slot != (TLS_INITIAL ^ TLS_MASK)) {
        return 0;
    }
    g_tls_slot = TLS_INITIAL;
    return 1;
}

static int brk_check(void) {
    void *before = sbrk(0);
    if (before == (void *)-1) {
        return 0;
    }
    unsigned char *grown = sbrk(64 * 1024);
    if (grown == (void *)-1) {
        return 0;
    }
    memset(grown, 0x5a, 64 * 1024);
    for (size_t i = 0; i < 64 * 1024; i += 4096) {
        if (grown[i] != 0x5a) {
            return 0;
        }
    }
    void *after = sbrk(0);
    int moved = after != (void *)-1 && after > before;

    unsigned char *heap = malloc(64 * 1024);
    if (heap == NULL) {
        return 0;
    }
    memset(heap, 0xa5, 64 * 1024);
    int heap_ok = heap[0] == 0xa5 && heap[64 * 1024 - 1] == 0xa5;
    free(heap);
    return moved && heap_ok;
}

static int getrandom_check(void) {
    unsigned char buf[32] = {0};
    size_t done = 0;
    while (done < sizeof(buf)) {
        ssize_t n = getrandom(buf + done, sizeof(buf) - done, 0);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return 0;
        }
        if (n == 0) {
            return 0;
        }
        done += (size_t)n;
    }
    for (size_t i = 0; i < sizeof(buf); i++) {
        if (buf[i] != 0) {
            return 1;
        }
    }
    return 0;
}

int main(void) {
    int tls_ok = tls_check();
    int brk_ok = brk_check();
    int rnd_ok = getrandom_check();

    char line[128];
    int written = snprintf(line, sizeof(line), "glibc static tls=%d brk=%d rnd=%d\n",
                           tls_ok, brk_ok, rnd_ok);
    int stdio_ok = written > 0 && (size_t)written < sizeof(line)
                   && fputs(line, stdout) != EOF
                   && fflush(stdout) == 0;

    printf("[STATIC] TLS %s\n", tls_ok ? "PASS" : "FAIL");
    printf("[STATIC] BRK %s\n", brk_ok ? "PASS" : "FAIL");
    printf("[STATIC] STDIO %s\n", stdio_ok ? "PASS" : "FAIL");
    printf("[STATIC] GETRANDOM %s\n", rnd_ok ? "PASS" : "FAIL");
    int ok = tls_ok && brk_ok && stdio_ok && rnd_ok;
    printf("[STATIC] %s\n", ok ? "PASS" : "FAIL");
    printf("[COMPAT] GLIBC STATIC %s\n", ok ? "PASS" : "FAIL");
    return ok ? 0 : 1;
}