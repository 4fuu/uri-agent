// Test-only LD_PRELOAD interposer for uat_v3_* symbols. Never shipped or linked into dist/uat.node.
// Compiled into a temporary directory by tests on Linux.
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
    uint64_t respond_calls;
    uint64_t respond_deny_calls;
    uint64_t decide_allow0_calls;
    uint64_t decide_allow1_calls;
    uint64_t cross_kind_calls;
    uint64_t invalid_attempts;
    int step;
    int active;
    int in_next;
    int cancelled;
    int broken;
    int closed;
    int pending_token;
    int pending_is_callback;
    int last_allow;
    uint8_t token[32];
    double last_next_end_ms;
} ShimSession;

static volatile long g_allocs = 0;
static volatile long g_frees = 0;
static volatile long g_submit_total = 0;
static volatile long g_max_in_next = 0;
static volatile long g_close_overlap_next = 0;

static double mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1000000.0;
}

static void sleep_us(long us) {
    if (us <= 0) return;
    struct timespec ts;
    ts.tv_sec = us / 1000000L;
    ts.tv_nsec = (us % 1000000L) * 1000L;
    nanosleep(&ts, NULL);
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

static void make_token(ShimSession* s, ShimSession* locked_unused) {
    (void)locked_unused;
    for (int i = 0; i < 32; i++) {
        s->token[i] = (uint8_t)(0x40 + ((i + (int)s->submit_calls + s->step) % 60));
    }
}

static int emit_approval_kind(uat_v3_frame* out, ShimSession* s, const char* json_text, uint32_t frame_kind) {
    int is_callback = frame_kind == UAT_V3_CALLBACK;
    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += 5;
    pthread_mutex_lock(&s->m);
    while (s->pending_token && !s->cancelled) {
        if (pthread_cond_timedwait(&s->cv, &s->m, &deadline) != 0) break;
    }
    if (s->cancelled) {
        s->pending_token = 0;
        pthread_mutex_unlock(&s->m);
        return send_final_text(out, s, NULL);
    }
    if (s->pending_token) {
        s->broken = 1;
        s->active = 0;
        pthread_mutex_unlock(&s->m);
        return UAT_V3_UNKNOWN;
    }
    make_token(s, NULL);
    memcpy(out->token, s->token, 32);
    s->pending_token = 1;
    s->pending_is_callback = is_callback;
    pthread_mutex_unlock(&s->m);
    return send_json(out, frame_kind, json_text);
}

static int emit_approval(uat_v3_frame* out, ShimSession* s, const char* json_text, int is_callback) {
    return emit_approval_kind(out, s, json_text, is_callback ? UAT_V3_CALLBACK : UAT_V3_APPROVAL);
}

static int wait_for_decision_or_cancel(uat_v3_frame* out, ShimSession* s, const char* ok_text, int timeout_sec) {
    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += timeout_sec;
    pthread_mutex_lock(&s->m);
    while (s->pending_token && !s->cancelled) {
        if (pthread_cond_timedwait(&s->cv, &s->m, &deadline) != 0) break;
    }
    int cancelled = s->cancelled;
    int resolved = !s->pending_token;
    s->pending_token = 0;
    pthread_mutex_unlock(&s->m);
    if (cancelled || !resolved) {
        if (!cancelled) {
            pthread_mutex_lock(&s->m);
            s->broken = 1;
            s->active = 0;
            pthread_mutex_unlock(&s->m);
            return UAT_V3_UNKNOWN;
        }
        return send_final_text(out, s, NULL);
    }
    return send_final_text(out, s, ok_text);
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
    __sync_add_and_fetch(&g_submit_total, 1);
    s->next_input_id = s->submit_calls;
    s->step = 0;
    s->cancelled = 0;
    s->pending_token = 0;
    s->active = 1;
    *input_id = s->next_input_id;
    pthread_mutex_unlock(&s->m);
    return UAT_V3_OK;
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
    int step = s->step++;
    pthread_mutex_unlock(&s->m);

    int rc = UAT_V3_OK;
    const char* sc = scenario();
    if (strcmp(sc, "burst") == 0) {
        if (step < 60) {
            char buf[160];
            snprintf(buf, sizeof(buf), "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"chunk-%d\"}}", step);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else {
            rc = send_final_text(out, s, "burst-done");
        }
    } else if (strcmp(sc, "flood") == 0) {
        // 4000 rapid UPDATEs followed by APPROVAL then FINAL: only APPROVAL and FINAL may not be dropped.
        if (step < 4000) {
            char buf[256];
            snprintf(buf, sizeof(buf), "{\"update\":\"persisted\",\"event\":{\"sequence\":%d,\"kind\":\"assistant_text\",\"text\":\"flood-payload-%04d-pad\"}}", step + 1, step);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else if (step == 4000) {
            rc = emit_approval(out, s, "{\"name\":\"write\",\"arguments\":{\"path\":\"flood.txt\",\"content\":\"ok\"}}", 0);
        } else {
            rc = wait_for_decision_or_cancel(out, s, "flood-done", 5);
        }
    } else if (strcmp(sc, "malformed-requests") == 0) {
        if (step == 0) {
            rc = emit_approval(out, s, "not-json{{{", 0);
        } else if (step == 1) {
            rc = emit_approval(out, s, "{\"name\":\"write\",\"arguments\":\"not-object\"}", 0);
        } else if (step == 2) {
            rc = emit_approval(out, s, "{\"name\":\"\",\"arguments\":{}}", 0);
        } else if (step == 3) {
            rc = emit_approval(out, s, "{\"name\":\"write\",\"arguments\":{\"path\":\"valid.txt\"}}", 0);
        } else if (step == 4) {
            rc = emit_approval(out, s, "{\"name\":\"unregistered_host_tool\",\"arguments\":{\"x\":1}}", 1);
        } else if (step == 5) {
            rc = emit_approval(out, s, "{\"arguments\":123}", 1);
        } else {
            rc = wait_for_decision_or_cancel(out, s, "all-handled", 5);
        }
    } else if (strcmp(sc, "paced-persisted") == 0) {
        int count = getenv("UAT_V3_SHIM_PACE_COUNT") ? atoi(getenv("UAT_V3_SHIM_PACE_COUNT")) : 320;
        long delay_us = getenv("UAT_V3_SHIM_DELAY_US") ? atol(getenv("UAT_V3_SHIM_DELAY_US")) : 300;
        if (step < count) {
            sleep_us(delay_us);
            char buf[256];
            snprintf(buf, sizeof(buf), "{\"update\":\"persisted\",\"event\":{\"sequence\":%d,\"kind\":\"assistant_text\",\"text\":\"p%d\"}}", step + 1, step + 1);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else {
            rc = send_final_text(out, s, "paced-done");
        }
    } else if (strcmp(sc, "transients-then-persisted") == 0) {
        int pre = getenv("UAT_V3_SHIM_TRANSIENTS") ? atoi(getenv("UAT_V3_SHIM_TRANSIENTS")) : 300;
        long delay_us = getenv("UAT_V3_SHIM_DELAY_US") ? atol(getenv("UAT_V3_SHIM_DELAY_US")) : 300;
        if (step < pre) {
            sleep_us(delay_us);
            char buf[256];
            snprintf(buf, sizeof(buf), "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"t%d\"}}", step);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else if (step == pre) {
            sleep_us(delay_us);
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"persisted\",\"event\":{\"sequence\":10,\"kind\":\"assistant_text\",\"text\":\"persisted-10\"}}");
        } else {
            rc = send_final_text(out, s, "after-p10");
        }
    } else if (strcmp(sc, "gap") == 0) {
        if (step == 0) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"provisional\"}}");
        } else if (step == 1) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"gap\",\"after\":4}");
        } else if (step == 2) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"persisted\",\"event\":{\"sequence\":5,\"at\":\"2027-01-02T00:00:00Z\",\"kind\":\"assistant_text\",\"text\":\"replayed\"}}");
        } else if (step == 3) {
            rc = emit_approval(out, s, "{\"name\":\"write\",\"arguments\":{\"path\":\"x.txt\",\"content\":\"v\"}}", 0);
        } else {
            rc = wait_for_decision_or_cancel(out, s, "final-after-decide", 5);
        }
    } else if (strcmp(sc, "hook-timeout-late") == 0) {
        if (step == 0) {
            rc = emit_approval_kind(out, s, "{\"hook\":\"before_input\",\"text_blocks\":1,\"image_blocks\":0}", UAT_V3_HOOK);
        } else {
            struct timespec deadline;
            clock_gettime(CLOCK_REALTIME, &deadline);
            deadline.tv_nsec += 300L * 1000000L;
            if (deadline.tv_nsec >= 1000000000L) { deadline.tv_sec += 1; deadline.tv_nsec -= 1000000000L; }
            pthread_mutex_lock(&s->m);
            while (s->pending_token && !s->cancelled) {
                if (pthread_cond_timedwait(&s->cv, &s->m, &deadline) != 0) break;
            }
            int cancelled = s->cancelled;
            pthread_mutex_unlock(&s->m);
            if (cancelled) {
                rc = send_final_text(out, s, NULL);
            } else {
                pthread_mutex_lock(&s->m);
                s->pending_token = 0; // timeout expires native token; late answers ignored
                s->active = 0;
                pthread_mutex_unlock(&s->m);
                out->kind = UAT_V3_FINAL;
                out->status = UAT_V3_HOOK_TIMEOUT;
                out->bytes = NULL;
                out->len = 0;
                rc = UAT_V3_OK;
            }
        }
    } else if (strcmp(sc, "budget-lookalike-flood") == 0) {
        if (step < 1200) {
            char buf[256];
            if (step % 2 == 0) {
                snprintf(buf, sizeof(buf), "{\"update\":\"persisted\",\"event\":{\"sequence\":%d,\"kind\":\"tool_call\",\"arguments\":{\"update\":\"budget\",\"path\":\"p%d\"}}}", step + 1, step);
            } else {
                snprintf(buf, sizeof(buf), "{\"event\":{\"meta\":{\"update\":\"budget\"},\"kind\":\"assistant_text\"},\"update\":\"transient\"}");
            }
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else if (step == 1200) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"budget\",\"usage\":{\"model_calls\":0,\"input_tokens\":0,\"output_tokens\":0,\"reasoning_tokens\":0,\"cache_read_tokens\":0,\"cache_write_tokens\":0,\"total_tokens\":0,\"cost_usd\":0,\"usage_reports\":0,\"unpriced_reports\":0,\"unreported_calls\":0},\"exceeded\":null}");
        } else if (step < 2401) {
            char buf[256];
            snprintf(buf, sizeof(buf), "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"nested\":{\"update\":\"budget\"},\"text\":\"t%d\"}}", step);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else if (step == 2401) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"exceeded\":\"model_calls\",\"usage\":{\"model_calls\":1,\"input_tokens\":10,\"output_tokens\":5,\"reasoning_tokens\":0,\"cache_read_tokens\":0,\"cache_write_tokens\":0,\"total_tokens\":15,\"cost_usd\":0.6,\"usage_reports\":1,\"unpriced_reports\":0,\"unreported_calls\":0},\"update\":\"budget\"}");
        } else {
            pthread_mutex_lock(&s->m);
            s->active = 0;
            s->pending_token = 0;
            pthread_mutex_unlock(&s->m);
            out->kind = UAT_V3_FINAL;
            out->status = UAT_V3_BUDGET_EXCEEDED;
            out->bytes = NULL;
            out->len = 0;
            rc = UAT_V3_OK;
        }
    } else if (strcmp(sc, "budget-slow-flood") == 0) {
        if (step < 3000) {
            char buf[256];
            snprintf(buf, sizeof(buf), "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"flood-%d\"}}", step);
            rc = send_json(out, UAT_V3_UPDATE, buf);
        } else if (step == 3000) {
            rc = send_json(out, UAT_V3_UPDATE, "{\"update\":\"budget\",\"usage\":{\"model_calls\":1,\"input_tokens\":10,\"output_tokens\":5,\"reasoning_tokens\":0,\"cache_read_tokens\":0,\"cache_write_tokens\":0,\"total_tokens\":15,\"cost_usd\":0.6,\"usage_reports\":1,\"unpriced_reports\":0,\"unreported_calls\":0},\"exceeded\":\"model_calls\"}");
        } else {
            pthread_mutex_lock(&s->m);
            s->active = 0;
            s->pending_token = 0;
            pthread_mutex_unlock(&s->m);
            out->kind = UAT_V3_FINAL;
            out->status = UAT_V3_BUDGET_EXCEEDED;
            out->bytes = NULL;
            out->len = 0;
            rc = UAT_V3_OK;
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
    } else if (strcmp(sc, "hang-approval") == 0 || strcmp(sc, "hang-callback") == 0) {
        int is_cb = strcmp(sc, "hang-callback") == 0;
        if (step == 0) {
            rc = emit_approval(out, s, is_cb ? "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":7}}" : "{\"name\":\"bash\",\"arguments\":{\"command\":\"echo hi\"}}", is_cb);
        } else {
            // Model a native reader blocked after a frame until cancel or timeout.
            rc = wait_for_decision_or_cancel(out, s, "unexpected-noncancel", 3);
        }
    } else if (strcmp(sc, "callback-flow") == 0) {
        if (step == 0) {
            rc = emit_approval(out, s, "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":42}}", 0);
        } else if (step == 1) {
            rc = emit_approval(out, s, "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":42}}", 1);
        } else {
            rc = wait_for_decision_or_cancel(out, s, "ticket-flow-done", 5);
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
    if (s->pending_is_callback && s->pending_token == 1) {
        s->cross_kind_calls++;
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    int ok = s->pending_token == 1 && s->active && !s->cancelled && s->next_input_id == input_id &&
             memcmp(token, s->token, 32) == 0;
    if (ok) {
        s->pending_token = 0;
        s->last_allow = (int)allow;
        s->decide_calls++;
        if (allow == 0) s->decide_allow0_calls++; else s->decide_allow1_calls++;
        pthread_cond_broadcast(&s->cv);
    } else {
        s->invalid_attempts++;
    }
    pthread_mutex_unlock(&s->m);
    return ok ? UAT_V3_OK : UAT_V3_INVALID;
}

int uat_v3_respond(const uat_v3_session* session, uint64_t input_id, const uint8_t token[32], const char* response_json) {
    if (session == NULL || token == NULL || response_json == NULL) return UAT_V3_INVALID;
    ShimSession* s = (ShimSession*)session;
    pthread_mutex_lock(&s->m);
    if (!s->pending_is_callback && s->pending_token == 1) {
        s->cross_kind_calls++;
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    int valid_shape = strstr(response_json, "\"ok\":true") != NULL || strstr(response_json, "\"ok\":false") != NULL;
    int ok = valid_shape && s->pending_token == 1 && s->active && !s->cancelled && s->next_input_id == input_id &&
             memcmp(token, s->token, 32) == 0;
    if (ok) {
        s->pending_token = 0;
        s->respond_calls++;
        if (strstr(response_json, "\"ok\":false") != NULL) s->respond_deny_calls++;
        pthread_cond_broadcast(&s->cv);
    } else {
        s->invalid_attempts++;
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
    uint64_t respond_calls = s->respond_calls;
    uint64_t respond_deny_calls = s->respond_deny_calls;
    uint64_t decide_allow0_calls = s->decide_allow0_calls;
    uint64_t decide_allow1_calls = s->decide_allow1_calls;
    uint64_t cross_kind_calls = s->cross_kind_calls;
    uint64_t invalid_attempts = s->invalid_attempts;
    int step_snapshot = s->step;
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
                       "\"submitCalls\":%llu,\"decideCalls\":%llu,\"respondCalls\":%llu,\"respondDenyCalls\":%llu,"
                       "\"decideAllow0\":%llu,\"decideAllow1\":%llu,\"crossKind\":%llu,\"invalidAttempts\":%llu,"
                       "\"lastAllow\":%d,\"lastStep\":%d,\"lastNextEndMs\":%.3f,\"broken\":%d,\"submitTotal\":%ld}\n",
                    g_allocs, g_frees, g_max_in_next, g_close_overlap_next,
                    (unsigned long long)submit_calls, (unsigned long long)decide_calls,
                    (unsigned long long)respond_calls, (unsigned long long)respond_deny_calls,
                    (unsigned long long)decide_allow0_calls, (unsigned long long)decide_allow1_calls,
                    (unsigned long long)cross_kind_calls, (unsigned long long)invalid_attempts,
                    last_allow, step_snapshot, last_end, broken, g_submit_total);
            fclose(f);
        }
    }
    return broken ? UAT_V3_UNKNOWN : UAT_V3_OK;
}
