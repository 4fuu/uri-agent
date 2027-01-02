// Test-only LD_PRELOAD interposer for uat_v3_* symbols. Never shipped or linked into dist/uat.node.
// Compiled into a temporary directory by test/agent-protocol-shim.mjs on Linux.
#include <uat.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef struct {
    pthread_mutex_t m;
    pthread_cond_t cv;
    uint64_t next_input_id;
    uint64_t submit_calls;
    uint64_t decide_calls;
    uint64_t next_calls;
    int step;
    int active;
    int in_next;
    int cancelled;
    int broken;
    int closed;
    int pending_token;
    int last_allow;
    uint8_t token[32];
    double last_next_end_ms;
} ShimSession;

static volatile long g_allocs = 0;
static volatile long g_frees = 0;
static volatile long g_max_in_next = 0;
static volatile long g_close_overlap_next = 0;

static double mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1000000.0;
}

static const char* scenario(void) {
    const char* s = getenv("UAT_V3_SHIM_SCENARIO");
    return s != NULL ? s : "burst";
}

static int send_json(uat_v3_frame* out, uint32_t kind, const char* text) {
    size_t n = strlen(text);
    uint8_t* buf = (uint8_t*)malloc(n > 0 ? n : 1);
    if (buf == NULL) return UAT_V3_UNKNOWN;
    memcpy(buf, text, n);
    __sync_add_and_fetch(&g_allocs, 1);
    out->kind = kind;
    out->status = UAT_V3_OK;
    out->bytes = buf;
    out->len = n;
    return UAT_V3_OK;
}

static int send_final_text(uat_v3_frame* out, ShimSession* s, const char* text) {
    s->active = 0;
    s->pending_token = 0;
    if (text == NULL) {
        out->kind = UAT_V3_FINAL;
        out->status = UAT_V3_CANCELLED;
        out->bytes = NULL;
        out->len = 0;
        return UAT_V3_OK;
    }
    int rc = send_json(out, UAT_V3_FINAL, text);
    if (rc == UAT_V3_OK) out->status = UAT_V3_OK;
    return rc;
}

int uat_v3_open(const char* options_json, uat_v3_session** out, const char** session_id) {
    if (options_json == NULL || out == NULL || session_id == NULL) return UAT_V3_INVALID;
    *out = NULL;
    *session_id = NULL;
    ShimSession* s = (ShimSession*)calloc(1, sizeof(ShimSession));
    if (s == NULL) return UAT_V3_FAILED;
    pthread_mutex_init(&s->m, NULL);
    pthread_cond_init(&s->cv, NULL);
    s->last_allow = -1;
    *out = (uat_v3_session*)s;
    *session_id = "shim-v3-session-0001";
    return UAT_V3_OK;
}

int uat_v3_submit(const uat_v3_session* session, const char* input_json, uint64_t* input_id) {
    if (session == NULL || input_json == NULL || input_id == NULL) return UAT_V3_INVALID;
    ShimSession* s = (ShimSession*)session;
    *input_id = 0;
    pthread_mutex_lock(&s->m);
    if (s->broken) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_UNKNOWN;
    }
    if (s->active) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_BUSY;
    }
    s->submit_calls++;
    s->next_input_id = s->submit_calls; // 1, 2, ... (also matches handle-local IDs)
    s->step = 0;
    s->cancelled = 0;
    s->pending_token = 0;
    s->active = 1;
    *input_id = s->next_input_id;
    pthread_mutex_unlock(&s->m);
    return UAT_V3_OK;
}

static void make_token(ShimSession* s) {
    for (int i = 0; i < 32; i++) {
        s->token[i] = (uint8_t)(0x40 + ((i + (int)s->submit_calls + s->step) % 60));
    }
}

int uat_v3_next(const uat_v3_session* session, uat_v3_frame* out) {
    if (session == NULL || out == NULL) return UAT_V3_INVALID;
    ShimSession* s = (ShimSession*)session;
    memset(out, 0, sizeof(*out));

    pthread_mutex_lock(&s->m);
    if (s->in_next) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    if (!s->active || s->closed) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    s->in_next = 1;
    out->input_id = s->next_input_id;
    long cur = s->in_next;
    if (cur > g_max_in_next) g_max_in_next = cur;
    pthread_mutex_unlock(&s->m);

    int rc = UAT_V3_OK;
    int step = 0;
    pthread_mutex_lock(&s->m);
    step = s->step++;
    pthread_mutex_unlock(&s->m);

    const char* sc = scenario();
    if (strcmp(sc, "burst") == 0) {
        if (step < 60) {
            char buf[160];
            snprintf(buf, sizeof(buf), "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"chunk-%d\"}}", step);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else {
            rc = send_final_text(out, s, "burst-done");
        }
    } else if (strcmp(sc, "gap") == 0) {
        if (step == 0) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"provisional\"}}");
        } else if (step == 1) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"gap\",\"after\":4}");
        } else if (step == 2) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"persisted\",\"event\":{\"sequence\":5,\"at\":\"2027-01-02T00:00:00Z\",\"kind\":\"assistant_text\",\"text\":\"replayed\"}}");
        } else if (step == 3) {
            make_token(s);
            pthread_mutex_lock(&s->m);
            if (s->cancelled) {
                s->pending_token = 0;
                pthread_mutex_unlock(&s->m);
                rc = send_final_text(out, s, NULL);
            } else {
                memcpy(out->token, s->token, 32);
                s->pending_token = 1;
                pthread_mutex_unlock(&s->m);
                rc = send_json(out, UAT_V3_APPROVAL, "{\"name\":\"write\",\"arguments\":{\"path\":\"x.txt\",\"content\":\"v\"}}");
            }
        } else {
            // Hold FINAL until decision arrives (or cancellation) to model real worker approval gating.
            struct timespec deadline;
            clock_gettime(CLOCK_REALTIME, &deadline);
            deadline.tv_sec += 5;
            pthread_mutex_lock(&s->m);
            while (s->pending_token && !s->cancelled) {
                if (pthread_cond_timedwait(&s->cv, &s->m, &deadline) != 0) break;
            }
            int cancelled = s->cancelled;
            int decided_ok = !s->pending_token && !cancelled;
            s->pending_token = 0;
            pthread_mutex_unlock(&s->m);
            if (cancelled || !decided_ok) rc = send_final_text(out, s, NULL);
            else rc = send_final_text(out, s, "final-after-decide");
        }
    } else if (strcmp(sc, "unknown-next") == 0) {
        if (step == 0) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"before-failure\"}}");
        } else {
            pthread_mutex_lock(&s->m);
            s->broken = 1;
            s->active = 0;
            s->pending_token = 0;
            pthread_mutex_unlock(&s->m);
            rc = UAT_V3_UNKNOWN;
        }
    } else if (strcmp(sc, "hang-approval") == 0) {
        if (step == 0) {
            make_token(s);
            pthread_mutex_lock(&s->m);
            memcpy(out->token, s->token, 32);
            s->pending_token = 1;
            pthread_mutex_unlock(&s->m);
            rc = send_json(out, UAT_V3_APPROVAL, "{\"name\":\"bash\",\"arguments\":{\"command\":\"echo hi\"}}");
        } else {
            struct timespec deadline;
            clock_gettime(CLOCK_REALTIME, &deadline);
            deadline.tv_sec += 3;
            pthread_mutex_lock(&s->m);
            while (!s->cancelled && !s->closed) {
                if (pthread_cond_timedwait(&s->cv, &s->m, &deadline) != 0) break;
            }
            int cancelled = s->cancelled;
            s->pending_token = 0;
            pthread_mutex_unlock(&s->m);
            if (cancelled) {
                rc = send_final_text(out, s, NULL);
            } else {
                pthread_mutex_lock(&s->m);
                s->broken = 1;
                s->active = 0;
                pthread_mutex_unlock(&s->m);
                rc = UAT_V3_UNKNOWN;
            }
        }
    } else {
        rc = UAT_V3_UNKNOWN;
    }

    pthread_mutex_lock(&s->m);
    s->in_next = 0;
    s->last_next_end_ms = mono_ms();
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);
    return rc;
}

int uat_v3_decide(const uat_v3_session* session, uint64_t input_id, const uint8_t token[32], uint32_t allow) {
    if (session == NULL || token == NULL || allow > 1) return UAT_V3_INVALID;
    ShimSession* s = (ShimSession*)session;
    pthread_mutex_lock(&s->m);
    int ok = s->pending_token == 1 && s->active && !s->cancelled && s->next_input_id == input_id &&
             memcmp(token, s->token, 32) == 0;
    if (ok) {
        s->pending_token = 0;
        s->last_allow = (int)allow;
        s->decide_calls++;
        pthread_cond_broadcast(&s->cv);
    }
    pthread_mutex_unlock(&s->m);
    return ok ? UAT_V3_OK : UAT_V3_INVALID;
}

int uat_v3_cancel(const uat_v3_session* session, uint64_t input_id) {
    if (session == NULL) return UAT_V3_INVALID;
    ShimSession* s = (ShimSession*)session;
    pthread_mutex_lock(&s->m);
    if (!s->active || s->next_input_id != input_id) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    s->cancelled = 1;
    s->pending_token = 0;
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);
    return UAT_V3_OK;
}

void uat_v3_free(uint8_t* bytes, size_t len) {
    (void)len;
    if (bytes != NULL) {
        __sync_add_and_fetch(&g_frees, 1);
        free(bytes);
    }
}

int uat_v3_close(uat_v3_session* session) {
    if (session == NULL) return UAT_V3_INVALID;
    ShimSession* s = (ShimSession*)session;
    pthread_mutex_lock(&s->m);
    if (s->in_next != 0) g_close_overlap_next++;
    s->closed = 1;
    s->cancelled = 1;
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);

    int broken = s->broken;
    uint64_t submit_calls = s->submit_calls;
    uint64_t decide_calls = s->decide_calls;
    uint64_t next_calls_snapshot = (uint64_t)(s->step);
    int last_allow = s->last_allow;
    double last_end = s->last_next_end_ms;
    pthread_mutex_destroy(&s->m);
    pthread_cond_destroy(&s->cv);
    free(s);

    const char* path = getenv("UAT_V3_SHIM_STATS");
    if (path != NULL) {
        FILE* f = fopen(path, "w");
        if (f != NULL) {
            fprintf(f, "{\"allocs\":%ld,\"frees\":%ld,\"maxInNext\":%ld,\"closeOverlapNext\":%ld,"
                       "\"submitCalls\":%llu,\"decideCalls\":%llu,\"lastAllow\":%d,\"lastStep\":%llu,"
                       "\"lastNextEndMs\":%.3f,\"broken\":%d}\n",
                    g_allocs, g_frees, g_max_in_next, g_close_overlap_next,
                    (unsigned long long)submit_calls, (unsigned long long)decide_calls,
                    last_allow, (unsigned long long)next_calls_snapshot, last_end, broken);
            fclose(f);
        }
    }
    return broken ? UAT_V3_UNKNOWN : UAT_V3_OK;
}
