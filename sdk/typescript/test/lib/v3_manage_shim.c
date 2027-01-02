// Test-only LD_PRELOAD interposer for uat_v3_manage + uat_v3_free. Never linked into dist/uat.node.
#include <uat.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/syscall.h>
#include <fcntl.h>

static pthread_mutex_t g_log_mu = PTHREAD_MUTEX_INITIALIZER;
static long g_allocs = 0;
static long g_frees = 0;
static long g_manage_calls = 0;
static long g_main_thread_calls = 0;
static long g_in_manage = 0;
static long g_max_concurrent_in_manage = 0;
static double g_first_start_ms = 0;
static double g_last_end_ms = 0;

static double mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1000000.0;
}

static void sleep_ms(long ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (ms % 1000) * 1000000L;
    nanosleep(&ts, NULL);
}

static void append_log_line_locked(const char* line) {
    const char* path = getenv("UAT_MANAGE_SHIM_LOG");
    if (path == NULL) return;
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0644);
    if (fd >= 0) {
        size_t n = strlen(line);
        ssize_t off = 0;
        while (off < (ssize_t)n) {
            ssize_t w = write(fd, line + off, n - (size_t)off);
            if (w <= 0) break;
            off += w;
        }
        write(fd, "\n", 1);
        close(fd);
    }
}

__attribute__((destructor))
static void write_manage_stats(void) {
    const char* path = getenv("UAT_MANAGE_SHIM_STATS");
    if (path == NULL) return;
    FILE* f = fopen(path, "w");
    if (f == NULL) return;
    fprintf(f,
        "{\"allocs\":%ld,\"frees\":%ld,\"manageCalls\":%ld,\"mainThreadCalls\":%ld,"
        "\"maxConcurrentInManage\":%ld,\"firstStartMs\":%.3f,\"lastEndMs\":%.3f,\"pid\":%ld}\n",
        g_allocs, g_frees, g_manage_calls, g_main_thread_calls,
        g_max_concurrent_in_manage, g_first_start_ms, g_last_end_ms, (long)getpid());
    fclose(f);
}

static const char* scenario(void) {
    const char* s = getenv("UAT_MANAGE_SHIM_SCENARIO");
    return s != NULL ? s : "manage-ops";
}

static int respond_json(int32_t status, const char* text, uint8_t** bytes, size_t* len) {
    if (status != UAT_V3_OK || text == NULL) {
        *bytes = NULL;
        *len = 0;
        return status;
    }
    size_t n = strlen(text);
    uint8_t* buf = (uint8_t*)malloc(n > 0 ? n : 1);
    if (buf == NULL) return UAT_V3_FAILED;
    memcpy(buf, text, n);
    *bytes = buf;
    *len = n;
    __sync_add_and_fetch(&g_allocs, 1);
    return UAT_V3_OK;
}

int uat_v3_manage(const char* request_json, uint8_t** bytes, size_t* len) {
    long tid = (long)syscall(SYS_gettid);
    long pid = (long)getpid();
    if (request_json == NULL || bytes == NULL || len == NULL) return UAT_V3_INVALID;
    *bytes = NULL;
    *len = 0;

    pthread_mutex_lock(&g_log_mu);
    g_manage_calls++;
    if (tid == pid) g_main_thread_calls++;
    g_in_manage++;
    if (g_in_manage > g_max_concurrent_in_manage) g_max_concurrent_in_manage = g_in_manage;
    double start_ms = mono_ms();
    if (g_first_start_ms == 0) g_first_start_ms = start_ms;
    append_log_line_locked(request_json);
    pthread_mutex_unlock(&g_log_mu);

    const char* sc = scenario();
    int rc = UAT_V3_OK;
    const char* reply = NULL;

    if (strcmp(sc, "manage-blocking") == 0) {
        sleep_ms(250);
        reply = "{\"sessions\":[],\"has_more\":false,\"next_after\":null}";
    } else if (strcmp(sc, "manage-errors") == 0) {
        if (strstr(request_json, "\"session_id\":\"sess-invalid\"") != NULL) {
            rc = UAT_V3_INVALID;
        } else if (strstr(request_json, "\"session_id\":\"sess-busy\"") != NULL) {
            rc = UAT_V3_BUSY;
        } else if (strstr(request_json, "\"session_id\":\"sess-unknown\"") != NULL) {
            rc = UAT_V3_UNKNOWN;
        } else if (strstr(request_json, "\"session_id\":\"sess-cancelled\"") != NULL) {
            rc = UAT_V3_CANCELLED;
        } else if (strstr(request_json, "\"session_id\":\"sess-code-42\"") != NULL) {
            rc = 42;
        } else if (strstr(request_json, "\"session_id\":\"sess-badjson\"") != NULL) {
            reply = "not-json{{{";
        } else if (strstr(request_json, "\"session_id\":\"sess-badenvelope\"") != NULL) {
            reply = "{\"archived\":\"yes\"}";
        } else {
            reply = "{\"archived\":true}";
        }
    } else {
        if (strstr(request_json, "\"op\":\"list\"") != NULL) {
            if (strstr(request_json, "\"after\":\"cur-1\"") != NULL) {
                reply = "{\"sessions\":[{\"session_id\":\"s-3\",\"name\":null}],\"has_more\":false,\"next_after\":null}";
            } else {
                reply = "{\"sessions\":[{\"session_id\":\"s-1\",\"name\":\"alpha\"},{\"session_id\":\"s-2\",\"name\":\"beta\"}],\"has_more\":true,\"next_after\":\"cur-1\"}";
            }
        } else if (strstr(request_json, "\"op\":\"history\"") != NULL) {
            if (strstr(request_json, "\"session_id\":\"sess-paged\"") != NULL) {
                if (strstr(request_json, "\"after\":\"ev-5\"") != NULL) {
                    reply = "{\"events\":[{\"sequence\":6,\"kind\":\"assistant\"}],\"has_more\":false,\"next_after\":null}";
                } else {
                    reply = "{\"events\":[{\"sequence\":1,\"kind\":\"user\"},{\"sequence\":2,\"kind\":\"assistant\"}],\"has_more\":true,\"next_after\":\"ev-5\"}";
                }
            } else {
                reply = "{\"events\":[{\"sequence\":1,\"kind\":\"user\",\"text\":\"hi\"}],\"has_more\":false,\"next_after\":null}";
            }
        } else if (strstr(request_json, "\"op\":\"rename\"") != NULL) {
            const char* key = "\"name\":\"";
            const char* p = strstr(request_json, key);
            char namebuf[512];
            namebuf[0] = '\0';
            if (p != NULL) {
                p += strlen(key);
                const char* endq = strchr(p, '"');
                if (endq != NULL) {
                    size_t n = (size_t)(endq - p);
                    if (n >= sizeof(namebuf)) n = sizeof(namebuf) - 1;
                    memcpy(namebuf, p, n);
                    namebuf[n] = '\0';
                }
            }
            char outbuf[600];
            snprintf(outbuf, sizeof(outbuf), "{\"name\":\"%s\"}", namebuf);
            static __thread char thread_out[600];
            snprintf(thread_out, sizeof(thread_out), "%s", outbuf);
            reply = thread_out;
        } else if (strstr(request_json, "\"op\":\"archive\"") != NULL) {
            reply = "{\"archived\":true}";
        } else if (strstr(request_json, "\"op\":\"restore\"") != NULL) {
            reply = "{\"archived\":false}";
        } else {
            rc = UAT_V3_INVALID;
        }
    }

    pthread_mutex_lock(&g_log_mu);
    g_in_manage--;
    double end_ms = mono_ms();
    if (end_ms > g_last_end_ms) g_last_end_ms = end_ms;
    pthread_mutex_unlock(&g_log_mu);
    return respond_json(rc, reply, bytes, len);
}

void uat_v3_free(uint8_t* bytes, size_t len) {
    (void)len;
    if (bytes != NULL) {
        __sync_add_and_fetch(&g_frees, 1);
        free(bytes);
    }
}
