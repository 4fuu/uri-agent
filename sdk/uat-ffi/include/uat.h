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

/* Linux experiment. Install the matching uat-worker beside the library.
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

#ifdef __cplusplus
}
#endif
#endif
