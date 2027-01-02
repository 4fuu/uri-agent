// Test-only LD_PRELOAD interposer for v3 task queue C symbols. Never linked into dist/uat.node.
#include <uat.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define MAX_TOKENS 32
#define MAX_RESULTS 32
#define MAX_CMD_LOG 32

#define HUGE_OP_BASE 9007199254740993ULL
#define HUGE_INPUT_BASE 18446744073709551000ULL
#define HUGE_CMD_BASE 13000000000000000001ULL

typedef struct {
    int used;
    int consumed;
    uint64_t op_id;
    uint32_t kind;
    uint8_t token[32];
    uint32_t allow;
    char response[512];
} TokenSlot;

typedef struct {
    uint64_t cmd_op_id;
    int32_t status;
    char json[1024];
} PendingResult;

typedef struct {
    pthread_mutex_t m;
    pthread_cond_t cv;
    int is_queue;
    int closing;
    int shutdown;
    int closed;
    int broken;
    int in_next_ex;
    long max_in_next_ex;
    long close_overlap_next_ex;
    uint64_t submit_calls;
    uint64_t command_calls;
    uint64_t next_ex_calls;
    uint64_t next_calls;
    uint64_t cancel_calls;
    uint64_t decide_calls;
    uint64_t respond_calls;
    uint64_t shutdown_calls;
    uint64_t close_calls;
    uint64_t wrong_op_or_token;
    uint64_t decide_after_shutdown;
    int step;
    uint64_t results_sent;
    uint64_t results_queued;
    int finals_sent;
    char commands[MAX_CMD_LOG][1024];
    int command_count;
    PendingResult results[MAX_RESULTS];
    TokenSlot tokens[MAX_TOKENS];
    int token_count;
    double first_next_ex_ms;
} ShimQ;

static volatile long g_allocs = 0;
static volatile long g_frees = 0;
static volatile long g_next_calls = 0;
static volatile long g_cancel_calls = 0;

static double mono_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1000000.0;
}

static const char* scenario(void) {
    const char* s = getenv("UAT_QSHIM_SCENARIO");
    return s != NULL ? s : "huge-op-and-input-ids";
}

static int wait_ms(ShimQ* s, long ms) {
    struct timespec deadline;
    clock_gettime(CLOCK_REALTIME, &deadline);
    deadline.tv_sec += ms / 1000;
    deadline.tv_nsec += (ms % 1000) * 1000000L;
    if (deadline.tv_nsec >= 1000000000L) {
        deadline.tv_sec += 1;
        deadline.tv_nsec -= 1000000000L;
    }
    pthread_cond_timedwait(&s->cv, &s->m, &deadline);
    return !s->broken && !s->closed;
}

static int alloc_frame(uat_v3_frame* out, uint32_t kind, int32_t status, uint64_t input_id, const char* text) {
    out->kind = kind;
    out->status = status;
    out->input_id = input_id;
    if (text == NULL || text[0] == '\0') {
        out->bytes = NULL;
        out->len = 0;
        return UAT_V3_OK;
    }
    size_t n = strlen(text);
    uint8_t* buf = (uint8_t*)malloc(n);
    if (buf == NULL) return UAT_V3_UNKNOWN;
    memcpy(buf, text, n);
    out->bytes = buf;
    out->len = n;
    __sync_add_and_fetch(&g_allocs, 1);
    return UAT_V3_OK;
}

static void add_token_locked(ShimQ* s, uat_v3_frame* out, uint64_t op_id, uint32_t kind, int seed) {
    TokenSlot* slot = &s->tokens[s->token_count++];
    slot->used = 1;
    slot->consumed = 0;
    slot->op_id = op_id;
    slot->kind = kind;
    slot->allow = 0;
    slot->response[0] = '\0';
    for (int i = 0; i < 32; i++) slot->token[i] = (uint8_t)(seed + i);
    memcpy(out->token, slot->token, 32);
}

static void queue_result_locked(ShimQ* s, uint64_t cmd_op_id, int32_t status, const char* json_text) {
    if (s->results_queued >= MAX_RESULTS) return;
    PendingResult* r = &s->results[s->results_queued++];
    r->cmd_op_id = cmd_op_id;
    r->status = status;
    if (json_text != NULL) snprintf(r->json, sizeof(r->json), "%s", json_text);
    else r->json[0] = '\0';
    pthread_cond_broadcast(&s->cv);
}

static int has_pending_result_locked(ShimQ* s) {
    uint64_t sent = s->results_sent;
    return sent < s->results_queued;
}

static int emit_next_result_locked(ShimQ* s, uat_v3_frame* out, uint64_t* op_out) {
    PendingResult* r = &s->results[s->results_sent++];
    *op_out = r->cmd_op_id;
    int rc = alloc_frame(out, UAT_V3_RESULT, r->status, 0, r->status == UAT_V3_OK ? r->json : NULL);
    return rc;
}

static uint64_t submit_op_for(ShimQ* s, uint64_t idx) {
    (void)s;
    const char* sc = scenario();
    if (strcmp(sc, "huge-op-and-input-ids") == 0) return HUGE_OP_BASE + idx;
    if (strcmp(sc, "next-ex-unknown-active") == 0) return 41ULL + idx;
    if (strcmp(sc, "queue-slow-flood") == 0) return 51ULL + idx;
    if (strcmp(sc, "close-inside-callback") == 0) return 61ULL + idx;
    if (strcmp(sc, "cancel-entries") == 0) return 61ULL + idx;
    return 41ULL + idx;
}

int uat_v3_open(const char* options_json, uat_v3_session** out, const char** session_id) {
    if (options_json == NULL || out == NULL || session_id == NULL) return UAT_V3_INVALID;
    *out = NULL;
    *session_id = NULL;
    ShimQ* s = (ShimQ*)calloc(1, sizeof(ShimQ));
    if (s == NULL) return UAT_V3_FAILED;
    pthread_mutex_init(&s->m, NULL);
    pthread_cond_init(&s->cv, NULL);
    s->is_queue = strstr(options_json, "\"queue\":true") != NULL;
    *out = (uat_v3_session*)s;
    *session_id = "shim-q-session-0001";
    return UAT_V3_OK;
}

int uat_v3_submit(const uat_v3_session* session, const char* input_json, uint64_t* op_id) {
    (void)input_json;
    if (session == NULL || op_id == NULL) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    *op_id = 0;
    pthread_mutex_lock(&s->m);
    if (!s->is_queue || s->closing || s->shutdown || s->closed || s->broken) {
        pthread_mutex_unlock(&s->m);
        return s->broken ? UAT_V3_UNKNOWN : UAT_V3_INVALID;
    }
    s->submit_calls++;
    *op_id = submit_op_for(s, s->submit_calls - 1);
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);
    return UAT_V3_OK;
}

int uat_v3_command(const uat_v3_session* session, const char* command_json, uint64_t* op_id) {
    if (session == NULL || command_json == NULL || op_id == NULL) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    *op_id = 0;
    pthread_mutex_lock(&s->m);
    if (!s->is_queue || s->closing || s->shutdown || s->closed || s->broken) {
        pthread_mutex_unlock(&s->m);
        return s->broken ? UAT_V3_UNKNOWN : UAT_V3_INVALID;
    }
    if (strcmp(scenario(), "command-unknown-poisons") == 0) {
        s->command_calls++;
        s->broken = 1;
        pthread_mutex_unlock(&s->m);
        return UAT_V3_UNKNOWN;
    }
    uint64_t cmd_id = (strcmp(scenario(), "huge-op-and-input-ids") == 0)
        ? HUGE_CMD_BASE + s->command_calls
        : 5001ULL + s->command_calls;
    s->command_calls++;
    if (s->command_count < MAX_CMD_LOG) {
        snprintf(s->commands[s->command_count], sizeof(s->commands[0]), "%s", command_json);
        s->command_count++;
    }
    if (strstr(command_json, "\"op\":\"get\"") != NULL) {
        queue_result_locked(s, cmd_id, UAT_V3_OK, "{\"input_id\":\"9007199254740999\",\"state\":\"running\",\"status\":null}");
    } else if (strstr(command_json, "\"op\":\"cancel\"") != NULL) {
        queue_result_locked(s, cmd_id, UAT_V3_OK, "{\"input_id\":null,\"absorbed_by\":null}");
    } else {
        queue_result_locked(s, cmd_id, UAT_V3_INVALID, NULL);
    }
    *op_id = cmd_id;
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);
    return UAT_V3_OK;
}

int uat_v3_next(const uat_v3_session* session, uat_v3_frame* out) {
    (void)out;
    __sync_add_and_fetch(&g_next_calls, 1);
    if (session != NULL) ((ShimQ*)session)->next_calls++;
    return UAT_V3_INVALID;
}

int uat_v3_cancel(const uat_v3_session* session, uint64_t input_id) {
    (void)input_id;
    __sync_add_and_fetch(&g_cancel_calls, 1);
    if (session != NULL) ((ShimQ*)session)->cancel_calls++;
    return UAT_V3_INVALID;
}

int uat_v3_shutdown(const uat_v3_session* session) {
    if (session == NULL) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    pthread_mutex_lock(&s->m);
    if (!s->is_queue) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    s->shutdown_calls++;
    s->shutdown = 1;
    s->closing = 1;
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);
    return UAT_V3_OK;
}

static int answer_slot(ShimQ* s, uint64_t op_id, const uint8_t* token, uint32_t kind_filter, uint32_t allow, const char* resp) {
    if (s->broken || s->closed || s->shutdown) {
        s->decide_after_shutdown++;
        return UAT_V3_INVALID;
    }
    for (int i = 0; i < s->token_count; i++) {
        TokenSlot* t = &s->tokens[i];
        if (!t->used || t->consumed) continue;
        int kind_ok = (kind_filter == UAT_V3_CALLBACK) ? (t->kind == UAT_V3_CALLBACK) : (t->kind != UAT_V3_CALLBACK);
        if (kind_ok && t->op_id == op_id && memcmp(t->token, token, 32) == 0) {
            t->consumed = 1;
            t->allow = allow;
            if (resp != NULL) snprintf(t->response, sizeof(t->response), "%s", resp);
            if (kind_filter == UAT_V3_CALLBACK) s->respond_calls++;
            else s->decide_calls++;
            pthread_cond_broadcast(&s->cv);
            return UAT_V3_OK;
        }
    }
    s->wrong_op_or_token++;
    pthread_cond_broadcast(&s->cv);
    return UAT_V3_INVALID;
}

int uat_v3_decide(const uat_v3_session* session, uint64_t op_id, const uint8_t token[32], uint32_t allow) {
    if (session == NULL || token == NULL || allow > 1) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    pthread_mutex_lock(&s->m);
    int rc = answer_slot(s, op_id, token, UAT_V3_APPROVAL, allow, NULL);
    pthread_mutex_unlock(&s->m);
    return rc;
}

int uat_v3_respond(const uat_v3_session* session, uint64_t op_id, const uint8_t token[32], const char* response_json) {
    if (session == NULL || token == NULL || response_json == NULL) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    pthread_mutex_lock(&s->m);
    int rc = answer_slot(s, op_id, token, UAT_V3_CALLBACK, 1, response_json);
    pthread_mutex_unlock(&s->m);
    return rc;
}

void uat_v3_free(uint8_t* bytes, size_t len) {
    (void)len;
    if (bytes != NULL) {
        __sync_add_and_fetch(&g_frees, 1);
        free(bytes);
    }
}

// Produce next scripted frame for scenarios. Caller holds s->m.
// Returns 1 if produced, 0 to keep waiting (caller condwaits), -1 on terminal error/closed.
static int produce_frame(ShimQ* s, uat_v3_frame* out, uint64_t* op_out) {
    const char* sc = scenario();
    memset(out, 0, sizeof(*out));
    *op_out = 0;

    if (s->broken || s->closed || s->shutdown) return 0;

    if (has_pending_result_locked(s) &&
        strcmp(sc, "next-ex-unknown-active") != 0 && strcmp(sc, "command-unknown-poisons") != 0) {
        return emit_next_result_locked(s, out, op_out) == UAT_V3_OK ? 1 : -1;
    }

    if (strcmp(sc, "close-wakes-idle-reader") == 0 || strcmp(sc, "command-unknown-poisons") == 0) {
        return 0;
    }

    if (strcmp(sc, "next-ex-unknown-idle") == 0) {
        if (s->step == 0) {
            s->step++;
            *op_out = 0;
            return alloc_frame(out, UAT_V3_UPDATE, UAT_V3_OK, 0,
                "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"session-idle-update\"}}") == UAT_V3_OK ? 1 : -1;
        }
        if (s->first_next_ex_ms == 0) s->first_next_ex_ms = mono_ms();
        if (mono_ms() - s->first_next_ex_ms < 80.0) return 0;
        s->broken = 1;
        return -1;
    }

    if (strcmp(sc, "next-ex-unknown-active") == 0) {
        if (s->step == 0 && s->submit_calls >= 1) {
            s->step++;
            *op_out = 41;
            int rc = alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, 777, "{\"input_id\":\"777\",\"kind\":\"prompt\"}");
            return rc == UAT_V3_OK ? 1 : -1;
        }
        if (s->step == 1) {
            s->step++;
            *op_out = 41;
            out->input_id = 777;
            add_token_locked(s, out, 41, UAT_V3_APPROVAL, 0x31);
            return alloc_frame(out, UAT_V3_APPROVAL, UAT_V3_OK, 777,
                "{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}") == UAT_V3_OK ? 1 : -1;
        }
        if (s->step >= 2 && !s->shutdown) {
            if (s->submit_calls >= 2 && s->command_calls >= 1 && s->tokens[0].used) {
                if (s->first_next_ex_ms == 0) s->first_next_ex_ms = mono_ms();
                if (mono_ms() - s->first_next_ex_ms >= 60.0) {
                    s->broken = 1;
                    return -1;
                }
            }
            return 0;
        }
        return 0;
    }

    if (strcmp(sc, "huge-op-and-input-ids") == 0) {
        if (s->submit_calls < 2) return 0;
        int st = s->step;
        if (st == 0) {
            s->step++;
            *op_out = HUGE_OP_BASE;
            add_token_locked(s, out, HUGE_OP_BASE, UAT_V3_HOOK, 0x11);
            return alloc_frame(out, UAT_V3_HOOK, UAT_V3_OK, 0,
                "{\"hook\":\"before_input\",\"text_blocks\":1,\"image_blocks\":0}") == UAT_V3_OK ? 1 : -1;
        }
        if (st == 1) {
            s->step++;
            *op_out = HUGE_OP_BASE + 1;
            add_token_locked(s, out, HUGE_OP_BASE + 1, UAT_V3_HOOK, 0x22);
            return alloc_frame(out, UAT_V3_HOOK, UAT_V3_OK, 0,
                "{\"hook\":\"before_input\",\"text_blocks\":1,\"image_blocks\":0}") == UAT_V3_OK ? 1 : -1;
        }
        // Slots 0 and 1 are the two before_input hooks. Wait for both before ACCEPTED.
        if (st == 2 && !(s->tokens[0].consumed && s->tokens[1].consumed)) return 0;
        if (st == 2 || st == 3) {
            uint64_t op = (st == 2) ? HUGE_OP_BASE : HUGE_OP_BASE + 1;
            uint64_t in_id = (st == 2) ? HUGE_INPUT_BASE : HUGE_INPUT_BASE + 1;
            s->step++;
            *op_out = op;
            char buf[128];
            snprintf(buf, sizeof(buf), "{\"input_id\":\"%llu\",\"kind\":\"prompt\"}", (unsigned long long)in_id);
            return alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, in_id, buf) == UAT_V3_OK ? 1 : -1;
        }
        if (st == 4 || st == 5 || st == 6) {
            s->step++;
            if (st == 4) {
                *op_out = HUGE_OP_BASE;
                add_token_locked(s, out, HUGE_OP_BASE, UAT_V3_APPROVAL, 0x33);
                out->input_id = HUGE_INPUT_BASE;
                return alloc_frame(out, UAT_V3_APPROVAL, UAT_V3_OK, HUGE_INPUT_BASE,
                    "{\"name\":\"write\",\"arguments\":{\"path\":\"a.txt\"}}") == UAT_V3_OK ? 1 : -1;
            }
            if (st == 5) {
                *op_out = HUGE_OP_BASE + 1;
                add_token_locked(s, out, HUGE_OP_BASE + 1, UAT_V3_CALLBACK, 0x44);
                out->input_id = HUGE_INPUT_BASE + 1;
                return alloc_frame(out, UAT_V3_CALLBACK, UAT_V3_OK, HUGE_INPUT_BASE + 1,
                    "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":7}}") == UAT_V3_OK ? 1 : -1;
            }
            *op_out = HUGE_OP_BASE + 1;
            add_token_locked(s, out, HUGE_OP_BASE + 1, UAT_V3_HOOK, 0x55);
            out->input_id = HUGE_INPUT_BASE + 1;
            return alloc_frame(out, UAT_V3_HOOK, UAT_V3_OK, HUGE_INPUT_BASE + 1,
                "{\"hook\":\"before_model\",\"attempt\":1,\"estimated_context\":42}") == UAT_V3_OK ? 1 : -1;
        }
        if (st >= 7 && !(s->tokens[2].consumed && s->tokens[3].consumed && s->tokens[4].consumed)) return 0;
        if (s->finals_sent == 0) {
            s->finals_sent = 1;
            *op_out = HUGE_OP_BASE;
            out->input_id = HUGE_INPUT_BASE;
            return alloc_frame(out, UAT_V3_FINAL, UAT_V3_OK, HUGE_INPUT_BASE,
                "{\"input_id\":\"18446744073709551000\",\"kind\":\"prompt\",\"state\":\"completed\",\"status\":0,\"text\":\"final-A\",\"absorbed_by\":null}") == UAT_V3_OK ? 1 : -1;
        }
        if (s->finals_sent == 1) {
            s->finals_sent = 2;
            *op_out = HUGE_OP_BASE + 1;
            out->input_id = HUGE_INPUT_BASE + 1;
            return alloc_frame(out, UAT_V3_FINAL, UAT_V3_OK, HUGE_INPUT_BASE + 1,
                "{\"input_id\":\"18446744073709551001\",\"kind\":\"prompt\",\"state\":\"completed\",\"status\":0,\"text\":\"final-B\",\"absorbed_by\":null}") == UAT_V3_OK ? 1 : -1;
        }
        return 0;
    }

    if (strcmp(sc, "queue-slow-flood") == 0) {
        int st = s->step;
        if (st < 1505 && s->submit_calls < 2) return 0;
        // Layout: 2 ACCEPTED, 1500 UPDATEs (with control frames interleaved at fixed steps), then 2 FINALs.
        if (st == 0 || st == 1) {
            s->step++;
            uint64_t op = (st == 0) ? 51 : 52;
            uint64_t in_id = (st == 0) ? 9007199254740999ULL : 9007199254740998ULL;
            *op_out = op;
            char buf[128];
            snprintf(buf, sizeof(buf), "{\"input_id\":\"%llu\",\"kind\":\"prompt\"}", (unsigned long long)in_id);
            return alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, in_id, buf) == UAT_V3_OK ? 1 : -1;
        }
        if (st >= 2 && st < 1505) {
            if (st == 100) {
                s->step++;
                *op_out = 51;
                add_token_locked(s, out, 51, UAT_V3_APPROVAL, 0x61);
                return alloc_frame(out, UAT_V3_APPROVAL, UAT_V3_OK, 9007199254740999ULL,
                    "{\"name\":\"write\",\"arguments\":{\"path\":\"flood-51.txt\"}}") == UAT_V3_OK ? 1 : -1;
            }
            if (st == 200) {
                s->step++;
                *op_out = 52;
                add_token_locked(s, out, 52, UAT_V3_APPROVAL, 0x62);
                return alloc_frame(out, UAT_V3_APPROVAL, UAT_V3_OK, 9007199254740998ULL,
                    "{\"name\":\"write\",\"arguments\":{\"path\":\"flood-52.txt\"}}") == UAT_V3_OK ? 1 : -1;
            }
            if (st == 300) {
                s->step++;
                *op_out = 52;
                add_token_locked(s, out, 52, UAT_V3_HOOK, 0x63);
                return alloc_frame(out, UAT_V3_HOOK, UAT_V3_OK, 9007199254740998ULL,
                    "{\"hook\":\"before_model\",\"attempt\":1,\"estimated_context\":77}") == UAT_V3_OK ? 1 : -1;
            }
            // Non-control steps emit 1500 non-budget UPDATEs (counting only non-control steps).
            int non_control_index = st - 2 - (st > 100 ? 1 : 0) - (st > 200 ? 1 : 0) - (st > 300 ? 1 : 0);
            if (non_control_index < 1500) {
                s->step++;
                *op_out = 51;
                char buf[256];
                if (non_control_index % 2 == 0) {
                    snprintf(buf, sizeof(buf), "{\"update\":\"transient\",\"event\":{\"kind\":\"assistant_text\",\"text\":\"flood-%d\"}}", non_control_index);
                } else {
                    snprintf(buf, sizeof(buf), "{\"update\":\"persisted\",\"event\":{\"sequence\":%d,\"arguments\":{\"update\":\"budget\"}}}", non_control_index + 1);
                }
                return alloc_frame(out, UAT_V3_UPDATE, UAT_V3_OK, 9007199254740999ULL, buf) == UAT_V3_OK ? 1 : -1;
            }
        }
        // Remaining steps: 2 FINALs once all 3 host tokens answered (or after a grace period so FINALs arrive even if slow approver).
        if (s->finals_sent == 0) {
            if (!(s->tokens[0].consumed && s->tokens[1].consumed && s->tokens[2].consumed)) return 0;
            s->finals_sent = 1;
            *op_out = 51;
            return alloc_frame(out, UAT_V3_FINAL, UAT_V3_OK, 9007199254740999ULL,
                "{\"input_id\":\"9007199254740999\",\"kind\":\"prompt\",\"state\":\"completed\",\"status\":0,\"text\":\"final-flood-51\"}") == UAT_V3_OK ? 1 : -1;
        }
        if (s->finals_sent == 1) {
            s->finals_sent = 2;
            *op_out = 52;
            return alloc_frame(out, UAT_V3_FINAL, UAT_V3_OK, 9007199254740998ULL,
                "{\"input_id\":\"9007199254740998\",\"kind\":\"prompt\",\"state\":\"completed\",\"status\":0,\"text\":\"final-flood-52\"}") == UAT_V3_OK ? 1 : -1;
        }
        return 0;
    }

    if (strcmp(sc, "cancel-entries") == 0) {
        const char* sub = getenv("UAT_QSHIM_SUB");
        if (sub == NULL) sub = "cb-pre";
        int st = s->step;
        if (strcmp(sub, "cb-pre") == 0) {
            if (s->submit_calls < 1 || st >= 2) return 0;
            s->step++;
            *op_out = 61;
            if (st == 0) {
                return alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, 777, "{\"input_id\":\"777\",\"kind\":\"prompt\"}") == UAT_V3_OK ? 1 : -1;
            }
            add_token_locked(s, out, 61, UAT_V3_CALLBACK, 0x81);
            return alloc_frame(out, UAT_V3_CALLBACK, UAT_V3_OK, 777,
                "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":1}}") == UAT_V3_OK ? 1 : -1;
        }
        if (strcmp(sub, "cb-neighbor") == 0) {
            if (s->submit_calls < 2 || st >= 4) return 0;
            s->step++;
            if (st == 0 || st == 1) {
                uint64_t op = (st == 0) ? 61 : 62;
                uint64_t iid = (st == 0) ? 777 : 778;
                *op_out = op;
                char buf[64];
                snprintf(buf, sizeof(buf), "{\"input_id\":\"%llu\",\"kind\":\"prompt\"}", (unsigned long long)iid);
                return alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, iid, buf) == UAT_V3_OK ? 1 : -1;
            }
            uint64_t op = (st == 2) ? 61 : 62;
            *op_out = op;
            add_token_locked(s, out, op, UAT_V3_CALLBACK, st == 2 ? 0x81 : 0x82);
            return alloc_frame(out, UAT_V3_CALLBACK, UAT_V3_OK, st == 2 ? 777 : 778,
                st == 2 ? "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":1}}" : "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":2}}") == UAT_V3_OK ? 1 : -1;
        }
        if (strcmp(sub, "ap-pre") == 0) {
            if (s->submit_calls < 1 || st >= 2) return 0;
            s->step++;
            *op_out = 61;
            if (st == 0) {
                return alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, 777, "{\"input_id\":\"777\",\"kind\":\"prompt\"}") == UAT_V3_OK ? 1 : -1;
            }
            add_token_locked(s, out, 61, UAT_V3_APPROVAL, 0x91);
            return alloc_frame(out, UAT_V3_APPROVAL, UAT_V3_OK, 777,
                "{\"name\":\"write\",\"arguments\":{\"path\":\"x.txt\"}}") == UAT_V3_OK ? 1 : -1;
        }
        if (strcmp(sub, "hk-after-accept") == 0) {
            if (s->submit_calls < 1 || st >= 2) return 0;
            s->step++;
            *op_out = 61;
            if (st == 0) {
                return alloc_frame(out, UAT_V3_ACCEPTED, UAT_V3_OK, 777, "{\"input_id\":\"777\",\"kind\":\"prompt\"}") == UAT_V3_OK ? 1 : -1;
            }
            add_token_locked(s, out, 61, UAT_V3_HOOK, 0xB1);
            return alloc_frame(out, UAT_V3_HOOK, UAT_V3_OK, 777,
                "{\"hook\":\"before_model\",\"attempt\":1,\"estimated_context\":10}") == UAT_V3_OK ? 1 : -1;
        }
        if (strcmp(sub, "hk-pre") == 0) {
            if (s->submit_calls < 2 || st >= 2) return 0;
            s->step++;
            uint64_t op = (st == 0) ? 61 : 62;
            *op_out = op;
            add_token_locked(s, out, op, UAT_V3_HOOK, st == 0 ? 0xA1 : 0xA2);
            return alloc_frame(out, UAT_V3_HOOK, UAT_V3_OK, 0,
                "{\"hook\":\"before_input\",\"text_blocks\":1,\"image_blocks\":0}") == UAT_V3_OK ? 1 : -1;
        }
        return 0;
    }

    if (strcmp(sc, "close-inside-callback") == 0) {
        if (s->submit_calls < 1) return 0;
        if (s->step == 0) {
            s->step++;
            *op_out = 61;
            add_token_locked(s, out, 61, UAT_V3_APPROVAL, 0x71);
            return alloc_frame(out, UAT_V3_APPROVAL, UAT_V3_OK, 61,
                "{\"name\":\"bash\",\"arguments\":{\"command\":\"echo hi\"}}") == UAT_V3_OK ? 1 : -1;
        }
        if (s->step == 1) {
            s->step++;
            *op_out = 61;
            add_token_locked(s, out, 61, UAT_V3_CALLBACK, 0x72);
            return alloc_frame(out, UAT_V3_CALLBACK, UAT_V3_OK, 61,
                "{\"name\":\"lookup_ticket\",\"arguments\":{\"id\":1}}") == UAT_V3_OK ? 1 : -1;
        }
        return 0;
    }

    return -1;
}

int uat_v3_next_ex(const uat_v3_session* session, uat_v3_frame* out, uint64_t* op_id) {
    if (session == NULL || out == NULL || op_id == NULL) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    *op_id = 0;

    pthread_mutex_lock(&s->m);
    s->next_ex_calls++;
    if (!s->is_queue || s->in_next_ex != 0) {
        pthread_mutex_unlock(&s->m);
        return UAT_V3_INVALID;
    }
    s->in_next_ex = 1;
    if (s->max_in_next_ex < s->in_next_ex) s->max_in_next_ex = s->in_next_ex;

    double start_ms = mono_ms();
    int rc = UAT_V3_OK;

    for (;;) {
        if (s->closed || s->broken) { rc = UAT_V3_UNKNOWN; break; }
        if (s->shutdown) {
            *op_id = 0;
            rc = alloc_frame(out, UAT_V3_CLOSED, 0, 0, NULL);
            break;
        }
        int pr = produce_frame(s, out, op_id);
        if (pr == 1) { rc = UAT_V3_OK; break; }
        if (pr == -1) {
            if (s->shutdown) {
                *op_id = 0;
                rc = alloc_frame(out, UAT_V3_CLOSED, 0, 0, NULL);
            } else {
                s->broken = 1;
                rc = UAT_V3_UNKNOWN;
            }
            break;
        }
        if (mono_ms() - start_ms > 10000.0) {
            s->broken = 1;
            rc = UAT_V3_UNKNOWN;
            break;
        }
        wait_ms(s, 5);
    }

    s->in_next_ex = 0;
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);
    return rc;
}

static void write_cmdlog(const ShimQ* s) {
    const char* path = getenv("UAT_V3_SHIM_CMDLOG");
    if (path == NULL || s->command_count == 0) return;
    FILE* f = fopen(path, "w");
    if (f == NULL) return;
    fprintf(f, "[");
    for (int i = 0; i < s->command_count; i++) {
        // Commands are simple ASCII JSON without double-quoted backslashes except escaped strings; escape backslash and quote.
        fprintf(f, "%s\"", i == 0 ? "" : ",");
        for (const char* p = s->commands[i]; *p; p++) {
            if (*p == '"' || *p == '\\') fputc('\\', f);
            fputc(*p, f);
        }
        fprintf(f, "\"");
    }
    fprintf(f, "]\n");
    fclose(f);
}

int uat_v3_close(uat_v3_session* session) {
    if (session == NULL) return UAT_V3_INVALID;
    ShimQ* s = (ShimQ*)session;
    pthread_mutex_lock(&s->m);
    s->close_calls++;
    if (s->in_next_ex != 0) s->close_overlap_next_ex++;
    s->closed = 1;
    s->closing = 1;
    s->shutdown = 1;
    pthread_cond_broadcast(&s->cv);
    pthread_mutex_unlock(&s->m);

    int broken = s->broken;
    write_cmdlog(s);

    const char* path = getenv("UAT_V3_SHIM_STATS");
    if (path != NULL) {
        FILE* f = fopen(path, "w");
        if (f != NULL) {
            fprintf(f,
                "{\"allocs\":%ld,\"frees\":%ld,\"nextCalls\":%llu,\"cancelCalls\":%llu,"
                "\"nextExCalls\":%llu,\"maxInNextEx\":%ld,\"closeOverlapNextEx\":%ld,"
                "\"submitCalls\":%llu,\"commandCalls\":%llu,\"decideCalls\":%llu,\"respondCalls\":%llu,"
                "\"shutdownCalls\":%llu,\"closeCalls\":%llu,\"wrongOpOrToken\":%llu,\"decideAfterShutdown\":%llu,"
                "\"broken\":%d}\n",
                g_allocs, g_frees,
                (unsigned long long)s->next_calls, (unsigned long long)s->cancel_calls,
                (unsigned long long)s->next_ex_calls, s->max_in_next_ex, s->close_overlap_next_ex,
                (unsigned long long)s->submit_calls, (unsigned long long)s->command_calls,
                (unsigned long long)s->decide_calls, (unsigned long long)s->respond_calls,
                (unsigned long long)s->shutdown_calls, (unsigned long long)s->close_calls,
                (unsigned long long)s->wrong_op_or_token, (unsigned long long)s->decide_after_shutdown,
                broken);
            fclose(f);
        }
    }

    (void)g_next_calls;
    (void)g_cancel_calls;
    pthread_mutex_destroy(&s->m);
    pthread_cond_destroy(&s->cv);
    free(s);
    return broken ? UAT_V3_UNKNOWN : UAT_V3_OK;
}
