/* Hermetic guest probe verifying OCI image + Docker Compose runtime defaults:
 * Entrypoint/Cmd merge, Env merge, WorkingDir, /etc/passwd User resolution,
 * OCI whiteouts & opaque directories, Compose file bind mounts, named volume
 * ext4 mount, and auto-injected /usr/lib/libvoidstar.so.
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static int file_equals(const char *path, const char *expected) {
    FILE *f = fopen(path, "r");
    if (!f) {
        fprintf(stderr, "FAIL: missing file %s (errno=%d)\n", path, errno);
        return 0;
    }
    char buf[256];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    buf[n] = '\0';
    while (n > 0 && (buf[n - 1] == '\n' || buf[n - 1] == '\r')) {
        buf[--n] = '\0';
    }
    if (strcmp(buf, expected) != 0) {
        fprintf(stderr, "FAIL: %s expected '%s', got '%s'\n", path, expected, buf);
        return 0;
    }
    return 1;
}

static int file_absent(const char *path) {
    struct stat st;
    if (stat(path, &st) == 0) {
        fprintf(stderr, "FAIL: %s should have been removed by OCI whiteout\n", path);
        return 0;
    }
    return 1;
}

static int file_contains(const char *path, const char *needle) {
    FILE *f = fopen(path, "r");
    if (!f) {
        fprintf(stderr, "FAIL: missing file %s (errno=%d)\n", path, errno);
        return 0;
    }
    char buf[4096];
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    buf[n] = '\0';
    if (!strstr(buf, needle)) {
        fprintf(stderr, "FAIL: %s missing expected substring '%s'\n", path, needle);
        return 0;
    }
    return 1;
}

static int file_mode_equals(const char *path, mode_t expected) {
    struct stat st;
    if (stat(path, &st) != 0) {
        fprintf(stderr, "FAIL: stat %s failed (errno=%d)\n", path, errno);
        return 0;
    }
    if ((st.st_mode & 0777) != expected) {
        fprintf(stderr, "FAIL: %s expected mode %04o, got %04o\n",
                path, (unsigned)expected, (unsigned)(st.st_mode & 0777));
        return 0;
    }
    return 1;
}

static int env_equals(const char *key, const char *expected) {
    const char *val = getenv(key);
    if (!val || strcmp(val, expected) != 0) {
        fprintf(stderr, "FAIL: env %s expected '%s', got '%s'\n",
                key, expected, val ? val : "<unset>");
        return 0;
    }
    return 1;
}

int main(int argc, char **argv) {
    int ok = 1;

    char cwd[256];
    if (!getcwd(cwd, sizeof(cwd)) || strcmp(cwd, "/app") != 0) {
        fprintf(stderr, "FAIL: cwd expected '/app', got '%s'\n", cwd);
        ok = 0;
    }

    if (getuid() != 1000 || getgid() != 1000) {
        fprintf(stderr, "FAIL: uid:gid expected 1000:1000, got %u:%u\n",
                (unsigned)getuid(), (unsigned)getgid());
        ok = 0;
    }

    if (argc < 2) {
        fprintf(stderr, "FAIL: expected at least 1 argument, got argc=%d\n", argc);
        ok = 0;
    } else {
        printf("ARG1=%s\n", argv[1]);
    }

    ok &= env_equals("FROM_IMG", "yes");
    ok &= env_equals("OVERRIDE_ME", "from_compose");
    ok &= env_equals("EXTRA_VAR", "ok");

    ok &= file_equals("/etc/keep.txt", "keep");
    ok &= file_equals("/etc/layer2.txt", "layer2");
    ok &= file_absent("/etc/remove_me.txt");
    ok &= file_absent("/var/old/stale.txt");
    ok &= file_equals("/var/old/fresh.txt", "fresh");

    /* Verify tar uid/gid and exact mode preservation for non-root USER images. */
    struct stat owned_st;
    if (stat("/app/owned_by_1000", &owned_st) != 0) {
        fprintf(stderr, "FAIL: missing /app/owned_by_1000 (errno=%d)\n", errno);
        ok = 0;
    } else if (owned_st.st_uid != 1000 || owned_st.st_gid != 1000 || (owned_st.st_mode & 0777) != 0700) {
        fprintf(stderr, "FAIL: /app/owned_by_1000 expected 1000:1000 0700, got %u:%u %04o\n",
                (unsigned)owned_st.st_uid, (unsigned)owned_st.st_gid, (unsigned)(owned_st.st_mode & 0777));
        ok = 0;
    } else {
        FILE *wf = fopen("/app/owned_by_1000/writable.txt", "w");
        if (!wf) {
            fprintf(stderr, "FAIL: non-root user could not write inside own 0700 dir (errno=%d)\n", errno);
            ok = 0;
        } else {
            fputs("owned\n", wf);
            fclose(wf);
            ok &= file_equals("/app/owned_by_1000/writable.txt", "owned");
        }
    }

    struct stat ro_st;
    if (stat("/etc/readonly.txt", &ro_st) != 0 || (ro_st.st_mode & 0777) != 0444) {
        fprintf(stderr, "FAIL: /etc/readonly.txt expected mode 0444, got %04o\n",
                (unsigned)(ro_st.st_mode & 0777));
        ok = 0;
    }

    if (getenv("CHECK_BIND_CONF") != NULL) {
        ok &= file_equals("/etc/app.conf", "mode=sim");
        ok &= file_mode_equals("/etc/app.conf", 0444);
        ok &= file_equals("/app/run.sh", "#!/bin/sh");
        ok &= file_mode_equals("/app/run.sh", 0755);
        ok &= file_equals("/app/secret.key", "secret");
        ok &= file_mode_equals("/app/secret.key", 0600);
        ok &= file_contains("/etc/hosts", "probe-host.local");
        ok &= file_contains("/etc/hosts", "probe.alias");
        ok &= file_contains("/etc/hosts", "10.0.0.99 peer.ext");
    }

    if (getenv("CHECK_VOLUME") != NULL) {
        FILE *f = fopen("/data/probe.txt", "w");
        if (!f) {
            fprintf(stderr, "FAIL: could not write /data/probe.txt (errno=%d)\n", errno);
            ok = 0;
        } else {
            fputs("persisted\n", f);
            fclose(f);
            ok &= file_equals("/data/probe.txt", "persisted");
        }
    }

    struct stat vs;
    if (stat("/usr/lib/libvoidstar.so", &vs) != 0) {
        fprintf(stderr, "FAIL: /usr/lib/libvoidstar.so was not auto-injected\n");
        ok = 0;
    }

    if (!ok) {
        return 1;
    }
    printf("OCI_COMPOSE_OK uid=%u gid=%u cwd=%s\n",
           (unsigned)getuid(), (unsigned)getgid(), cwd);
    fflush(stdout);
    return 0;
}
