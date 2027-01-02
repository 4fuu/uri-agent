#ifndef UAT_V1_H
#define UAT_V1_H
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct uat_v1_turn uat_v1_turn;
enum { UAT_V1_OK, UAT_V1_INVALID, UAT_V1_FAILED, UAT_V1_CANCELLED };
enum { UAT_V1_NONE, UAT_V1_READ };

typedef struct {
    const char *model, *endpoint, *key, *cwd, *data, *prompt;
    uint32_t tools;
} uat_v1_options;

/* Install the matching uat-worker beside the library.
   Copies nonempty UTF-8 inputs. Use a dedicated private data
   directory: core may chmod it to 0700 and writes sessions.key and sessions.db.
   Output slots may be uninitialized. Keep them disjoint from all inputs. */
int32_t uat_v1_start(const uat_v1_options *options, uat_v1_turn **out);
/* Idempotent request, including immediately after start. May overlap wait.
   OK does not imply cancellation won or prevent an HTTP request. */
int32_t uat_v1_cancel(const uat_v1_turn *turn);
/* Wait once. Bytes are borrowed until close, not NUL-terminated. If either
   output is null, neither is written and wait is not consumed. */
int32_t uat_v1_wait(const uat_v1_turn *turn, const uint8_t **bytes, size_t *len);
/* Exclusive. Cancel an active wait and let it return first. Consumes turn
   even on failure. Cancels unwaited work. Forced shutdown reports FAILED:
   outcome unknown, do not automatically retry. Waits for worker exit; OK
   cannot certify hook success or safe library unload. */
int32_t uat_v1_close(uat_v1_turn *turn);

typedef struct uat_v2_session uat_v2_session;
enum { UAT_V2_OK, UAT_V2_INVALID, UAT_V2_FAILED, UAT_V2_CANCELLED, UAT_V2_BUSY, UAT_V2_UNKNOWN };
enum { UAT_V2_NONE, UAT_V2_READ };
typedef struct {
    const char *model, *endpoint, *key, *cwd, *data, *resume;
    uint32_t tools;
} uat_v2_options;

/* NULL resume creates a persistent session. Otherwise exact idle ID only.
   session_id is borrowed until close. One owner per private data directory. */
int32_t uat_v2_open(const uat_v2_options *options, uat_v2_session **out, const char **session_id);
/* One outstanding turn until wait consumes its result. IDs are handle-local.
   UNKNOWN poisons the session: close, do not automatically retry. */
int32_t uat_v2_submit(const uat_v2_session *session, const char *prompt, uint64_t *id);
int32_t uat_v2_cancel(const uat_v2_session *session, uint64_t id);
/* One wait per ID. Success transfers ownership; free even after close. */
int32_t uat_v2_wait(const uat_v2_session *session, uint64_t id, uint8_t **bytes, size_t *len);
void uat_v2_free(uint8_t *bytes, size_t len);
/* Exclusive, consumes session regardless of status. */
int32_t uat_v2_close(uat_v2_session *session);

typedef struct uat_v3_session uat_v3_session;
enum { UAT_V3_OK, UAT_V3_INVALID, UAT_V3_FAILED, UAT_V3_CANCELLED, UAT_V3_BUSY, UAT_V3_UNKNOWN };
/* FINAL.status only. See ABI.md for output_schema, budget and hooks. */
enum { UAT_V3_INVALID_OUTPUT = 6, UAT_V3_INVALID_SCHEMA = 7, UAT_V3_BUDGET_EXCEEDED = 8,
       UAT_V3_HOOK_DENIED = 9, UAT_V3_HOOK_TIMEOUT = 10 };
enum { UAT_V3_FINAL, UAT_V3_UPDATE, UAT_V3_APPROVAL, UAT_V3_CALLBACK, UAT_V3_HOOK,
       UAT_V3_ACCEPTED = 5, UAT_V3_RESULT = 6, UAT_V3_CLOSED = 7 };
typedef struct {
    uint64_t input_id;
    uint32_t kind;
    int32_t status;
    uint8_t token[32];
    uint8_t *bytes;
    size_t len;
} uat_v3_frame;

/* UTF-8 JSON inputs are copied. See ABI.md for schemas and trust boundaries.
   session_id is borrowed until close. Use private storage outside the workspace. */
int32_t uat_v3_open(const char *options_json, uat_v3_session **out, const char **session_id);
/* Offline session management. Free successful JSON output with uat_v3_free. */
int32_t uat_v3_manage(const char *request_json, uint8_t **bytes, size_t *len);
/* The returned ID is local to this handle. Pass it back for host decisions. */
int32_t uat_v3_submit(const uat_v3_session *session, const char *input_json, uint64_t *op_id);
/* Default mode only. One blocking reader per session. Free each buffer once. */
int32_t uat_v3_next(const uat_v3_session *session, uat_v3_frame *out);
/* Queue mode only. next_ex also blocks when idle. Frame input_id is durable
   after ACCEPTED. Route by op_id. Commands complete asynchronously via RESULT. */
int32_t uat_v3_next_ex(const uat_v3_session *session, uat_v3_frame *out, uint64_t *op_id);
int32_t uat_v3_command(const uat_v3_session *session, const char *command_json, uint64_t *op_id);
/* Queue mode only. May overlap next_ex. Drain through CLOSED, then close. */
int32_t uat_v3_shutdown(const uat_v3_session *session);
/* May overlap next. Use an APPROVAL or HOOK token once: 0 denies, 1 permits. */
int32_t uat_v3_decide(const uat_v3_session *session, uint64_t op_id, const uint8_t token[32], uint32_t allow);
/* May overlap next. Use a CALLBACK token once with a UTF-8 JSON tool result. */
int32_t uat_v3_respond(const uat_v3_session *session, uint64_t op_id, const uint8_t token[32], const char *response_json);
/* Default mode only. Queue mode uses the cancel command. */
int32_t uat_v3_cancel(const uat_v3_session *session, uint64_t input_id);
void uat_v3_free(uint8_t *bytes, size_t len);
/* Cancel and join a blocked reader first. Exclusive, consumes even on failure. */
int32_t uat_v3_close(uat_v3_session *session);

#ifdef __cplusplus
}
#endif
#endif
