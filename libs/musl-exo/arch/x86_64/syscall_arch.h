#define __SYSCALL_LL_E(x) (x)
#define __SYSCALL_LL_O(x) (x)

static __inline long __syscall0(long n)
{
	unsigned long ret;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n) : "rcx", "r11", "memory");
	return ret;
}

static __inline long __syscall1(long n, long a1)
{
	unsigned long ret;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n), "D"(a1) : "rcx", "r11", "memory");
	return ret;
}

static __inline long __syscall2(long n, long a1, long a2)
{
	unsigned long ret;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2)
						  : "rcx", "r11", "memory");
	return ret;
}

static __inline long __syscall3(long n, long a1, long a2, long a3)
{
	unsigned long ret;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2),
						  "d"(a3) : "rcx", "r11", "memory");
	return ret;
}

static __inline long __syscall4(long n, long a1, long a2, long a3, long a4)
{
	unsigned long ret;
	register long r10 __asm__("r10") = a4;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2),
						  "d"(a3), "r"(r10): "rcx", "r11", "memory");
	return ret;
}

static __inline long __syscall5(long n, long a1, long a2, long a3, long a4, long a5)
{
	unsigned long ret;
	register long r10 __asm__("r10") = a4;
	register long r8 __asm__("r8") = a5;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2),
						  "d"(a3), "r"(r10), "r"(r8) : "rcx", "r11", "memory");
	return ret;
}

static __inline long __syscall6(long n, long a1, long a2, long a3, long a4, long a5, long a6)
{
	unsigned long ret;
	register long r10 __asm__("r10") = a4;
	register long r8 __asm__("r8") = a5;
	register long r9 __asm__("r9") = a6;
	__asm__ __volatile__ ("syscall" : "=a"(ret) : "a"(n), "D"(a1), "S"(a2),
						  "d"(a3), "r"(r10), "r"(r8), "r"(r9) : "rcx", "r11", "memory");
	return ret;
}

#define VDSO_USEFUL
/* Exo-OS: VDSO symbols exported by the Exo-OS kernel */
#define VDSO_CGT_SYM "__exo_vdso_clock_gettime"
#define VDSO_CGT_VER "EXO_OS_1.0"
#define VDSO_GETCPU_SYM "__exo_vdso_getcpu"
#define VDSO_GETCPU_VER "EXO_OS_1.0"

#define IPC_64 0

/* ── Exo-OS: syscall number overrides (LIB-01) ─────────────────────────────
 * These #undef/#define directives are applied HERE, after bits/syscall.h has
 * defined the standard Linux numbers. Only syscalls incompatible with ExoFS
 * are redirected to the combined Ring0 handler.
 *
 * BUG-01 fix: open()/openat() → SYS_EXOFS_OPEN_BY_PATH (519)
 *   musl sends: syscall(519, path_ptr, flags, mode)
 *   Ring0 kernel: atomic path_resolve() + object_open()
 *
 * BUG-02 fix: getdents/getdents64 → SYS_EXOFS_READDIR (520)
 *   Returns: struct linux_dirent64 (compatible with 64-bit musl x86_64)
 * ─────────────────────────────────────────────────────────────── */

/* PHASE-3 FIX: the 519/520 overrides have been removed.
 *  - openat(dirfd, path, flags, mode) takes 4 arguments; SYS_EXOFS_OPEN_BY_PATH (519)
 *    only takes 3 (path, flags, mode) and broke all openat() callers.
 *  - The kernel routes SYS_OPEN(2), SYS_CREAT(85), SYS_OPENAT(257), SYS_GETDENTS(78),
 *    and SYS_GETDENTS64(217) to fs_bridge (standard struct linux_dirent64).
 * musl therefore uses the real Linux x86_64 numbers (see bits/syscall.h.in). */
