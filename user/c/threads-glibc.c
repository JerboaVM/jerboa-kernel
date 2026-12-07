// Threads, locks, signals and event descriptors through glibc, which uses
// the kernel differently from musl: clone3, rseq, robust lists, its own
// cancellation signal and vectored I/O.
//
// Every check prints a line; the last line is "glibc-threads: ok".

#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <semaphore.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <time.h>
#include <unistd.h>

static void check(const char *what, int ok) {
    if (!ok) {
        printf("FAIL: %s (errno %d)\n", what, errno);
        exit(1);
    }
    printf("ok: %s\n", what);
}

#define THREADS 16
#define ROUNDS 20000

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t ready = PTHREAD_COND_INITIALIZER;
static long counter;
static __thread long local = 7;
static atomic_int handled;
static pthread_t handled_by;

static void *count(void *arg) {
    local += (long)arg;
    for (int i = 0; i < ROUNDS; i++) {
        pthread_mutex_lock(&lock);
        counter++;
        pthread_mutex_unlock(&lock);
    }
    return (void *)local;
}

static int queue[64], head, tail;
static long consumed;

static void *consume(void *arg) {
    (void)arg;
    for (;;) {
        pthread_mutex_lock(&lock);
        while (head == tail)
            pthread_cond_wait(&ready, &lock);
        int v = queue[head++ % 64];
        pthread_mutex_unlock(&lock);
        if (v < 0)
            return NULL;
        __atomic_add_fetch(&consumed, v, __ATOMIC_SEQ_CST);
    }
}

static void on_signal(int sig) {
    (void)sig;
    handled_by = pthread_self();
    atomic_fetch_add(&handled, 1);
}

static void *sleeper(void *arg) {
    sem_post(arg);
    struct timespec ts = {5, 0};
    return (void *)(long)(nanosleep(&ts, NULL) == -1 && errno == EINTR);
}

static void *forever(void *arg) {
    sem_post(arg);
    for (;;)
        pause();
    return NULL;
}

static void *brief(void *arg) {
    atomic_fetch_add((atomic_int *)arg, 1);
    return NULL;
}

static void *owner_dies(void *arg) {
    pthread_mutex_lock(arg);
    return NULL;
}

int main(void) {
    pthread_t t[THREADS];
    void *ret;

    // A line at a time: a check that hangs is then the one after the last
    // line on the console, instead of nothing at all.
    setvbuf(stdout, NULL, _IOLBF, 0);

    for (long i = 0; i < THREADS; i++)
        if (pthread_create(&t[i], NULL, count, (void *)i) != 0)
            exit(2);
    long locals = 0;
    for (int i = 0; i < THREADS; i++) {
        pthread_join(t[i], &ret);
        locals += (long)ret;
    }
    check("a mutex under contention loses no update", counter == (long)THREADS * ROUNDS);
    check("thread-local storage is per thread", locals == 7 * THREADS + THREADS * (THREADS - 1) / 2 && local == 7);

    for (int i = 0; i < 4; i++)
        pthread_create(&t[i], NULL, consume, NULL);
    long produced = 0;
    for (int i = 1; i <= 5000; i++) {
        pthread_mutex_lock(&lock);
        while (tail - head == 64) {
            pthread_mutex_unlock(&lock);
            sched_yield();
            pthread_mutex_lock(&lock);
        }
        queue[tail++ % 64] = i;
        produced += i;
        pthread_cond_signal(&ready);
        pthread_mutex_unlock(&lock);
    }
    for (int i = 0; i < 4; i++) {
        pthread_mutex_lock(&lock);
        while (tail - head == 64) {
            pthread_mutex_unlock(&lock);
            sched_yield();
            pthread_mutex_lock(&lock);
        }
        queue[tail++ % 64] = -1;
        pthread_cond_broadcast(&ready);
        pthread_mutex_unlock(&lock);
    }
    for (int i = 0; i < 4; i++)
        pthread_join(t[i], NULL);
    check("a condition variable delivers every item once", consumed == produced);

    struct timespec until;
    clock_gettime(CLOCK_REALTIME, &until);
    until.tv_nsec += 20 * 1000 * 1000;
    if (until.tv_nsec >= 1000000000) {
        until.tv_sec++;
        until.tv_nsec -= 1000000000;
    }
    pthread_mutex_lock(&lock);
    int r = pthread_cond_timedwait(&ready, &lock, &until);
    pthread_mutex_unlock(&lock);
    check("a timed wait times out", r == ETIMEDOUT);

    // A signal sent to one thread interrupts that thread's sleep.
    struct sigaction sa = {.sa_handler = on_signal};
    sigaction(SIGUSR1, &sa, NULL);
    sem_t started;
    sem_init(&started, 0, 0);
    pthread_create(&t[0], NULL, sleeper, &started);
    sem_wait(&started);
    usleep(20000);
    check("pthread_kill succeeds", pthread_kill(t[0], SIGUSR1) == 0);
    pthread_join(t[0], &ret);
    check("the signal interrupted that thread's sleep", ret != NULL && handled == 1 && pthread_equal(handled_by, t[0]));

    // Cancellation: glibc sends its own signal to the thread.
    pthread_create(&t[0], NULL, forever, &started);
    sem_wait(&started);
    usleep(10000);
    check("pthread_cancel succeeds", pthread_cancel(t[0]) == 0);
    pthread_join(t[0], &ret);
    check("a cancelled thread ends as cancelled", ret == PTHREAD_CANCELED);

    // A robust mutex whose owner died: the kernel tells the next locker.
    pthread_mutexattr_t attr;
    pthread_mutex_t robust;
    pthread_mutexattr_init(&attr);
    pthread_mutexattr_setrobust(&attr, PTHREAD_MUTEX_ROBUST);
    pthread_mutex_init(&robust, &attr);
    pthread_create(&t[0], NULL, owner_dies, &robust);
    pthread_join(t[0], NULL);
    r = pthread_mutex_lock(&robust);
    check("a robust mutex reports that its owner died", r == EOWNERDEAD);
    pthread_mutex_consistent(&robust);
    pthread_mutex_unlock(&robust);

    // Many short-lived threads.
    atomic_int ran = 0;
    for (int round = 0; round < 50; round++) {
        for (int i = 0; i < 8; i++)
            if (pthread_create(&t[i], NULL, brief, &ran) != 0)
                exit(2);
        for (int i = 0; i < 8; i++)
            pthread_join(t[i], NULL);
    }
    check("400 short-lived threads come and go", ran == 400);

    int ep = epoll_create1(EPOLL_CLOEXEC), ev = eventfd(0, EFD_NONBLOCK);
    struct epoll_event e = {.events = EPOLLIN, .data.u64 = 42}, got;
    check("epoll and eventfd exist", ep >= 0 && ev >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, ev, &e) == 0);
    check("nothing ready yet", epoll_wait(ep, &got, 1, 0) == 0);
    eventfd_write(ev, 3);
    check("the event arrives", epoll_wait(ep, &got, 1, 1000) == 1 && got.data.u64 == 42);

    printf("glibc-threads: ok\n");
    return 0;
}
