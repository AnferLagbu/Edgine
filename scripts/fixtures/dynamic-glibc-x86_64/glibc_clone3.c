// D7 C1: clone3 高级字段探针.
//
// 覆盖:
//   0. LC-3-a auxv: AT_PLATFORM/AT_HWCAP*/AT_SYSINFO_EHDR 与 vDSO ELF 头（[LC3] AUXV）;
//   1. exit_signal=SIGUSR1: 子进程退出后父进程收到 SIGUSR1, waitpid(__WALL) 可回收;
//   2. CLONE_PIDFD: fd 写回、带 CLOEXEC、子进程退出后可零超时 poll;
//   3. size=64 的短结构: 不得读穿 64 字节基础字段;
//   4. set_tid/set_tid_size: 根 PID namespace 指定 PID 生效（LC-3-b）;
//   5. cgroup/CLONE_INTO_CGROUP: 通过 cgroupfs 目录 fd 迁移子进程（LC-3-b）;
//      覆盖 fd 成功路径与 EBADF/ENOTDIR/ENOENT 负例;
//   6. exit_signal=65: 非法信号号 EINVAL.
//
// 全部成功打印 "[CLONE3] PASS"，任一失败打印 "[CLONE3] FAIL: ..." 并以非零退出.

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <elf.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <linux/sched.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_clone3
#define SYS_clone3 435
#endif

#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x00001000
#endif

#ifndef CLONE_INTO_CGROUP
#define CLONE_INTO_CGROUP 0x0000000200000000ULL
#endif

#ifndef __WALL
#define __WALL 0x40000000
#endif

struct clone_args_probe {
    uint64_t flags;
    uint64_t pidfd;
    uint64_t child_tid;
    uint64_t parent_tid;
    uint64_t exit_signal;
    uint64_t stack;
    uint64_t stack_size;
    uint64_t tls;
    uint64_t set_tid;
    uint64_t set_tid_size;
    uint64_t cgroup;
};

static volatile sig_atomic_t got_sigusr1;

static void on_sigusr1(int sig) {
    (void)sig;
    got_sigusr1 = 1;
}

static long raw_clone3(struct clone_args_probe *args, size_t size) {
    return syscall(SYS_clone3, args, size);
}

/* 挂载 cgroupfs 到固定测试路径；已挂载时容忍 EBUSY. */
static int ensure_cgroupfs(void) {
    if ((mkdir("/sys", 0755) != 0 && errno != EEXIST) ||
        (mkdir("/sys/fs", 0755) != 0 && errno != EEXIST) ||
        (mkdir("/sys/fs/cgroup", 0755) != 0 && errno != EEXIST)) {
        printf("[CLONE3] FAIL: cgroupfs mkdir errno=%d\n", errno);
        return 1;
    }
    long rc = syscall(SYS_mount, "none", "/sys/fs/cgroup", "cgroupfs", 0, NULL);
    if (rc != 0 && errno != EBUSY) {
        printf("[CLONE3] FAIL: cgroupfs mount rc=%ld errno=%d\n", rc, errno);
        return 1;
    }
    return 0;
}

/* LC-3-a: 校验 auxv 平台/hwcaps 与已映射的 vDSO ELF 头. */
static int check_lc3_auxv(void) {
#if defined(__x86_64__)
    const char *expect_platform = "x86_64";
    const unsigned short expect_machine = 62;
#elif defined(__aarch64__)
    const char *expect_platform = "aarch64";
    const unsigned short expect_machine = 183;
#else
    const char *expect_platform = "";
    const unsigned short expect_machine = 0;
#endif
    unsigned long platform = getauxval(AT_PLATFORM);
    unsigned long hwcap = getauxval(AT_HWCAP);
    unsigned long hwcap2 = getauxval(AT_HWCAP2);
    unsigned long vdso_addr = getauxval(AT_SYSINFO_EHDR);
    const unsigned char *vdso = (const unsigned char *)(uintptr_t)vdso_addr;
    int ok = 1;
    if (platform == 0 || strcmp((const char *)(uintptr_t)platform, expect_platform) != 0) {
        ok = 0;
    }
    if (hwcap == 0) {
        ok = 0;
    }
    if (vdso == NULL || vdso[0] != 0x7f || vdso[1] != 'E' || vdso[2] != 'L' || vdso[3] != 'F') {
        ok = 0;
    } else {
        unsigned short machine = (unsigned short)(vdso[18] | ((unsigned short)vdso[19] << 8));
        if (machine != expect_machine) {
            ok = 0;
        }
    }
    printf("[LC3] AUXV platform=%s hwcap=%lx hwcap2=%lx vdso=%lx %s\n",
           platform ? (const char *)(uintptr_t)platform : "(null)",
           hwcap, hwcap2, vdso_addr, ok ? "PASS" : "FAIL");
    return ok ? 0 : -1;
}

static int wait_child(long child, int expected_status) {
    int status = -1;
    int wait_rc;
    do {
        wait_rc = waitpid((pid_t)child, &status, __WALL);
    } while (wait_rc == -1 && errno == EINTR);
    if (wait_rc != child || !WIFEXITED(status) || WEXITSTATUS(status) != expected_status) {
        printf("[CLONE3] FAIL: wait rc=%d status=%d errno=%d\n", wait_rc, status, errno);
        return -1;
    }
    return 0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("[CLONE3] start\n");
    if (check_lc3_auxv() != 0) {
        printf("[CLONE3] FAIL: LC-3 auxv\n");
        return 1;
    }

    struct sigaction sa = {0};
    sa.sa_handler = on_sigusr1;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGUSR1, &sa, NULL) != 0) {
        printf("[CLONE3] FAIL: sigaction errno=%d\n", errno);
        return 1;
    }
    printf("[CLONE3] sigaction PASS\n");

    // 1. exit_signal=SIGUSR1: 子进程正常退出，父进程必须收到 SIGUSR1.
    struct clone_args_probe args = {0};
    args.exit_signal = SIGUSR1;
    long child = raw_clone3(&args, sizeof(args));
    if (child == 0) {
        _exit(0);
    }
    if (child < 0) {
        printf("[CLONE3] FAIL: clone3 exit_signal errno=%d\n", errno);
        return 1;
    }
    if (wait_child(child, 0) != 0) {
        return 1;
    }
    for (int i = 0; i < 100 && !got_sigusr1; i++) {
        usleep(1000);
    }
    if (!got_sigusr1) {
        printf("[CLONE3] FAIL: exit_signal SIGUSR1 未投递\n");
        return 1;
    }
    printf("[CLONE3] exit_signal PASS\n");

    // 2. CLONE_PIDFD: fd 必须写回、带 CLOEXEC 且子退出后可读.
    int pidfd = -1;
    struct clone_args_probe pidfd_args = {0};
    pidfd_args.flags = CLONE_PIDFD;
    pidfd_args.exit_signal = SIGCHLD;
    pidfd_args.pidfd = (uint64_t)(uintptr_t)&pidfd;
    child = raw_clone3(&pidfd_args, sizeof(pidfd_args));
    if (child == 0) {
        _exit(0);
    }
    if (child < 0 || pidfd < 0) {
        printf("[CLONE3] FAIL: pidfd clone3 child=%ld pidfd=%d errno=%d\n",
               child, pidfd, errno);
        return 1;
    }
    if ((fcntl(pidfd, F_GETFD) & FD_CLOEXEC) == 0) {
        printf("[CLONE3] FAIL: pidfd 未带 CLOEXEC\n");
        return 1;
    }
    // 先 wait4 收割，再以零超时 poll 校验 pidfd 的退出就绪态。Edgine 的
    // poll/ppoll 当前是单次快照（超时不阻塞，见 file_ops.rs SIMPLIFIED），
    // 不能在子进程尚未退出时等 5000ms；此处不把通用 poll 等待语义混入 C1。
    if (wait_child(child, 0) != 0) {
        return 1;
    }
    struct pollfd pfd = {.fd = pidfd, .events = POLLIN};
    int poll_rc = poll(&pfd, 1, 0);
    if (poll_rc <= 0 || (pfd.revents & POLLIN) == 0) {
        printf("[CLONE3] FAIL: pidfd poll_rc=%d revents=%d\n", poll_rc, pfd.revents);
        return 1;
    }
    close(pidfd);
    printf("[CLONE3] pidfd PASS\n");

    // 3. size=64: 只提供基础字段, 扩展字段不应被读取.
    struct clone_args_probe short_args = {0};
    child = raw_clone3(&short_args, 64);
    if (child == 0) {
        _exit(7);
    }
    if (child < 0) {
        printf("[CLONE3] FAIL: clone3 size=64 errno=%d\n", errno);
        return 1;
    }
    if (wait_child(child, 7) != 0) {
        return 1;
    }
    printf("[CLONE3] size=64 PASS\n");

    // 4. set_tid: 根 PID namespace 指定空闲 PID，子进程必须得到该 PID.
    const int requested_pid = 200;
    struct clone_args_probe set_tid_args = {0};
    int tid_slot = requested_pid;
    set_tid_args.set_tid = (uint64_t)(uintptr_t)&tid_slot;
    set_tid_args.set_tid_size = 1;
    child = raw_clone3(&set_tid_args, sizeof(set_tid_args));
    if (child == 0) {
        _exit(0);
    }
    if (child != requested_pid) {
        printf("[CLONE3] FAIL: set_tid child=%ld errno=%d\n", child, errno);
        return 1;
    }
    if (wait_child(child, 0) != 0) {
        return 1;
    }
    printf("[CLONE3] set_tid PASS\n");

    // 4b. 只支持根 PID namespace：set_tid_size > 1 必须 EINVAL.
    struct clone_args_probe bad_set_tid_args = {0};
    int tid_pair[2] = {201, 202};
    bad_set_tid_args.set_tid = (uint64_t)(uintptr_t)tid_pair;
    bad_set_tid_args.set_tid_size = 2;
    child = raw_clone3(&bad_set_tid_args, sizeof(bad_set_tid_args));
    if (child == 0) {
        _exit(0);
    }
    if (child != -1 || errno != EINVAL) {
        printf("[CLONE3] FAIL: set_tid_size=2 child=%ld errno=%d\n", child, errno);
        return 1;
    }
    printf("[CLONE3] set_tid_size=2 EINVAL PASS\n");

    // 5. cgroup/CLONE_INTO_CGROUP: cgroupfs 目录 fd → cgroup id.
    if (ensure_cgroupfs() != 0) {
        return 1;
    }
    const char *cgpath = "/sys/fs/cgroup/clone3_lc3";
    const char *gonepath = "/sys/fs/cgroup/clone3_gone";
    (void)rmdir(cgpath);
    (void)rmdir(gonepath);

    // 5a. 普通文件 fd 必须 ENOTDIR；关闭后的 fd 必须 EBADF.
    int filefd = open("/proc/version", O_RDONLY | O_CLOEXEC);
    if (filefd < 0) {
        printf("[CLONE3] FAIL: open /proc/version errno=%d\n", errno);
        return 1;
    }
    struct clone_args_probe bad_kind_args = {0};
    bad_kind_args.flags = CLONE_INTO_CGROUP;
    bad_kind_args.cgroup = (uint64_t)(uint32_t)filefd;
    child = raw_clone3(&bad_kind_args, sizeof(bad_kind_args));
    if (child == 0) {
        _exit(0);
    }
    if (child != -1 || errno != ENOTDIR) {
        printf("[CLONE3] FAIL: cgroup non-dir child=%ld errno=%d\n", child, errno);
        return 1;
    }
    close(filefd);
    child = raw_clone3(&bad_kind_args, sizeof(bad_kind_args));
    if (child == 0) {
        _exit(0);
    }
    if (child != -1 || errno != EBADF) {
        printf("[CLONE3] FAIL: cgroup closed fd child=%ld errno=%d\n", child, errno);
        return 1;
    }
    printf("[CLONE3] cgroup EBADF/ENOTDIR PASS\n");

    // 5b. 打开目录 fd 后删除 cgroup，再用 fd must ENOENT.
    if (mkdir(gonepath, 0755) != 0) {
        printf("[CLONE3] FAIL: mkdir gone errno=%d\n", errno);
        return 1;
    }
    int gonefd = open(gonepath, O_RDONLY | O_CLOEXEC);
    if (gonefd < 0) {
        printf("[CLONE3] FAIL: open gone dir errno=%d\n", errno);
        return 1;
    }
    if (rmdir(gonepath) != 0) {
        printf("[CLONE3] FAIL: rmdir gone errno=%d\n", errno);
        close(gonefd);
        return 1;
    }
    struct clone_args_probe gone_args = {0};
    gone_args.flags = CLONE_INTO_CGROUP;
    gone_args.cgroup = (uint64_t)(uint32_t)gonefd;
    child = raw_clone3(&gone_args, sizeof(gone_args));
    if (child == 0) {
        _exit(0);
    }
    close(gonefd);
    if (child != -1 || errno != ENOENT) {
        printf("[CLONE3] FAIL: cgroup deleted child=%ld errno=%d\n", child, errno);
        return 1;
    }
    printf("[CLONE3] cgroup ENOENT PASS\n");

    // 5c. 合法 cgroupfs 目录 fd 直接迁入子进程.
    if (mkdir(cgpath, 0755) != 0) {
        printf("[CLONE3] FAIL: mkdir cgroup errno=%d\n", errno);
        return 1;
    }
    int cgfd = open(cgpath, O_RDONLY | O_CLOEXEC);
    if (cgfd < 0) {
        printf("[CLONE3] FAIL: open cgroup dir errno=%d\n", errno);
        (void)rmdir(cgpath);
        return 1;
    }
    struct clone_args_probe cgroup_args = {0};
    cgroup_args.flags = CLONE_INTO_CGROUP;
    cgroup_args.cgroup = (uint64_t)(uint32_t)cgfd;
    child = raw_clone3(&cgroup_args, sizeof(cgroup_args));
    if (child == 0) {
        _exit(0);
    }
    if (child <= 0) {
        printf("[CLONE3] FAIL: cgroup child=%ld errno=%d\n", child, errno);
        close(cgfd);
        (void)rmdir(cgpath);
        return 1;
    }
    if (wait_child(child, 0) != 0) {
        close(cgfd);
        (void)rmdir(cgpath);
        return 1;
    }
    close(cgfd);
    if (rmdir(cgpath) != 0) {
        printf("[CLONE3] FAIL: rmdir cgroup errno=%d\n", errno);
        return 1;
    }
    printf("[CLONE3] cgroup PASS\n");

    // 5d. 未置 CLONE_INTO_CGROUP 却提供非零 cgroup 字段必须 EINVAL.
    struct clone_args_probe stray_cgroup_args = {0};
    stray_cgroup_args.cgroup = 1;
    child = raw_clone3(&stray_cgroup_args, sizeof(stray_cgroup_args));
    if (child == 0) {
        _exit(0);
    }
    if (child != -1 || errno != EINVAL) {
        printf("[CLONE3] FAIL: stray cgroup child=%ld errno=%d\n", child, errno);
        return 1;
    }
    printf("[CLONE3] stray cgroup EINVAL PASS\n");

    // 6. 非法信号号必须在创建子进程前拒绝.
    struct clone_args_probe bad_sig_args = {0};
    bad_sig_args.exit_signal = 65;
    child = raw_clone3(&bad_sig_args, sizeof(bad_sig_args));
    if (child == 0) {
        _exit(0);
    }
    if (child != -1 || errno != EINVAL) {
        printf("[CLONE3] FAIL: exit_signal=65 child=%ld errno=%d\n", child, errno);
        return 1;
    }
    printf("[CLONE3] exit_signal=65 EINVAL PASS\n");

    printf("[CLONE3] PASS\n");
    return 0;
}
