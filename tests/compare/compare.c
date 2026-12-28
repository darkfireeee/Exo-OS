/* cmp.c: the same program for Linux and Exo-OS. No library: only system calls, whose numbers are the same.
 * Times are read from the TSC: with `qemu -icount shift=0` it counts the instructions of the machine. */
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
static u64 len(const char *s) {
    u64 n = 0;
    while (s[n]) n++;
    return n;
}
static int same(const char *a, const char *b) {
    while (*a && *a == *b) a++, b++;
    return *a == *b;
}
static u64 tsc(void) {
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
static void fail(const char *what, i64 r) {
    put("cmp: ");
    put(what);
    put(": FAILED ");
    num(r);
    out();
}
static u64 per_us = 0; /* ticks of the TSC in a microsecond */
static void nap(u64 ns) {
    u64 t[2] = {ns / 1000000000ul, ns % 1000000000ul};
    S2(NANOSLEEP, t, 0);
}
/* Runs `body` n times, five rounds: the best round is told, in ns. */
#define BENCH(name, n, ...)                                                                                                                \
    do {                                                                                                                                   \
        u64 best = ~0ul;                                                                                                                   \
        i64 bad = 0;                                                                                                                       \
        for (int round_ = 0; round_ < 5 && !bad; round_++) {                                                                               \
            u64 b_ = tsc();                                                                                                                \
            for (u64 i = 0; i < (n); i++) { __VA_ARGS__; }                                                                                 \
            u64 t_ = tsc() - b_;                                                                                                           \
            if (t_ < best) best = t_;                                                                                                      \
        }                                                                                                                                  \
        if (bad)                                                                                                                           \
            fail(name, bad);                                                                                                               \
        else {                                                                                                                             \
            put("cmp: ");                                                                                                                  \
            put(name);                                                                                                                     \
            put(": ");                                                                                                                     \
            num(best * 1000 / per_us / (n));                                                                                               \
            put(" ns");                                                                                                                    \
            out();                                                                                                                         \
        }                                                                                                                                  \
    } while (0)
#define OK(x)                                                                                                                              \
    do {                                                                                                                                   \
        i64 r_ = (x);                                                                                                                      \
        if (r_ < 0) {                                                                                                                      \
            bad = r_;                                                                                                                      \
            break;                                                                                                                         \
        }                                                                                                                                  \
    } while (0)
static u8 buf[1 << 20] __attribute__((aligned(4096)));
static volatile u64 sink;
static char name1[128], name2[128];
static u64 *shared;
__asm__(".globl restore\nrestore: mov $15, %eax\n syscall\n");
void restore(void);
static volatile u64 caught;
static void handler(int s) { caught++; }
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

static void round_trips(const char *what, int kind, u64 n) {
    int a[2], b[2];
    i64 r;
    if (kind == 0) {
        r = S1(PIPE, a);
        if (!r) r = S1(PIPE, b);
    } else {
        r = S4(SOCKETPAIR, 1, 1, 0, a);
        b[0] = a[0];
        b[1] = a[1];
    }
    if (r) {
        fail(what, r);
        return;
    }
    int in = kind ? a[1] : a[0], back = kind ? a[1] : b[1], give = kind ? a[0] : a[1], take = kind ? a[0] : b[0];
    i64 p = S0(FORK);
    u8 x = 1;
    if (!p) {
        while (S3(READ, in, &x, 1) == 1 && x) S3(WRITE, back, &x, 1);
        die(0);
    }
    for (int i = 0; i < 50; i++) {
        S3(WRITE, give, &x, 1);
        S3(READ, take, &x, 1);
    }
    BENCH(what, n, {
        x = 1;
        OK(S3(WRITE, give, &x, 1));
        OK(S3(READ, take, &x, 1));
    });
    x = 0;
    S3(WRITE, give, &x, 1);
    S4(WAIT4, p, 0, 0, 0);
    S1(CLOSE, a[0]);
    S1(CLOSE, a[1]);
    if (!kind) {
        S1(CLOSE, b[0]);
        S1(CLOSE, b[1]);
    }
}
static void futexes(u64 n) {
    volatile u32 *w = (u32 *)shared;
    *w = 0;
    i64 p = S0(FORK);
    if (!p) {
        for (;;) {
            while (*w == 0) S6(FUTEX, w, 0, 0, 0, 0, 0);
            if (*w == 2) die(0);
            *w = 0;
            S6(FUTEX, w, 1, 1, 0, 0, 0);
        }
    }
    BENCH("futex, there and back", n, {
        *w = 1;
        OK(S6(FUTEX, w, 1, 1, 0, 0, 0));
        while (*w == 1) S6(FUTEX, w, 0, 1, 0, 0, 0);
    });
    *w = 2;
    S6(FUTEX, w, 1, 1, 0, 0, 0);
    S4(WAIT4, p, 0, 0, 0);
}
static void flow(const char *what, int is_tcp, u64 mib) {
    int f[2];
    i64 r;
    int listener = -1;
    struct {
        unsigned short fam, port;
        u32 ip;
        u8 z[8];
    } sa = {2, 0, 0x0100007f, {0}};
    u32 sl = 16;
    if (is_tcp) {
        listener = S3(SOCKET, 2, 1, 0);
        r = listener < 0 ? listener : S3(BIND, listener, &sa, 16);
        if (!r) r = S2(LISTEN, listener, 4);
        if (!r) r = S3(GETSOCKNAME, listener, &sa, &sl);
    } else
        r = S1(PIPE, f);
    if (r) {
        fail(what, r);
        return;
    }
    i64 p = S0(FORK);
    int one = 1;
    if (!p) {
        int o = is_tcp ? (int)S3(SOCKET, 2, 1, 0) : f[1];
        if (is_tcp) {
            if (S3(CONNECT, o, &sa, 16)) die(1);
            S6(SETSOCKOPT, o, 6, 1, &one, 4, 0);
            u8 x;
            for (int i = 0; i < 1000; i++) {
                if (S3(READ, o, &x, 1) != 1) die(2);
                S3(WRITE, o, &x, 1);
            }
        }
        for (u64 left = mib << 20; left;) {
            i64 w = S3(WRITE, o, buf, left < 65536 ? left : 65536);
            if (w <= 0) die(3);
            left -= w;
        }
        S1(CLOSE, o);
        die(0);
    }
    int in = is_tcp ? (int)S3(ACCEPT, listener, 0, 0) : f[0];
    if (!is_tcp) S1(CLOSE, f[1]);
    if (in < 0) {
        fail(what, in);
        return;
    }
    if (is_tcp) {
        S6(SETSOCKOPT, in, 6, 1, &one, 4, 0);
        u8 x = 1;
        BENCH("TCP on the machine itself, there and back", 200, {
            OK(S3(WRITE, in, &x, 1));
            OK(S3(READ, in, &x, 1));
        });
    }
    u64 b = tsc(), got = 0;
    while (got < mib << 20) {
        i64 n = S3(READ, in, buf + 65536, 65536);
        if (n <= 0) {
            fail(what, n);
            break;
        }
        got += n;
    }
    u64 t = tsc() - b;
    put("cmp: ");
    put(what);
    put(": ");
    num(got * per_us / t * 1000000 >> 20);
    put(" MiB/s");
    out();
    S1(CLOSE, in);
    if (is_tcp) S1(CLOSE, listener);
    S4(WAIT4, p, 0, 0, 0);
}
static void single(const char *self, const char *dir) {
    int zero = S2(OPEN, "/dev/zero", 0), null = S2(OPEN, "/dev/null", 1);
    BENCH("control: a computation", 200000, { sink = sink * 31 + i; });
    BENCH("control: 1 MiB of its own memory", 20, { memset(buf, (int)i, sizeof buf); });
    BENCH("getpid", 20000, OK(S0(GETPID)));
    BENCH("read of 1 byte, /dev/zero", 10000, OK(S3(READ, zero, buf, 1)));
    BENCH("write of 1 byte, /dev/null", 10000, OK(S3(WRITE, null, buf, 1)));
    BENCH("sched_yield, nobody else", 10000, OK(S0(YIELD)));
    {
        struct {
            void *h;
            u64 f;
            void *r;
            u64 m;
        } a = {(void *)handler, 0x04000000, (void *)restore, 0};
        S4(SIGACTION, 10, &a, 0, 8);
        i64 me = S0(GETPID);
        BENCH("signal to itself, with its handler", 2000, OK(S2(KILL, me, 10)));
        if (!caught) fail("signals caught", 0);
    }
    round_trips("pipe, there and back", 0, 2000);
    round_trips("local socket, there and back", 1, 2000);
    futexes(2000);
    BENCH("fork, end and wait", 100, {
        i64 p = S0(FORK);
        OK(p);
        if (!p) die(0);
        OK(S4(WAIT4, p, 0, 0, 0));
    });
    BENCH("fork, execve, end and wait", 100, {
        i64 p = S0(FORK);
        OK(p);
        if (!p) {
            const char *v[] = {self, "nothing", 0}, *e[] = {0};
            S3(EXECVE, self, v, e);
            die(9);
        }
        u32 st = 0;
        OK(S4(WAIT4, p, &st, 0, 0));
        if (st) {
            bad = -(i64)st;
            break;
        }
    });
    BENCH("mmap and munmap of 1 MiB, not used", 1000, {
        i64 m = S6(MMAP, 0, 1 << 20, 3, 0x22, -1, 0);
        OK(m);
        OK(S2(MUNMAP, m, 1 << 20));
    });
    BENCH("1024 new pages", 10, {
        i64 m = S6(MMAP, 0, 4 << 20, 3, 0x22, -1, 0);
        OK(m);
        S3(28, m, 4 << 20, 15);
        for (u64 k = 0; k < 4 << 20; k += 4096) *(volatile u8 *)(m + k) = 1;
        OK(S2(MUNMAP, m, 4 << 20));
    });
    BENCH("1024 new pages, large ones allowed", 10, {
        i64 m = S6(MMAP, 0, 4 << 20, 3, 0x22, -1, 0);
        OK(m);
        for (u64 k = 0; k < 4 << 20; k += 4096) *(volatile u8 *)(m + k) = 1;
        OK(S2(MUNMAP, m, 4 << 20));
    });
    {
        u32 pf[2] = {(u32)zero, 1};
        BENCH("poll of 1 file", 5000, OK(S3(POLL, pf, 1, 0)));
    }
    path(name1, dir, "cmp.tmp");
    path(name2, dir, "cmp.new");
    memset(buf, 0x5A, sizeof buf);
    for (u64 k = 0; k < sizeof buf; k += 8) *(u64 *)(buf + k) = k * 0x9E3779B97F4A7C15ul;
    int f = S3(OPEN, name1, 0102 | 01000, 0600);
    if (f < 0) {
        fail(name1, f);
        return;
    }
    for (int i = 0; i < 8; i++) S4(PWRITE, f, buf, sizeof buf, (u64)i << 20);
    BENCH("stat", 3000, OK(S2(STAT, name1, buf + 4096)));
    BENCH("open and close", 2000, {
        i64 g = S2(OPEN, name1, 0);
        OK(g);
        OK(S1(CLOSE, g));
    });
    BENCH("read of 4 KiB already in memory", 3000, OK(S4(PREAD, f, buf, 4096, (i & 1023) * 4096)));
    BENCH("read of 1 MiB already in memory", 20, OK(S4(PREAD, f, buf, 1 << 20, (i & 7) << 20)));
    BENCH("write of 4 KiB", 3000, OK(S4(PWRITE, f, buf, 4096, (i & 1023) * 4096)));
    BENCH("new file of 4 KiB, then removed", 300, {
        i64 g = S3(OPEN, name2, 0102 | 01000, 0600);
        OK(g);
        OK(S3(WRITE, g, buf, 4096));
        OK(S1(CLOSE, g));
        OK(S1(UNLINK, name2));
    });
    S1(FSYNC, f);
    BENCH("write of 4 KiB and fsync", 10, {
        OK(S4(PWRITE, f, buf, 4096, i * 4096));
        OK(S1(FSYNC, f));
    });
    S1(CLOSE, f);
    S1(UNLINK, name1);
    flow("pipe, a flow", 0, 16);
    flow("TCP on the machine itself, a flow", 1, 16);
}
/* A folder with `n` files, as on a server: what its size costs. */
static void crowd(const char *dir, int n) {
    char leaf[16] = "cmp.d/f00000";
    path(name1, dir, "cmp.d");
    S2(MKDIR, name1, 0700);
    u64 b = tsc();
    for (int i = 0; i < n; i++) {
        for (int k = 0, v = i; k < 5; k++, v /= 10) leaf[11 - k] = '0' + v % 10;
        path(name1, dir, leaf);
        i64 g = S3(OPEN, name1, 0102 | 01000, 0600);
        if (g < 0) {
            fail("many files", g);
            return;
        }
        S1(CLOSE, g);
    }
    put("cmp: a file among ");
    num(n);
    put(", made one after the other: ");
    num((tsc() - b) * 1000 / per_us / n);
    put(" ns");
    out();
    path(name1, dir, "cmp.d/f00007");
    path(name2, dir, "cmp.d/new");
    BENCH("stat in this folder", 300, OK(S2(STAT, name1, buf + 4096)));
    BENCH("open and close in this folder", 300, {
        i64 g = S2(OPEN, name1, 0);
        OK(g);
        OK(S1(CLOSE, g));
    });
    BENCH("new file in this folder, then removed", 30, {
        i64 g = S3(OPEN, name2, 0102 | 01000, 0600);
        OK(g);
        OK(S1(CLOSE, g));
        OK(S1(UNLINK, name2));
    });
    path(name1, dir, "cmp.d");
    BENCH("list of this folder", 5, {
        i64 g = S2(OPEN, name1, 0200000);
        OK(g);
        i64 r;
        while ((r = S3(217, g, buf, 32768)) > 0);
        OK(r);
        OK(S1(CLOSE, g));
    });
}
static void loop(const char *what, const char *dir) {
    per_us = 1000;
    path(name1, dir, "cmp.tmp");
    path(name2, dir, "cmp.new");
    int f = S3(OPEN, name1, 0102, 0600);
    for (int i = 0; i < 8; i++) S4(PWRITE, f, buf, sizeof buf, (u64)i << 20);
    int zero = S2(OPEN, "/dev/zero", 0);
    for (u64 i = 0;; i++) {
        if (same(what, "stat"))
            S2(STAT, name1, buf);
        else if (same(what, "open"))
            S1(CLOSE, S2(OPEN, name1, 0));
        else if (same(what, "write"))
            S4(PWRITE, f, buf, 4096, (i & 1023) * 4096);
        else if (same(what, "new")) {
            i64 g = S3(OPEN, name2, 0102 | 01000, 0600);
            S3(WRITE, g, buf, 4096);
            S1(CLOSE, g);
            S1(UNLINK, name2);
        } else if (same(what, "zero"))
            S3(READ, zero, buf, 1);
        else if (same(what, "fsync")) {
            S4(PWRITE, f, buf, 4096, 0);
            S1(FSYNC, f);
        } else if (same(what, "pages")) {
            i64 m = S6(MMAP, 0, 4 << 20, 3, 0x22, -1, 0);
            for (u64 k = 0; k < 4 << 20; k += 4096) *(volatile u8 *)(m + k) = 1;
            S2(MUNMAP, m, 4 << 20);
        } else if (same(what, "tcp"))
            flow("TCP on the machine itself, a flow", 1, 64);
        else if (same(what, "fork")) {
            i64 c = S0(FORK);
            if (!c) die(0);
            S4(WAIT4, c, 0, 0, 0);
        } else if (same(what, "exec")) {
            i64 c = S0(FORK);
            if (!c) {
                const char *v[] = {"/bin/cmp", "nothing", 0}, *e[] = {0};
                S3(EXECVE, "/bin/cmp", v, e);
                die(9);
            }
            S4(WAIT4, c, 0, 0, 0);
        } else
            die(1);
    }
}
/* `n` programs that do the same thing, each on its processor: how much is done in all. */
static void several(const char *dir) {
    const char *names[] = {"computation", "getpid", "new pages", "read of 4 KiB in memory", "fork and wait", "pipes", "stat", "open and close"};
    for (int what = 0; what < 8; what++) {
        u64 first = 0;
        for (int n = 1; n <= 4; n *= 2) {
            volatile u64 *s = shared;
            for (int i = 0; i < 16; i++) s[i] = 0;
            i64 pid[4];
            for (int k = 0; k < n; k++)
                if (!(pid[k] = S0(FORK))) {
                    u64 mask = 1ul << k;
                    S3(SETAFFINITY, 0, 8, &mask);
                    char leaf[8] = "cmp.p0";
                    leaf[5] += k;
                    path(name1, dir, leaf);
                    int f = -1, p[2];
                    if (what == 3 || what > 5) {
                        f = S3(OPEN, name1, 0102 | 01000, 0600);
                        S3(WRITE, f, buf, sizeof buf);
                    }
                    if (what == 5) S1(PIPE, p);
                    __sync_fetch_and_add(&s[0], 1);
                    while (!s[1]);
                    u64 done = 0;
                    while (!s[2]) {
                        switch (what) {
                        case 0:
                            for (int i = 0; i < 20000; i++) sink = sink * 31 + i;
                            done++;
                            break;
                        case 1:
                            for (int i = 0; i < 100; i++) S0(GETPID);
                            done += 100;
                            break;
                        case 2: {
                            i64 m = S6(MMAP, 0, 1 << 20, 3, 0x22, -1, 0);
                            S3(28, m, 1 << 20, 15);
                            for (u64 q = 0; q < 1 << 20; q += 4096) *(volatile u8 *)(m + q) = 1;
                            S2(MUNMAP, m, 1 << 20);
                            done += 256;
                            break;
                        }
                        case 3:
                            for (int i = 0; i < 100; i++) S4(PREAD, f, buf, 4096, (i & 255) * 4096);
                            done += 100;
                            break;
                        case 4: {
                            i64 c = S0(FORK);
                            if (!c) die(0);
                            S4(WAIT4, c, 0, 0, 0);
                            done++;
                            break;
                        }
                        case 6:
                            for (int i = 0; i < 100; i++) S2(STAT, name1, buf + 4096);
                            done += 100;
                            break;
                        case 7:
                            for (int i = 0; i < 100; i++) S1(CLOSE, S2(OPEN, name1, 0));
                            done += 100;
                            break;
                        default:
                            for (int i = 0; i < 100; i++) {
                                S3(WRITE, p[1], buf, 64);
                                S3(READ, p[0], buf, 64);
                            }
                            done += 100;
                        }
                    }
                    s[4 + k] = done;
                    if (f >= 0) {
                        S1(CLOSE, f);
                        S1(UNLINK, name1);
                    }
                    die(0);
                }
            while (s[0] < (u64)n) nap(1000000);
            u64 b = now();
            s[1] = 1;
            nap(1000000000);
            s[2] = 1;
            u64 t = now() - b;
            u64 sum = 0;
            for (int k = 0; k < n; k++) S4(WAIT4, pid[k], 0, 0, 0);
            for (int k = 0; k < n; k++) sum += s[4 + k];
            u64 rate = sum * 1000000 / (t / 1000);
            if (n == 1) first = rate;
            put("cmp: several: ");
            put(names[what]);
            put(": ");
            num(n);
            put(" processors: ");
            num(rate);
            put(" a second, x");
            num(first ? rate * 100 / first : 0);
            put(" %");
            out();
        }
    }
}
/* One program asks for much in one call, while 8 others count how long nothing happens for them. */
static void held(const char *dir) {
    const char *names[] = {"nothing", "256 MiB of /dev/zero", "32 MiB of /dev/urandom", "256 MiB given back"};
    int zero = S2(OPEN, "/dev/zero", 0), rnd = S2(OPEN, "/dev/urandom", 0);
    for (int what = 0; what < 4; what++) {
        volatile u64 *s = shared;
        for (int i = 0; i < 32; i++) s[i] = 0;
        i64 pid[8];
        u64 size = what == 2 ? 32ul << 20 : 256ul << 20;
        i64 m = S6(MMAP, 0, size, 3, 0x22, -1, 0);
        if (m < 0) {
            fail("mmap", m);
            return;
        }
        for (int k = 0; k < 8; k++)
            if (!(pid[k] = S0(FORK))) {
                u64 last = tsc();
                while (!s[2]) {
                    if (k & 1) nap(50000);
                    u64 t = tsc();
                    if (s[1] && t - last > s[8 + k]) s[8 + k] = t - last;
                    last = t;
                }
                die(0);
            }
        if (what)
            for (u64 k = 0; k < size; k += 4096) *(volatile u8 *)(m + k) = 1;
        nap(500000000);
        s[1] = 1;
        u64 b = tsc();
        i64 r = 0;
        if (what == 0) nap(500000000);
        if (what == 1) r = S3(READ, zero, m, size);
        if (what == 2) r = S3(READ, rnd, m, size);
        if (what == 3) r = S2(MUNMAP, m, size);
        u64 t = tsc() - b;
        nap(20000000);
        s[2] = 1;
        u64 worst = 0;
        for (int k = 0; k < 8; k++) {
            S4(WAIT4, pid[k], 0, 0, 0);
            if (s[8 + k] > worst) worst = s[8 + k];
        }
        if (r < 0) fail(names[what], r);
        if (what != 3) S2(MUNMAP, m, size);
        put("cmp: long call: ");
        put(names[what]);
        put(": ");
        num(t / per_us / 1000);
        put(" ms, the others wait ");
        num(worst / per_us);
        put(" us at most");
        out();
    }
}
static void run(const char *self, const char *what, const char *dir) {
    shared = (u64 *)S6(MMAP, 0, 4096, 3, 0x21, -1, 0);
    u64 b = now(), t = tsc();
    while (now() - b < 50000000);
    per_us = (tsc() - t) * 1000 / (now() - b);
    put("cmp: TSC ");
    num(per_us);
    put(" MHz, ");
    put(what);
    put(" in ");
    put(dir);
    out();
    if (same(what, "single")) single(self, dir);
    if (same(what, "several")) several(dir);
    if (same(what, "held")) held(dir);
    if (same(what, "crowd")) crowd(dir, 1000);
    put("cmp: end of ");
    put(what);
    out();
}
/* The first program of the Linux machine. */
static void first(char **argv) {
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
    i64 r = S6(MOUNT, "/dev/vda", "/disk", "ext4", 0, 0, 0);
    if (r) fail("mount", r);
    for (char **a = argv + 1; *a; a++) {
        i64 p = S0(FORK);
        if (!p) {
            int l = (*a)[0] == 'l' && (*a)[4] == ':';
            const char *v[] = {"/init", l ? "loop" : *a, l ? *a + 5 : "/disk", 0} /* "loop:" */, *e[] = {0};
            S3(EXECVE, "/init", v, e);
            die(9);
        }
        S4(WAIT4, p, 0, 0, 0);
    }
    put("cmp: over");
    out();
    S0(162);
    S4(REBOOT, 0xfee1dead, 672274793, 0x4321fedc, 0);
}
__attribute__((used)) static void start(u64 *sp) {
    char **argv = (char **)(sp + 1);
    u64 n = sp[0];
    if (n > 1 && same(argv[1], "nothing")) die(0);
    if (n > 2 && same(argv[1], "loop")) loop(argv[2], S2(STAT, "/disk", buf) ? "/root" : "/disk");
    if (S0(GETPID) == 1)
        first(argv);
    else if (n > 2)
        run(argv[0], argv[1], argv[2]);
    die(0);
}
__asm__(".globl _start\n_start: mov %rsp, %rdi\n and $-16, %rsp\n call start\n");
