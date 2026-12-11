#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static __thread int tls_var = 7;
static pthread_key_t key;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int shared;
static volatile int detached_done;
static int stack_size_ok;

static void fail(const char *tag, int rc) {
    printf("[COMPAT] MUSL PTHREAD FAIL: %s rc=%d\n", tag, rc);
}

static void *worker(void *arg) {
    (void)arg;
    tls_var = 42;
    int *v = pthread_getspecific(key);
    printf("[MUSL] PTHREAD worker self=%lu tid=%ld tls=%d key=%d\n",
           (unsigned long)pthread_self(), (long)syscall(SYS_gettid), tls_var,
           v ? *v : -1);
    pthread_mutex_lock(&lock);
    shared++;
    pthread_mutex_unlock(&lock);
    return (void *)0x1234;
}

static void *detached_worker(void *arg) {
    (void)arg;
    pthread_mutex_lock(&lock);
    shared += 10;
    pthread_mutex_unlock(&lock);
    detached_done = 1;
    return (void *)0;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    tls_var = 11;
    int key_value = 99;

    int rc = pthread_key_create(&key, NULL);
    printf("[MUSL] PTHREAD key_create rc=%d\n", rc);
    if (rc != 0) { fail("key_create", rc); return 1; }
    rc = pthread_setspecific(key, &key_value);
    printf("[MUSL] PTHREAD setspecific rc=%d\n", rc);
    if (rc != 0) { fail("setspecific", rc); return 1; }

    pthread_attr_t attr;
    rc = pthread_attr_init(&attr);
    if (rc != 0) { fail("attr_init", rc); return 1; }
    rc = pthread_attr_setstacksize(&attr, 128 * 1024);
    if (rc != 0) { fail("attr_setstacksize", rc); return 1; }
    size_t got = 0;
    rc = pthread_attr_getstacksize(&attr, &got);
    if (rc != 0) { fail("attr_getstacksize", rc); return 1; }
    stack_size_ok = got >= 128 * 1024;
    printf("[MUSL] PTHREAD stack_size=%zu ok=%d\n", got, stack_size_ok);

    pthread_t th;
    rc = pthread_create(&th, &attr, worker, NULL);
    printf("[MUSL] PTHREAD create rc=%d\n", rc);
    if (rc != 0) { fail("create", rc); return 1; }
    pthread_attr_destroy(&attr);

    void *ret = NULL;
    rc = pthread_join(th, &ret);
    printf("[MUSL] PTHREAD join rc=%d ret=%p shared=%d tls=%d key=%d\n",
           rc, ret, shared, tls_var, *(int *)pthread_getspecific(key));
    if (rc != 0 || ret != (void *)0x1234 || shared != 1 || tls_var != 11 ||
        *(int *)pthread_getspecific(key) != 99 || !stack_size_ok) {
        fail("join-check", rc);
        return 1;
    }

    pthread_t dth;
    rc = pthread_create(&dth, NULL, detached_worker, NULL);
    printf("[MUSL] PTHREAD detach create rc=%d\n", rc);
    if (rc != 0) { fail("detach-create", rc); return 1; }
    rc = pthread_detach(dth);
    printf("[MUSL] PTHREAD detach rc=%d\n", rc);
    if (rc != 0) { fail("detach", rc); return 1; }
    struct timespec ts = {0, 1000 * 1000};
    for (int i = 0; i < 1000 && !detached_done; i++) {
        nanosleep(&ts, NULL);
    }
    printf("[MUSL] PTHREAD detached_done=%d shared=%d\n", detached_done, shared);
    if (!detached_done || shared != 11) {
        fail("detach-check", detached_done);
        return 1;
    }

    pthread_key_delete(key);
    printf("[COMPAT] MUSL PTHREAD PASS\n");
    return 0;
}
