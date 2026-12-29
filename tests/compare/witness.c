/* witness.c: programs that work without end, each with one part of the kernel, and check all that it gives them. When the
 * kernel is damaged, they say what was lost: who no longer works, and who was given something wrong. For Linux and Exo-OS.
 *
 *   witness run FOLDER     starts them, then looks at them again and again, each time with a new program
 *   witness look FOLDER    looks once */
#include "calls.h"
enum { CLOCK_1MS, MEMORY, FILES, PIPES, PROGRAMS, SOCKETS, FOLDERS, WITNESSES };
struct witness {
    volatile u64 beats;    /* pieces of work, done and checked */
    volatile u64 refused;  /* calls that the kernel should not have refused */
    volatile u64 wrong;    /* times that something was not what had been put there */
    volatile u64 last;     /* line of this file where it happened */
    volatile u64 kept;     /* number of the last file that is there to stay */
    volatile u64 gap;      /* longest time without an answer, in ns */
    u64 unused[2];
};
static struct witness *all, *own;
/* How many times somebody has looked: at the end of the page that they share. */
static volatile u64 *looks(void) { return (volatile u64 *)all + 511; }
static u8 buf[1 << 18] __attribute__((aligned(4096)));
static char next_[128], kept_[128], state_[128], folder_[128], other_[128], fresh_[128];

static void refused(int where) {
    own->refused++;
    own->last = where;
    nap(1000000);
}
static void wrong(int where) {
    own->wrong++;
    own->last = where;
    nap(1000000);
}
#define NEEDS(x)                                                                                                                           \
    do {                                                                                                                                   \
        if ((i64)(x) < 0) {                                                                                                                \
            refused(__LINE__);                                                                                                             \
            return;                                                                                                                        \
        }                                                                                                                                  \
    } while (0)
#define SAME(x)                                                                                                                            \
    do {                                                                                                                                   \
        if (!(x)) {                                                                                                                        \
            wrong(__LINE__);                                                                                                               \
            return;                                                                                                                        \
        }                                                                                                                                  \
    } while (0)

/* Bytes of file number `n`, and the file itself. */
static u64 size_of(u64 n) { return 8 * (2000 + n % 7 * 700); }
static void fill(u64 n) {
    u64 *words = (u64 *)buf;
    for (u64 i = 0; i < size_of(n) / 8; i++) words[i] = n << 32 | i;
}
/* The number of the file that is in `buf`, or -1: it is not whole. */
static i64 number_of(i64 size) {
    u64 *words = (u64 *)buf, n = words[0] >> 32;
    if (size < 8 || size_of(n) != (u64)size) return -1;
    for (i64 i = 0; i < size / 8; i++)
        if (words[i] != (n << 32 | i)) return -1;
    return n;
}
static i64 write_file(const char *name, u64 n) {
    fill(n);
    i64 f = S3(OPEN, name, 0x241, 0644), size = size_of(n);
    if (f < 0) return f;
    i64 done = S3(WRITE, f, buf, size), saved = S1(FSYNC, f);
    S1(CLOSE, f);
    return done < 0 ? done : done != size ? -5 : saved;
}
static i64 read_file(const char *name) {
    i64 f = S3(OPEN, name, 0, 0);
    if (f < 0) return f;
    memset(buf, 0, sizeof buf);
    i64 size = S3(READ, f, buf, sizeof buf);
    S1(CLOSE, f);
    return size;
}

/* Wakes each millisecond: what a program that answers requests would see. */
static void clock_(void) {
    static u64 last;
    if (!last) last = now();
    nap(1000000);
    u64 t = now();
    SAME(t > last);
    if (t - last > own->gap) own->gap = t - last;
    last = t;
    own->beats++;
}
static void memory(void) {
    static u64 round;
    enum { PAGES = 48 };
    round++;
    u64 *m = (u64 *)S6(MMAP, 0, PAGES * 4096, 3, 0x22, -1, 0);
    NEEDS(m);
    int is_right = 1;
    for (u64 i = 0; i < PAGES; i++) is_right &= m[i * 512 + 7] == 0 && m[i * 512 + 511] == 0;
    for (u64 i = 0; i < PAGES * 512; i += 5) m[i] = round << 20 | i;
    for (u64 i = 0; i < PAGES * 512; i += 5) is_right &= m[i] == (round << 20 | i);
    i64 r = S2(MUNMAP, m, PAGES * 4096);
    SAME(is_right);
    NEEDS(r);
    own->beats++;
}
static void files(void) {
    static u64 n;
    n++;
    NEEDS(write_file(next_, n));
    NEEDS(S2(82, next_, kept_));
    own->kept = n;
    i64 size = read_file(kept_);
    NEEDS(size);
    SAME(number_of(size) == (i64)n);
    own->beats++;
}
/* Two programs that answer each other, by `to` and `from`. */
static void talk(int kind) {
    int a[2], b[2];
    i64 r = kind ? S4(SOCKETPAIR, 1, 1, 0, a) : S1(PIPE, a);
    if (r >= 0 && !kind) r = S1(PIPE, b);
    if (r < 0) return refused(__LINE__);
    int to = kind ? a[0] : a[1], from = kind ? a[0] : b[0], others_from = kind ? a[1] : a[0], others_to = kind ? a[1] : b[1];
    i64 child = S0(FORK);
    if (child < 0) return refused(__LINE__);
    S1(CLOSE, child ? others_from : to);
    S1(CLOSE, child ? others_to : from);
    u64 message[8];
    for (u64 n = 1;; n++) {
        int is_sent = !child;
        if (!child && S3(READ, others_from, message, 64) != 64) die(1);
        if (child) {
            for (int i = 0; i < 8; i++) message[i] = n * 1000 + i;
            is_sent = S3(WRITE, to, message, 64) == 64 && S3(READ, from, message, 64) == 64;
        }
        if (!is_sent) die(2);
        for (int i = 0; i < 8; i++)
            if (message[i] != n * 1000 + i + (child ? 5 : 0)) return wrong(__LINE__), die(3);
        if (child) {
            own->beats++;
            continue;
        }
        for (int i = 0; i < 8; i++) message[i] += 5;
        if (S3(WRITE, others_to, message, 64) != 64) die(4);
    }
}
static void pipes(void) { talk(0); }
static void sockets(void) { talk(1); }
static const char *self;
static i64 new_program(void) {
    i64 child = S0(FORK);
    if (child < 0) return child;
    if (!child) {
        const char *v[] = {self, "nothing", 0}, *e[] = {0};
        S3(EXECVE, self, v, e);
        die(9);
    }
    int status = -1;
    i64 r = S4(WAIT4, child, &status, 0, 0);
    return r < 0 ? r : r != child ? -10 : status == 7 << 8 ? 0 : -1000 - status;
}
static void programs(void) {
    NEEDS(new_program());
    own->beats++;
}
static void folders(void) {
    static u64 round;
    round++;
    u64 stat[18];
    NEEDS(S2(MKDIR, folder_, 0755));
    enum { NONE = -2 };
    i64 is_there = S2(STAT, other_, stat), f = S3(OPEN, other_, 0xc1, 0600), r = f, looked = 0, unlinked = 0;
    if (f >= 0) {
        r = S3(WRITE, f, "0123456789", 1 + round % 10);
        S1(CLOSE, f);
        looked = S2(STAT, other_, stat);
        unlinked = S1(UNLINK, other_);
    }
    i64 gone = S1(84, folder_);
    NEEDS(r);
    /* That a file is not there, when it is, is an answer, and a wrong one. Any other error says that there is no answer. */
    SAME(is_there != 0 && looked != NONE && unlinked != NONE);
    NEEDS(is_there == NONE ? 0 : is_there);
    NEEDS(looked);
    NEEDS(unlinked);
    NEEDS(gone);
    SAME(f < 0 || stat[6] == 1 + round % 10);
    own->beats++;
}
static void (*const works[WITNESSES])(void) = {clock_, memory, files, pipes, programs, sockets, folders};

static void list(const char *what, u64 offset) {
    put(what);
    for (int i = 0; i < WITNESSES; i++) {
        if (i) put(",");
        num(*(u64 *)((u8 *)&all[i] + offset));
    }
}
/* What is there now. This program is new: that it runs is a part of the answer. */
static void look(void) {
    u64 before[WITNESSES], confirmed = all[FILES].kept;
    for (int i = 0; i < WITNESSES; i++) before[i] = all[i].beats;
    i64 size = read_file(kept_), kept = size < 0 ? size : number_of(size) < (i64)confirmed ? -1000 : 0;
    i64 fresh = write_file(fresh_, 77);
    if (!fresh) fresh = (size = read_file(fresh_)) < 0 ? size : number_of(size) == 77 ? S1(UNLINK, fresh_) : -1000;
    i64 started = new_program();
    nap(250000000);
    put("witness: at ");
    num(now() / 1000000);
    put(" works ");
    for (int i = 0; i < WITNESSES; i++) put(all[i].beats != before[i] ? "1" : "0");
    list(" refused ", 8);
    list(" wrong ", 16);
    list(" line ", 24);
    put(" gap ");
    num(all[CLOCK_1MS].gap / 1000);
    put(" kept ");
    num(kept);
    put(" new ");
    num(fresh);
    put(" start ");
    num(started);
    put(" end");
    out();
    all[CLOCK_1MS].gap = 0;
    ++*looks();
}
static void go_on_looking(const char *dir) {
    for (;;) {
        nap(200000000);
        i64 child = S0(FORK);
        if (!child) {
            const char *v[] = {self, "look", dir, 0}, *e[] = {0};
            S3(EXECVE, self, v, e);
            die(9);
        }
        if (child < 0) {
            put("witness: no program starts ");
            num(child);
            out();
            continue;
        }
        S4(WAIT4, child, 0, 0, 0);
    }
}
static void run(const char *dir) {
    for (int i = 0; i < WITNESSES; i++) {
        i64 child = S0(FORK);
        if (child) continue;
        for (own = &all[i];;) works[i]();
    }
    if (!S0(FORK)) {
        /* Another one, for when nobody has looked for 4 s: the one below, or what it has started, was lost. */
        for (u64 last = 0, silent = 0; silent < 4; nap(1000000000)) {
            silent = *looks() == last ? silent + 1 : 0;
            last = *looks();
        }
        put("witness: nobody looked");
        out();
    }
    go_on_looking(dir);
}
/* The first program of the Linux machine. When what it has started is gone, it only looks. */
static void first(void) {
    if (begin_linux()) put("witness: no disk"), out();
    for (const char *what = "run";; what = "look") {
        i64 child = S0(FORK);
        if (!child) {
            const char *v[] = {self, what, "/disk", 0}, *e[] = {0};
            S3(EXECVE, self, v, e);
            die(9);
        }
        while (S4(WAIT4, -1, 0, 0, 0) != child);
        nap(200000000);
    }
}
__attribute__((used)) static void start(u64 *sp) {
    char **argv = (char **)(sp + 1);
    u64 n = sp[0];
    self = argv[0];
    if (n > 1 && same(argv[1], "nothing")) die(7);
    if (S0(GETPID) == 1) first();
    if (n < 3) die(1);
    path(next_, argv[2], "witness.next");
    path(kept_, argv[2], "witness.kept");
    path(state_, argv[2], "witness.state");
    path(fresh_, argv[2], "witness.fresh");
    path(folder_, argv[2], "witness.folder");
    path(other_, folder_, "file");
    int is_run = same(argv[1], "run");
    i64 f = S3(OPEN, state_, is_run ? 0x242 : 2, 0644);
    if (is_run) S2(FTRUNCATE, f, 4096);
    all = (struct witness *)S6(MMAP, 0, 4096, 3, 1, f, 0);
    if (f < 0 || (i64)all < 0) {
        put("witness: no state ");
        num(f < 0 ? f : (i64)all);
        out();
        die(1);
    }
    if (is_run) {
        write_file(kept_, 0);
        run(argv[2]);
    }
    look();
    die(0);
}
__asm__(".globl _start\n_start: mov %rsp, %rdi\n and $-16, %rsp\n call start\n");
