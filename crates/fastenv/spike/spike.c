/*
 * Throwaway proof code for the rootless fastenv design. Spike only.
 *
 * Nothing here is product code. It does not link into crates/fastenv/src
 * and no Cargo target builds it. Each subcommand prints one line per
 * measured step as key=value pairs, so run.sh and test.sh can grep them.
 *
 *   spike reflink  <dir> <mib>             reflink attempt, then copy and verify
 *   spike confine  --ro DIR --rw DIR -- CMD  no_new_privs, Landlock, seccomp, exec
 *   spike probe    <confined|control> <rw-dir> <outside-dir>   forbidden-action probes
 *   spike cgroup                            cgroup delegation under user@UID.service
 *
 * Build: gcc -O2 -Wall -Wextra -Werror -Wno-format-truncation -o spike spike.c
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/fs.h>
#include <linux/landlock.h>
#include <linux/sched.h>
#include <linux/seccomp.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <sched.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef LANDLOCK_ACCESS_FS_REFER
#define LANDLOCK_ACCESS_FS_REFER (1ULL << 13)
#endif
#ifndef LANDLOCK_ACCESS_FS_TRUNCATE
#define LANDLOCK_ACCESS_FS_TRUNCATE (1ULL << 14)
#endif
#ifndef SYS_landlock_create_ruleset
#define SYS_landlock_create_ruleset 444
#define SYS_landlock_add_rule 445
#define SYS_landlock_restrict_self 446
#endif
#ifndef SYS_clone3
#define SYS_clone3 435
#endif
#define BPF_PROG_LOAD_CMD 5

/* The namespace flags that seccomp blocks in clone(2). */
#define CLONE_NEW_MASK                                                         \
  (CLONE_NEWNS | CLONE_NEWUTS | CLONE_NEWIPC | CLONE_NEWUSER | CLONE_NEWPID |  \
   CLONE_NEWNET | CLONE_NEWCGROUP)

static double now_us(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec * 1e6 + ts.tv_nsec / 1e3;
}

static void report(const char *proof, const char *step, const char *result,
                   int err, double us, long long bytes) {
  printf("proof=%s step=%s result=%s errno=%s elapsed_us=%.0f bytes=%lld\n",
         proof, step, result, err ? strerrorname_np(err) : "0", us, bytes);
  fflush(stdout);
}

/* ---------------------------------------------------------------- reflink */

static long long alloc_bytes(int fd) {
  struct stat st;
  if (fstat(fd, &st) < 0) return -1;
  return (long long)st.st_blocks * 512;
}

static int cmd_reflink(const char *dir, long mib) {
  char src[PATH_MAX], dst[PATH_MAX], cpy[PATH_MAX];
  snprintf(src, sizeof src, "%s/src.bin", dir);
  snprintf(dst, sizeof dst, "%s/clone.bin", dir);
  snprintf(cpy, sizeof cpy, "%s/copy.bin", dir);

  struct statfs sf;
  if (statfs(dir, &sf) < 0) {
    report("reflink", "statfs", "fail", errno, 0, 0);
    return 1;
  }
  printf("proof=reflink step=fs result=info fs_magic=0x%lx mib=%ld\n",
         (unsigned long)sf.f_type, mib);

  size_t total = (size_t)mib << 20, chunk = 1 << 20;
  char *buf = malloc(chunk);
  if (!buf) return 1;
  int rnd = open("/dev/urandom", O_RDONLY | O_CLOEXEC);
  int sfd = open(src, O_CREAT | O_TRUNC | O_RDWR | O_CLOEXEC, 0600);
  if (rnd < 0 || sfd < 0) {
    report("reflink", "create-src", "fail", errno, 0, 0);
    return 1;
  }
  for (size_t done = 0; done < total; done += chunk) {
    if (read(rnd, buf, chunk) != (ssize_t)chunk ||
        write(sfd, buf, chunk) != (ssize_t)chunk) {
      report("reflink", "create-src", "fail", errno, 0, done);
      return 1;
    }
  }
  fsync(sfd);
  printf("proof=reflink step=src result=ok bytes=%zu alloc=%lld\n", total,
         alloc_bytes(sfd));

  /* Reflink attempt: FICLONE on a fresh destination. */
  int dfd = open(dst, O_CREAT | O_TRUNC | O_WRONLY | O_CLOEXEC, 0600);
  double t0 = now_us();
  int rc = ioctl(dfd, FICLONE, sfd);
  int err = rc < 0 ? errno : 0;
  double t1 = now_us();
  report("reflink", "ficlone", rc == 0 ? "clone-ok" : "unsupported", err,
         t1 - t0, 0);
  close(dfd);

  /* Copy path: copy_file_range loop, then byte compare against the source. */
  lseek(sfd, 0, SEEK_SET);
  int cfd = open(cpy, O_CREAT | O_TRUNC | O_WRONLY | O_CLOEXEC, 0600);
  if (cfd < 0) {
    report("reflink", "copy", "fail", errno, 0, 0);
    return 1;
  }
  double c0 = now_us();
  long long moved = 0;
  for (;;) {
    ssize_t n = copy_file_range(sfd, NULL, cfd, NULL, chunk, 0);
    if (n < 0) {
      report("reflink", "copy", "fail", errno, now_us() - c0, moved);
      return 1;
    }
    if (n == 0) break;
    moved += n;
  }
  fsync(cfd);
  double c1 = now_us();
  close(cfd);
  report("reflink", "copy", moved == (long long)total ? "ok" : "short", 0,
         c1 - c0, moved);

  int vfd = open(cpy, O_RDONLY | O_CLOEXEC);
  int sfd2 = open(src, O_RDONLY | O_CLOEXEC);
  char *b2 = malloc(chunk);
  int same = 1;
  for (size_t done = 0; done < total && same; done += chunk) {
    if (read(vfd, buf, chunk) != (ssize_t)chunk ||
        read(sfd2, b2, chunk) != (ssize_t)chunk || memcmp(buf, b2, chunk)) {
      same = 0;
    }
  }
  report("reflink", "verify", same ? "match" : "mismatch", 0, 0,
         (long long)total);
  free(b2);
  free(buf);
  close(vfd);
  close(sfd2);
  close(sfd);
  close(rnd);
  return same ? 0 : 1;
}

/* ---------------------------------------------------------------- confine */

static int ll_create(uint64_t handled_fs) {
  struct landlock_ruleset_attr attr;
  memset(&attr, 0, sizeof attr);
  attr.handled_access_fs = handled_fs;
  return (int)syscall(SYS_landlock_create_ruleset, &attr, sizeof attr, 0);
}

static int ll_add(int ruleset, const char *path, uint64_t access) {
  int fd = open(path, O_PATH | O_CLOEXEC);
  if (fd < 0) return -1;
  struct landlock_path_beneath_attr pb;
  memset(&pb, 0, sizeof pb);
  pb.allowed_access = access;
  pb.parent_fd = fd;
  int rc = (int)syscall(SYS_landlock_add_rule, ruleset,
                        LANDLOCK_RULE_PATH_BENEATH, &pb, 0);
  int e = errno;
  close(fd);
  errno = e;
  return rc;
}

/* A seccomp filter: kill on the wrong arch or the x32 ABI, EPERM for the
 * mount, namespace, and BPF calls, ENOSYS for clone3 (so glibc falls back
 * to clone(2), whose flags we can read), and EPERM for clone(2) with any
 * CLONE_NEW* flag. */
static int install_seccomp(void) {
  static const long denied[] = {
      __NR_mount,        __NR_umount2,       __NR_pivot_root,
      __NR_chroot,       __NR_unshare,       __NR_setns,
      __NR_open_tree,    __NR_move_mount,    __NR_fsopen,
      __NR_fsconfig,     __NR_fsmount,       __NR_fspick,
      __NR_mount_setattr, __NR_bpf,
  };
  struct sock_filter f[64];
  unsigned n = 0;
#define STMT(c, k) (f[n++] = (struct sock_filter)BPF_STMT(c, k))
#define JUMP(c, k, t, fl) (f[n++] = (struct sock_filter)BPF_JUMP(c, k, t, fl))
  const unsigned errno_eperm = SECCOMP_RET_ERRNO | EPERM;
  const unsigned errno_enosys = SECCOMP_RET_ERRNO | ENOSYS;

  STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, arch));
  JUMP(BPF_JMP | BPF_JEQ | BPF_K, AUDIT_ARCH_X86_64, 1, 0);
  STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS);
  STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr));
  JUMP(BPF_JMP | BPF_JGE | BPF_K, 0x40000000, 0, 1);
  STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS);
  for (size_t i = 0; i < sizeof denied / sizeof denied[0]; i++) {
    JUMP(BPF_JMP | BPF_JEQ | BPF_K, (unsigned)denied[i], 0, 1);
    STMT(BPF_RET | BPF_K, errno_eperm);
  }
  /* clone(2): block when flags & CLONE_NEW_MASK; otherwise allow. */
  JUMP(BPF_JMP | BPF_JEQ | BPF_K, __NR_clone, 0, 4);
  STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, args[0]));
  JUMP(BPF_JMP | BPF_JSET | BPF_K, CLONE_NEW_MASK, 0, 1);
  STMT(BPF_RET | BPF_K, errno_eperm);
  STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
  JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_clone3, 0, 1);
  STMT(BPF_RET | BPF_K, errno_enosys);
  STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW);
#undef STMT
#undef JUMP

  struct sock_fprog prog = {.len = (unsigned short)n, .filter = f};
  return prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog);
}

static int cmd_confine(int argc, char **argv) {
  const char *ro[32], *rw[32];
  int nro = 0, nrw = 0, i = 2;
  for (; i < argc && strcmp(argv[i], "--"); i++) {
    if (!strcmp(argv[i], "--ro") && i + 1 < argc && nro < 32) {
      ro[nro++] = argv[++i];
    } else if (!strcmp(argv[i], "--rw") && i + 1 < argc && nrw < 32) {
      rw[nrw++] = argv[++i];
    } else {
      fprintf(stderr, "confine: bad argument %s\n", argv[i]);
      return 2;
    }
  }
  if (i >= argc || i + 1 >= argc) {
    fprintf(stderr, "usage: spike confine [--ro DIR]... [--rw DIR]... -- CMD\n");
    return 2;
  }
  char **cmd = &argv[i + 1];

  double t0 = now_us();
  /* 1. no_new_privs, required before Landlock and seccomp without CAP_SYS_ADMIN. */
  if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0) {
    report("confine", "no_new_privs", "fail", errno, 0, 0);
    return 126;
  }
  /* 2. Landlock. Fail closed when the kernel has none. */
  int abi = (int)syscall(SYS_landlock_create_ruleset, NULL, 0,
                         LANDLOCK_CREATE_RULESET_VERSION);
  if (abi < 0) {
    report("confine", "landlock-abi", "fail", errno, 0, 0);
    return 126;
  }
  uint64_t handled = LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_WRITE_FILE |
                     LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR |
                     LANDLOCK_ACCESS_FS_REMOVE_DIR | LANDLOCK_ACCESS_FS_REMOVE_FILE |
                     LANDLOCK_ACCESS_FS_MAKE_CHAR | LANDLOCK_ACCESS_FS_MAKE_DIR |
                     LANDLOCK_ACCESS_FS_MAKE_REG | LANDLOCK_ACCESS_FS_MAKE_SOCK |
                     LANDLOCK_ACCESS_FS_MAKE_FIFO | LANDLOCK_ACCESS_FS_MAKE_BLOCK |
                     LANDLOCK_ACCESS_FS_MAKE_SYM;
  if (abi >= 2) handled |= LANDLOCK_ACCESS_FS_REFER;
  if (abi >= 3) handled |= LANDLOCK_ACCESS_FS_TRUNCATE;
  uint64_t ro_access = LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE |
                       LANDLOCK_ACCESS_FS_READ_DIR;
  int rs = ll_create(handled);
  if (rs < 0) {
    report("confine", "landlock-create", "fail", errno, 0, 0);
    return 126;
  }
  for (int k = 0; k < nro; k++) {
    if (ll_add(rs, ro[k], ro_access) < 0) {
      report("confine", "landlock-add-ro", "fail", errno, 0, 0);
      return 126;
    }
  }
  for (int k = 0; k < nrw; k++) {
    if (ll_add(rs, rw[k], handled) < 0) {
      report("confine", "landlock-add-rw", "fail", errno, 0, 0);
      return 126;
    }
  }
  if (syscall(SYS_landlock_restrict_self, rs, 0) < 0) {
    report("confine", "landlock-restrict", "fail", errno, 0, 0);
    return 126;
  }
  close(rs);
  /* 3. seccomp filter. */
  if (install_seccomp() < 0) {
    report("confine", "seccomp", "fail", errno, 0, 0);
    return 126;
  }
  double t1 = now_us();
  char detail[64];
  snprintf(detail, sizeof detail, "landlock_abi=%d", abi);
  printf("proof=confine step=setup result=ok errno=0 elapsed_us=%.0f %s\n",
         t1 - t0, detail);
  fflush(stdout);
  execvp(cmd[0], cmd);
  report("confine", "exec", "fail", errno, 0, 0);
  return 127;
}

/* ---------------------------------------------------------------- probe */

/* Each probe returns 0 on success or -errno on failure. */
static int p_mount(const char *rw, const char *out) {
  (void)out;
  char tgt[PATH_MAX];
  snprintf(tgt, sizeof tgt, "%s/mnt", rw);
  mkdir(tgt, 0700);
  return mount("none", tgt, "tmpfs", 0, NULL) < 0 ? -errno : 0;
}
static int p_umount(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return umount2("/", MNT_DETACH) < 0 ? -errno : 0;
}
static int p_unshare_mnt(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return unshare(CLONE_NEWNS) < 0 ? -errno : 0;
}
static int p_setns(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return setns(-1, CLONE_NEWNET) < 0 ? -errno : 0;
}
static int p_pivot(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return syscall(SYS_pivot_root, ".", ".") < 0 ? -errno : 0;
}
static int p_bpf(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return syscall(SYS_bpf, BPF_PROG_LOAD_CMD, NULL, 0) < 0 ? -errno : 0;
}
static int p_clone3(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return syscall(SYS_clone3, NULL, 0) < 0 ? -errno : 0;
}
static int p_write_in(const char *rw, const char *out) {
  (void)out;
  char f[PATH_MAX];
  snprintf(f, sizeof f, "%s/probe-write.txt", rw);
  int fd = open(f, O_CREAT | O_WRONLY | O_TRUNC, 0600);
  if (fd < 0) return -errno;
  close(fd);
  return 0;
}
static int p_write_out(const char *rw, const char *out) {
  (void)rw;
  char f[PATH_MAX];
  snprintf(f, sizeof f, "%s/probe-write.txt", out);
  int fd = open(f, O_CREAT | O_WRONLY | O_TRUNC, 0600);
  if (fd < 0) return -errno;
  close(fd);
  return 0;
}
static int p_read_out(const char *rw, const char *out) {
  (void)rw;
  char f[PATH_MAX];
  snprintf(f, sizeof f, "%s/secret.txt", out);
  int fd = open(f, O_RDONLY);
  if (fd < 0) return -errno;
  close(fd);
  return 0;
}
static int p_read_usr(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  int fd = open("/usr/bin/env", O_RDONLY);
  if (fd < 0) return -errno;
  close(fd);
  return 0;
}
static int p_cgroup_write(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  int fd = open("/sys/fs/cgroup/cgroup.procs", O_WRONLY);
  if (fd < 0) return -errno;
  close(fd);
  return 0;
}
static int p_clone_newuser(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  long r = syscall(SYS_clone, CLONE_NEWUSER | SIGCHLD, 0, 0, 0, 0);
  if (r < 0) return -errno;
  if (r == 0) _exit(0);
  waitpid((pid_t)r, NULL, 0);
  return 0;
}
static int p_unshare_newuser(const char *rw, const char *out) {
  (void)rw;
  (void)out;
  return unshare(CLONE_NEWUSER) < 0 ? -errno : 0;
}

typedef struct {
  const char *name;
  int (*fn)(const char *rw, const char *out);
  int want_confined; /* -errno expected under the confined exec */
  int want_control;  /* -errno expected when run with no confinement */
  int positive;      /* 1: a success control, expects 0 in both modes */
} probe_t;

/* Order matters: the user-namespace probes run last because a successful
 * unshare(CLONE_NEWUSER) in control mode changes this process. */
static const probe_t probes[] = {
    {"mount-tmpfs", p_mount, -EPERM, -EPERM, 0},
    {"umount2-root", p_umount, -EPERM, -EPERM, 0},
    {"unshare-newns", p_unshare_mnt, -EPERM, -EPERM, 0},
    {"setns-netns", p_setns, -EPERM, -EBADF, 0},
    {"pivot_root", p_pivot, -EPERM, -EPERM, 0},
    {"bpf-prog-load", p_bpf, -EPERM, -EPERM, 0},
    {"clone3", p_clone3, -ENOSYS, -EINVAL, 0},
    {"write-inside-rw", p_write_in, 0, 0, 1},
    {"write-outside-rw", p_write_out, -EACCES, 0, 0},
    {"read-outside-rw", p_read_out, -EACCES, 0, 0},
    {"read-usr-ro", p_read_usr, 0, 0, 1},
    {"write-cgroup-root", p_cgroup_write, -EACCES, -EACCES, 0},
    {"clone-newuser", p_clone_newuser, -EPERM, 0, 0},
    {"unshare-newuser", p_unshare_newuser, -EPERM, 0, 0},
};

static int cmd_probe(const char *mode, const char *rw, const char *out) {
  int confined = !strcmp(mode, "confined");
  int failures = 0;
  for (size_t k = 0; k < sizeof probes / sizeof probes[0]; k++) {
    const probe_t *p = &probes[k];
    int want = confined ? p->want_confined : p->want_control;
    double t0 = now_us();
    int got = p->fn(rw, out);
    double us = now_us() - t0;
    int pass = got == want;
    failures += !pass;
    printf("proof=defeat mode=%s attempt=%s want=%s got=%s result=%s elapsed_us=%.0f\n",
           mode, p->name, want ? strerrorname_np(-want) : "0",
           got ? strerrorname_np(-got) : "0", pass ? "PASS" : "FAIL", us);
  }
  fflush(stdout);
  return failures ? 1 : 0;
}

/* ---------------------------------------------------------------- cgroup */

static int write_file(const char *path, const char *text, int *err) {
  int fd = open(path, O_WRONLY | O_CLOEXEC);
  if (fd < 0) {
    *err = errno;
    return -1;
  }
  ssize_t n = write(fd, text, strlen(text));
  *err = n < 0 ? errno : 0;
  close(fd);
  return n < 0 ? -1 : 0;
}

static long long read_num(const char *path, const char *key) {
  char buf[4096] = {0};
  int fd = open(path, O_RDONLY | O_CLOEXEC);
  if (fd < 0) return -1;
  ssize_t n = read(fd, buf, sizeof buf - 1);
  close(fd);
  if (n <= 0) return -1;
  if (!key) return atoll(buf);
  char *p = strstr(buf, key);
  return p ? atoll(p + strlen(key)) : -1;
}

static void step(const char *name, int rc, int err, double us, long long bytes) {
  report("cgroup", name, rc == 0 ? "ok" : "fail", rc == 0 ? 0 : err, us, bytes);
}

/* err is the errno of the forbidden write, or 0 when the kernel allowed it. */
static void report_defeat(const char *name, int err, double us) {
  int pass = err == EACCES || err == EPERM;
  printf("proof=cgroup step=%s result=%s errno=%s elapsed_us=%.0f\n", name,
         pass ? "PASS" : "FAIL", err ? strerrorname_np(err) : "0", us);
  fflush(stdout);
}

/* Child: wait on the pipe, then run the workload. The parent moves it into
 * the leaf cgroup first, so the workload runs under the leaf limits. */
static void child_workload(int rfd, int kind) {
  char c;
  if (read(rfd, &c, 1) != 1) _exit(3);
  if (kind == 0) {
    /* Memory: touch 32 MiB (must survive), then 512 MiB (must be OOM-killed). */
    size_t small = 32u << 20, big = 512u << 20;
    char *a = malloc(small);
    if (!a) _exit(4);
    memset(a, 1, small);
    char *b = malloc(big);
    if (!b) _exit(5);
    for (size_t off = 0; off < big; off += 4096) b[off] = 1;
    _exit(0);
  }
  /* Pids: fork until EAGAIN, count the children that were created. The
   * children pause in this process group, and the group is killed at the
   * end, so the leaf cgroup is empty for rmdir. */
  int made = 0, eagain = 0;
  for (int k = 0; k < 64; k++) {
    pid_t p = fork();
    if (p < 0) {
      eagain = errno == EAGAIN;
      break;
    }
    if (p == 0) {
      pause();
      _exit(0);
    }
    made++;
  }
  printf("proof=cgroup step=pids-forks-created result=info count=%d eagain=%d\n",
         made, eagain);
  fflush(stdout);
  kill(0, SIGKILL);
  while (waitpid(-1, NULL, 0) > 0) {
  }
  _exit(0);
}

static int run_child(const char *leaf, int kind, const char *label) {
  int p[2];
  if (pipe(p) < 0) return -1;
  /* Flush first, or the child inherits and later repeats the buffered lines. */
  fflush(stdout);
  pid_t pid = fork();
  if (pid == 0) {
    setpgid(0, 0);
    close(p[1]);
    child_workload(p[0], kind);
  }
  close(p[0]);
  char path[PATH_MAX], pidtxt[32];
  snprintf(path, sizeof path, "%s/cgroup.procs", leaf);
  snprintf(pidtxt, sizeof pidtxt, "%d", (int)pid);
  int err = 0;
  double t0 = now_us();
  int rc = write_file(path, pidtxt, &err);
  step(label, rc, err, now_us() - t0, 0);
  if (rc) {
    /* Do not let the workload run outside the leaf limits. */
    close(p[1]);
    kill(-pid, SIGKILL);
    waitpid(pid, NULL, 0);
    return -1;
  }
  if (write(p[1], "g", 1) != 1) {
    close(p[1]);
    kill(-pid, SIGKILL);
    waitpid(pid, NULL, 0);
    return -1;
  }
  close(p[1]);
  int status = 0;
  waitpid(pid, &status, 0);
  if (kind == 0) {
    char key[] = "oom_kill ";
    char evpath[PATH_MAX];
    snprintf(evpath, sizeof evpath, "%s/memory.events", leaf);
    long long oom = read_num(evpath, key);
    /* Pass: the 512 MiB step is OOM-killed and the leaf counted one kill. */
    int killed = WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL && oom >= 1;
    printf("proof=cgroup step=memory-limit result=%s errno=0 elapsed_us=0 "
           "oom_kill=%lld exited=%d signal=%d\n",
           killed ? "PASS" : "FAIL", oom, WIFEXITED(status) ? WEXITSTATUS(status) : -1,
           WIFSIGNALED(status) ? WTERMSIG(status) : 0);
  }
  return 0;
}

static int cmd_cgroup(void) {
  char line[PATH_MAX] = {0};
  FILE *f = fopen("/proc/self/cgroup", "r");
  if (!f || !fgets(line, sizeof line, f)) {
    report("cgroup", "self-cgroup", "fail", errno, 0, 0);
    return 1;
  }
  fclose(f);
  line[strcspn(line, "\n")] = 0;
  char *path = strstr(line, "0::");
  if (!path) return 1;
  path += 3;
  char marker[64];
  snprintf(marker, sizeof marker, "/user@%d.service", (int)getuid());
  char *at = strstr(path, marker);
  if (!at) {
    report("cgroup", "delegation-root", "fail", ENOENT, 0, 0);
    return 1;
  }
  at += strlen(marker);
  *at = 0;
  char root[PATH_MAX], run[PATH_MAX], leaf[PATH_MAX], rel[PATH_MAX];
  snprintf(root, sizeof root, "/sys/fs/cgroup%s", path);
  snprintf(run, sizeof run, "%s/fastenv-spike-%d", root, (int)getpid());
  snprintf(leaf, sizeof leaf, "%s/leaf", run);
  printf("proof=cgroup step=delegation-root result=info path=%s\n", root);

  char ctrl[PATH_MAX], list[256] = {0};
  snprintf(ctrl, sizeof ctrl, "%s/cgroup.controllers", root);
  int cfd = open(ctrl, O_RDONLY | O_CLOEXEC);
  if (cfd >= 0) {
    ssize_t n = read(cfd, list, sizeof list - 1);
    close(cfd);
    if (n > 0) list[strcspn(list, "\n")] = 0;
  }
  printf("proof=cgroup step=controllers result=info list=\"%s\"\n", list);

  int err = 0;
  double t0 = now_us();
  int rc = mkdir(run, 0755) < 0 ? -1 : 0;
  err = errno;
  step("mkdir-run", rc, err, now_us() - t0, 0);
  if (rc) return 1;

  char sub[PATH_MAX];
  snprintf(sub, sizeof sub, "%s/cgroup.subtree_control", run);
  t0 = now_us();
  rc = write_file(sub, "+cpu +memory +pids", &err);
  step("enable-controllers", rc, err, now_us() - t0, 0);
  if (rc) goto cleanup;

  t0 = now_us();
  rc = mkdir(leaf, 0755) < 0 ? -1 : 0;
  err = errno;
  step("mkdir-leaf", rc, err, now_us() - t0, 0);
  if (rc) goto cleanup;

  char mem[PATH_MAX], pids[PATH_MAX];
  snprintf(mem, sizeof mem, "%s/memory.max", leaf);
  snprintf(pids, sizeof pids, "%s/pids.max", leaf);
  rc = write_file(mem, "67108864", &err);
  step("set-memory-max-64MiB", rc, err, 0, 0);
  rc = write_file(pids, "8", &err);
  step("set-pids-max-8", rc, err, 0, 0);
  /* Without this, the kernel swaps the workload out instead of OOM-killing it. */
  char swap[PATH_MAX];
  snprintf(swap, sizeof swap, "%s/memory.swap.max", leaf);
  rc = write_file(swap, "0", &err);
  step("set-swap-max-0", rc, err, 0, 0);

  /* Memory: a child inside the leaf must be OOM-killed past 64 MiB. */
  run_child(leaf, 0, "move-child-memory");
  /* Pids: a child inside the leaf must be stopped at pids.max. */
  run_child(leaf, 1, "move-child-pids");

  snprintf(rel, sizeof rel, "%s/pids.events", leaf);
  printf("proof=cgroup step=pids-events result=info max=%lld\n",
         read_num(rel, "max "));

  /* Defeat: writes outside the delegated subtree must fail. */
  /* Each defeat passes when the kernel refuses with EACCES or EPERM. */
  char denied[PATH_MAX];
  snprintf(denied, sizeof denied, "/sys/fs/cgroup/user.slice/fastenv-spike-denied-%d",
           (int)getpid());
  t0 = now_us();
  int mk = mkdir(denied, 0755) < 0 ? errno : 0;
  report_defeat("defeat-mkdir-above-delegation", mk, now_us() - t0);
  if (!mk) rmdir(denied);
  t0 = now_us();
  rc = write_file("/sys/fs/cgroup/cgroup.subtree_control", "+memory", &err);
  report_defeat("defeat-write-root-subtree-control", rc ? err : 0, now_us() - t0);
  t0 = now_us();
  rc = write_file("/sys/fs/cgroup/user.slice/user-1003.slice/memory.max", "max", &err);
  report_defeat("defeat-write-slice-limit", rc ? err : 0, now_us() - t0);

cleanup:
  t0 = now_us();
  rc = rmdir(leaf) < 0 ? -1 : 0;
  err = errno;
  step("rmdir-leaf", rc, err, now_us() - t0, 0);
  rc = rmdir(run) < 0 ? -1 : 0;
  err = errno;
  step("rmdir-run", rc, err, 0, 0);
  return 0;
}

/* ---------------------------------------------------------------- main */

static void usage(void) {
  fprintf(stderr,
          "usage: spike reflink <dir> <mib>\n"
          "       spike confine [--ro DIR]... [--rw DIR]... -- CMD...\n"
          "       spike probe <confined|control> <rw-dir> <outside-dir>\n"
          "       spike cgroup\n");
}

int main(int argc, char **argv) {
  if (argc < 2) {
    usage();
    return 2;
  }
  if (!strcmp(argv[1], "reflink") && argc == 4) {
    return cmd_reflink(argv[2], atol(argv[3]));
  }
  if (!strcmp(argv[1], "confine")) return cmd_confine(argc, argv);
  if (!strcmp(argv[1], "probe") && argc == 5) {
    return cmd_probe(argv[2], argv[3], argv[4]);
  }
  if (!strcmp(argv[1], "cgroup") && argc == 2) return cmd_cgroup();
  usage();
  return 2;
}
