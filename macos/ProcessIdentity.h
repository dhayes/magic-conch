#pragma once
#include <stdint.h>
#include <libproc.h>
#include <unistd.h>

// Match the identity used by the Rust transport. The boot-local PID and the
// kernel's microsecond process start time distinguish an exited child from a
// later process that receives the same PID.
static inline uint64_t desktop_model_instance(pid_t pid) {
    struct proc_bsdinfo info = {0};
    if (pid <= 0 || proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) != (int)sizeof(info)
        || info.pbi_pid != (uint32_t)pid || info.pbi_uid != geteuid()) {
        return 0;
    }
    return info.pbi_start_tvsec * 1000000ULL + info.pbi_start_tvusec;
}

#include <crt_externs.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <sys/wait.h>

// Only this private group is signalled. Its leader remains our unreaped child
// until the entire shutdown sequence ends, preventing PID/group ID reuse.
static inline pid_t desktop_spawn_model(const char *executable, int owns_store_lease) {
    posix_spawn_file_actions_t files;
    posix_spawnattr_t attr;
    if (posix_spawn_file_actions_init(&files) != 0) return -1;
    if (posix_spawnattr_init(&attr) != 0) {
        posix_spawn_file_actions_destroy(&files);
        return -1;
    }
    pid_t child = -1;
    char *args[] = {(char *)executable, "serve", NULL};
    if (posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETPGROUP) == 0 &&
        posix_spawnattr_setpgroup(&attr, 0) == 0 &&
        // Preserve the writer's lock in the server too if its supervisor dies.
        (!owns_store_lease || posix_spawn_file_actions_adddup2(&files, STDERR_FILENO, 3) == 0) &&
        posix_spawn_file_actions_addopen(&files, STDIN_FILENO, "/dev/null", O_RDONLY, 0) == 0 &&
        posix_spawn_file_actions_addopen(&files, STDOUT_FILENO, "/dev/null", O_WRONLY, 0) == 0 &&
        posix_spawn_file_actions_addopen(&files, STDERR_FILENO, "/dev/null", O_WRONLY, 0) == 0) {
        if (posix_spawn(&child, executable, &files, &attr, args, *_NSGetEnviron()) != 0) child = -1;
    }
    posix_spawnattr_destroy(&attr);
    posix_spawn_file_actions_destroy(&files);
    return child;
}

// Returns 0 for running, 1 for exited but retained, and -1 if ownership was lost.
static inline int desktop_model_finished(pid_t child) {
    siginfo_t info = {0};
    int rc;
    do { rc = waitid(P_PID, (id_t)child, &info, WEXITED | WNOHANG | WNOWAIT); } while (rc < 0 && errno == EINTR);
    if (rc < 0) return -1;
    return info.si_pid == child;
}

static inline int desktop_stop_model(pid_t child) {
    // This supervisor is the only waiter. ECHILD means the group is no longer ours.
    if (child <= 1 || desktop_model_finished(child) < 0) return 1;
    kill(-child, SIGTERM);
    for (int i = 0; i < 20; ++i) usleep(50000);
    kill(-child, SIGKILL);
    int status = 0;
    pid_t result;
    do { result = waitpid(child, &status, 0); } while (result < 0 && errno == EINTR);
    return result == child && WIFEXITED(status) ? WEXITSTATUS(status) : 1;
}
