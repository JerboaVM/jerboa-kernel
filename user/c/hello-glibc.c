/*
 * Hello world on glibc, statically linked: the C library most Linux
 * binaries are built against, and the one that asks the most of the kernel
 * before main() runs (TLS setup, IRELATIVE relocations chosen from the
 * hardware capabilities, stdio buffers from the heap).
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static __thread int tls_value = 41;

int main(int argc, char **argv)
{
    printf("Hello from user mode (C on glibc)\n");
    for (int i = 0; i < argc; i++)
        printf("arg %d: %s\n", i, argv[i]);
    const char *greeting = getenv("GREETING");
    if (greeting)
        printf("GREETING=%s\n", greeting);

    /* The heap, small and large (the large one comes from mmap). */
    size_t big_len = 8u << 20;
    char *small = malloc(100), *big = malloc(big_len);
    if (!small || !big) {
        printf("FAIL: malloc: %s\n", strerror(errno));
        return 100;
    }
    memset(big, 0x5a, big_len);
    snprintf(small, 100, "%d %.3f", ++tls_value, 2.5 * 1.5);
    if (strcmp(small, "42 3.750") != 0 || big[big_len - 1] != 0x5a) {
        printf("FAIL: got \"%s\"\n", small);
        return 101;
    }
    free(big);
    free(small);
    printf("glibc: ok\n");
    return argc - 1;
}
