/* calls.h: what the programs that run on Linux and on Exo-OS have in common. No library: only system calls, whose numbers
 * are the same. */
typedef unsigned long u64;
typedef long i64;
typedef unsigned int u32;
typedef unsigned char u8;
static inline i64 sc(i64 n, u64 a, u64 b, u64 c, u64 d, u64 e, u64 f) {
    register u64 r10 __asm__("r10") = d;
    register u64 r8 __asm__("r8") = e;
    register u64 r9 __asm__("r9") = f;
    i64 r;
    __asm__ volatile("syscall" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
    return r;
}
#define S0(n) sc(n, 0, 0, 0, 0, 0, 0)
#define S1(n, a) sc(n, (u64)(a), 0, 0, 0, 0, 0)
#define S2(n, a, b) sc(n, (u64)(a), (u64)(b), 0, 0, 0, 0)
#define S3(n, a, b, c) sc(n, (u64)(a), (u64)(b), (u64)(c), 0, 0, 0)
#define S4(n, a, b, c, d) sc(n, (u64)(a), (u64)(b), (u64)(c), (u64)(d), 0, 0)
#define S6(n, a, b, c, d, e, f) sc(n, (u64)(a), (u64)(b), (u64)(c), (u64)(d), (u64)(e), (u64)(f))
enum {
    READ = 0,
    WRITE = 1,
    OPEN = 2,
    CLOSE = 3,
    STAT = 4,
    POLL = 7,
    LSEEK = 8,
    MMAP = 9,
    MUNMAP = 11,
    SIGACTION = 13,
    SIGRETURN = 15,
    PREAD = 17,
    PWRITE = 18,
    PIPE = 22,
    YIELD = 24,
    NANOSLEEP = 35,
    GETPID = 39,
    SOCKET = 41,
    CONNECT = 42,
    ACCEPT = 43,
    BIND = 49,
    LISTEN = 50,
    GETSOCKNAME = 51,
    SOCKETPAIR = 53,
    SETSOCKOPT = 54,
    FORK = 57,
    EXECVE = 59,
    EXIT = 60,
    WAIT4 = 61,
    KILL = 62,
    FSYNC = 74,
    FTRUNCATE = 77,
    MKDIR = 83,
    UNLINK = 87,
    MOUNT = 165,
    REBOOT = 169,
    FUTEX = 202,
    SETAFFINITY = 203,
    CLOCK = 228,
    EXIT_GROUP = 231
};
void *memset(void *d, int c, u64 n) {
    __asm__ volatile("rep stosb" : "+D"(d), "+c"(n) : "a"(c) : "memory");
    return d;
}
void *memcpy(void *d, const void *s, u64 n) {
    void *r = d;
    __asm__ volatile("rep movsb" : "+D"(d), "+S"(s), "+c"(n)::"memory");
    return r;
}
__attribute__((unused)) static u64 len(const char *s) {
    u64 n = 0;
    while (s[n]) n++;
    return n;
}
static int same(const char *a, const char *b) {
    while (*a && *a == *b) a++, b++;
    return *a == *b;
}
__attribute__((unused)) static u64 tsc(void) {
    u32 a, d;
    __asm__ volatile("rdtsc" : "=a"(a), "=d"(d));
    return (u64)d << 32 | a;
}
static u64 now(void) {
    u64 t[2];
    S2(CLOCK, 1, t);
    return t[0] * 1000000000ul + t[1];
}
static char line[256];
static u64 at;
static void put(const char *s) {
    while (*s && at < 250) line[at++] = *s++;
}
static void num(i64 v) {
    char b[24];
    int i = 24;
    u64 u = v < 0 ? -v : v;
    if (v < 0) put("-");
    do b[--i] = '0' + u % 10;
    while (u /= 10);
    while (i < 24) line[at++] = b[i++];
}
static void out(void) {
    put("\n");
    S3(WRITE, 1, line, at);
    at = 0;
}
static void nap(u64 ns) {
    u64 t[2] = {ns / 1000000000ul, ns % 1000000000ul};
    S2(NANOSLEEP, t, 0);
}
static void die(int s) {
    S1(EXIT_GROUP, s);
    for (;;);
}
static void path(char *to, const char *dir, const char *leaf) {
    u64 n = 0;
    while (*dir) to[n++] = *dir++;
    to[n++] = '/';
    while (*leaf) to[n++] = *leaf++;
    to[n] = 0;
}
/* What the first program of a Linux machine needs. The disk is in /disk. */
static i64 begin_linux(void) {
    static const char *dirs[] = {"/dev", "/proc", "/tmp", "/disk"};
    for (int i = 0; i < 4; i++) S2(MKDIR, dirs[i], 0755);
    S6(MOUNT, "devtmpfs", "/dev", "devtmpfs", 0, 0, 0);
    S6(MOUNT, "proc", "/proc", "proc", 0, 0, 0);
    S6(MOUNT, "tmpfs", "/tmp", "tmpfs", 0, 0, 0);
    int c = S2(OPEN, "/dev/console", 2);
    for (int i = 0; i < 3; i++) S2(33, c, i);
    { /* `lo` */
        struct {
            char n[16];
            short fl;
            char z[22];
        } q = {"lo", 0x41, {0}};
        int s = S3(SOCKET, 2, 2, 0);
        S3(16, s, 0x8914, &q);
        S1(CLOSE, s);
    }
    return S6(MOUNT, "/dev/vda", "/disk", "ext4", 0, 0, 0);
}
/* The end of a Linux machine. */
__attribute__((unused)) static void turn_off(void) {
    S0(162);
    S4(REBOOT, 0xfee1dead, 672274793, 0x4321fedc, 0);
}
