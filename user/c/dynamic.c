/*
 * A program that is not complete by itself: linked against the shared C
 * library, as nearly every Linux binary is. The kernel maps the dynamic
 * loader the program names, and the loader maps the rest.
 *
 * With the argument "fork" it also makes a copy of itself the way the C
 * library does (clone with the child's thread identifier set and cleared),
 * and waits for it.
 */
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static __thread int tls_value = 41;

static void *worker(void *arg)
{
    tls_value += 1;
    return (void *)(long)(tls_value + *(int *)arg);
}

int main(int argc, char **argv)
{
    printf("dynamic: main runs, with %d arguments\n", argc - 1);

    /* Thread-local storage set up by the loader, and a thread. */
    int add = 100;
    pthread_t thread;
    void *result;
    if (pthread_create(&thread, NULL, worker, &add) != 0 ||
        pthread_join(thread, &result) != 0 || (long)result != 142 ||
        tls_value != 41) {
        printf("FAIL: thread: %ld, tls %d\n", (long)result, tls_value);
        return 1;
    }
    printf("dynamic: a thread ran with its own thread-local storage\n");

    /* A library found and mapped while the program runs. */
    void *libm = dlopen("libm.so.6", RTLD_NOW);
    double (*square_root)(double) = libm ? dlsym(libm, "sqrt") : NULL;
    if (!square_root || square_root(1764.0) != 42.0) {
        printf("FAIL: dlopen: %s\n", libm ? "no sqrt" : dlerror());
        return 2;
    }
    printf("dynamic: a library opened at run time answers\n");

    if (argc > 1 && strcmp(argv[1], "fork") == 0) {
        int fds[2];
        if (pipe(fds) != 0)
            return 3;
        /* What stdio holds would be written by both. */
        fflush(stdout);
        pid_t child = fork();
        if (child == 0) {
            pid_t me = getpid();
            if (write(fds[1], &me, sizeof me) != sizeof me)
                _exit(4);
            /* The C library's own state must be the copy's: stdio, the heap. */
            char *text = malloc(64);
            snprintf(text, 64, "dynamic: the copy is process %d\n", (int)me);
            fputs(text, stdout);
            fflush(stdout);
            _exit(9);
        }
        pid_t said = 0;
        int status = 0;
        if (child < 0 || read(fds[0], &said, sizeof said) != sizeof said ||
            said != child || waitpid(child, &status, 0) != child ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 9) {
            printf("FAIL: fork: child %d said %d status %x errno %d\n",
                   (int)child, (int)said, status, errno);
            return 4;
        }
        printf("dynamic: fork made a copy and waited for it\n");
    }
    printf("dynamic: ok\n");
    return 0;
}
