/* G1 发布门槛载荷: 仓库外工具链编译的静态 musl 单线程程序.
 *
 * 编译 (Zig 0.13, 不参与仓内构建):
 *   zig cc -target x86_64-linux-musl -static -O2 -s -Wall -Wextra -Werror -o g1_probe g1_external_probe.c
 *
 * 由 init 的 exec 探针双腿 (cwd / chroot-root) 各 exec 一次. 本程序自己完成:
 *   - 真实 mount: mount("none", "/g1mnt", "devfs", ...) —— 两个腿的根不同,
 *     cwd 腿落在 /g1mnt, chroot 腿落在 /opt/edgine-test/bin/g1mnt, 各自一次独立挂载;
 *   - mount 后 open/read/close: /g1mnt/zero 读 16 字节全零; /g1mnt/null 写;
 *   - 串口 write: fd1 由 init install_stdio 建立, 逐行单次 write;
 *   - brk: 原始 SYS_brk 查询并增长 256 KiB + 读写校验;
 *   - mmap/munmap: 1 MiB 匿名映射 + 读写校验;
 *   - pipe + fork + wait4: 子进程写管道、exit_group(0), 父进程 read + wait4;
 *   - exit_group: 子进程与父进程均显式 SYS_exit_group(0).
 * 任一步失败打印 [G1] FAIL 并以非 0 退出, init 的 exec 腿据此判 FAIL.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define G1_MOUNT_POINT "/g1mnt"
#define G1_ZERO_PATH G1_MOUNT_POINT "/zero"
#define G1_NULL_PATH G1_MOUNT_POINT "/null"
#define G1_BRK_BYTES (256u * 1024u)
#define G1_MMAP_BYTES (1024u * 1024u)

static int emit(const char *s) {
    size_t len = strlen(s);
    ssize_t n = write(1, s, len);
    return n == (ssize_t)len ? 0 : -1;
}

static int emitf(const char *fmt, ...) {
    char buf[320];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    if (n < 0 || (size_t)n >= sizeof(buf)) {
        return -1;
    }
    return write(1, buf, (size_t)n) == (ssize_t)n ? 0 : -1;
}

static int failf(const char *fmt, ...) {
    char buf[320];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    if (n < 0 || (size_t)n >= sizeof(buf)) {
        return 1;
    }
    (void)write(1, buf, (size_t)n);
    return 1;
}

int main(int argc, char **argv) {
    (void)argv;
    (void)emitf("[G1] probe start pid=%d argc=%d\n", (int)getpid(), argc);

    if (mkdir(G1_MOUNT_POINT, 0755) != 0 && errno != EEXIST) {
        return failf("[G1] FAIL: mkdir %s errno=%d\n", G1_MOUNT_POINT, errno);
    }
    if (mount("none", G1_MOUNT_POINT, "devfs", 0, NULL) != 0) {
        return failf("[G1] FAIL: mount devfs errno=%d\n", errno);
    }
    (void)emitf("[G1] mount devfs at %s OK\n", G1_MOUNT_POINT);

    int zfd = open(G1_ZERO_PATH, O_RDONLY);
    if (zfd < 0) {
        return failf("[G1] FAIL: open %s errno=%d\n", G1_ZERO_PATH, errno);
    }
    unsigned char zeros[16];
    ssize_t got = read(zfd, zeros, sizeof(zeros));
    if (got != (ssize_t)sizeof(zeros)) {
        return failf("[G1] FAIL: read zero got=%ld errno=%d\n", (long)got, errno);
    }
    for (size_t i = 0; i < sizeof(zeros); i++) {
        if (zeros[i] != 0) {
            return failf("[G1] FAIL: zero[%zu]=%u\n", i, zeros[i]);
        }
    }
    if (close(zfd) != 0) {
        return failf("[G1] FAIL: close zero errno=%d\n", errno);
    }
    (void)emitf("[G1] read+close %s 16 bytes all-zero OK\n", G1_ZERO_PATH);

    int nfd = open(G1_NULL_PATH, O_WRONLY);
    if (nfd < 0) {
        return failf("[G1] FAIL: open %s errno=%d\n", G1_NULL_PATH, errno);
    }
    const char null_msg[] = "g1-null";
    ssize_t wrote = write(nfd, null_msg, sizeof(null_msg) - 1);
    if (wrote != (ssize_t)(sizeof(null_msg) - 1)) {
        return failf("[G1] FAIL: write null got=%ld errno=%d\n", (long)wrote, errno);
    }
    if (close(nfd) != 0) {
        return failf("[G1] FAIL: close null errno=%d\n", errno);
    }
    (void)emitf("[G1] write+close %s OK\n", G1_NULL_PATH);

    // Zig 0.13 随附 musl 的 brk()/sbrk() 是 ENOMEM 桩 (src/linux/brk.c),
    // 直接走 SYS_brk 才能验证内核 brk ABI; 这正是 G1 要钉的系统调用面.
    long brk_query = syscall(SYS_brk, 0);
    if (brk_query <= 0) {
        return failf("[G1] FAIL: brk query errno=%d\n", errno);
    }
    char *brk_before = (char *)(uintptr_t)brk_query;
    (void)emitf("[G1] brk before=%p grow=%u\n", (void *)brk_before, G1_BRK_BYTES);
    char *brk_after = brk_before + G1_BRK_BYTES;
    long brk_ret = syscall(SYS_brk, (void *)brk_after);
    if (brk_ret != (long)(uintptr_t)brk_after) {
        return failf("[G1] FAIL: brk(%p) ret=%ld errno=%d\n", (void *)brk_after, brk_ret, errno);
    }
    char *heap = brk_before;
    memset(heap, 0x5a, G1_BRK_BYTES);
    if (heap[0] != 0x5a || heap[G1_BRK_BYTES - 1] != 0x5a) {
        return failf("[G1] FAIL: brk rw check\n");
    }
    long brk_query_after = syscall(SYS_brk, 0);
    if (brk_query_after != (long)(uintptr_t)brk_after) {
        return failf("[G1] FAIL: brk query after=%ld expect=%p\n", brk_query_after, (void *)brk_after);
    }
    (void)emitf("[G1] brk grow %u+rw OK\n", G1_BRK_BYTES);

    void *area = mmap(NULL, G1_MMAP_BYTES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED) {
        return failf("[G1] FAIL: mmap errno=%d\n", errno);
    }
    memset(area, 0x33, G1_MMAP_BYTES);
    if (((unsigned char *)area)[0] != 0x33 || ((unsigned char *)area)[G1_MMAP_BYTES - 1] != 0x33) {
        return failf("[G1] FAIL: mmap rw check\n");
    }
    if (munmap(area, G1_MMAP_BYTES) != 0) {
        return failf("[G1] FAIL: munmap errno=%d\n", errno);
    }
    (void)emitf("[G1] mmap+munmap %u bytes+rw OK\n", G1_MMAP_BYTES);

    int pfd[2];
    if (syscall(SYS_pipe, pfd) != 0) {
        return failf("[G1] FAIL: pipe errno=%d\n", errno);
    }
    long child = syscall(SYS_fork);
    if (child < 0) {
        return failf("[G1] FAIL: fork errno=%d\n", errno);
    }
    if (child == 0) {
        (void)close(pfd[0]);
        const char msg[] = "g1-pipe-ok";
        ssize_t wn = write(pfd[1], msg, sizeof(msg) - 1);
        (void)close(pfd[1]);
        syscall(SYS_exit_group, wn == (ssize_t)(sizeof(msg) - 1) ? 0 : 7);
    }
    (void)close(pfd[1]);
    char pipe_buf[64];
    ssize_t rn = read(pfd[0], pipe_buf, sizeof(pipe_buf) - 1);
    (void)close(pfd[0]);
    int status = 0;
    long reaped = syscall(SYS_wait4, child, &status, 0, NULL);
    if (reaped != child) {
        return failf("[G1] FAIL: wait4 reaped=%ld child=%ld errno=%d\n", reaped, child, errno);
    }
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) {
        return failf("[G1] FAIL: child status=%d\n", status);
    }
    if (rn != 10 || memcmp(pipe_buf, "g1-pipe-ok", 10) != 0) {
        return failf("[G1] FAIL: pipe read n=%ld\n", (long)rn);
    }
    (void)emitf("[G1] pipe+fork+wait4 child=%ld status=0 payload=10B OK\n", child);

    if (emit("[G1] PASS: external-static-musl\n") != 0) {
        return 1;
    }
    syscall(SYS_exit_group, 0);
    return 0;
}
