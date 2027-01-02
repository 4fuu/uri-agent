#include "uat.h"

/* Experimental, agent-sample builds only. Fresh sessions only, tools = NONE.
   Use v2 submit/cancel/close. Cancel and join any reader before exclusive close. */
int32_t uat_v3_open(const uat_v2_options *options, uat_v2_session **out);
enum { SAMPLE_FINAL, SAMPLE_UPDATE, SAMPLE_APPROVAL };
typedef struct {
    uint32_t kind;
    uint8_t token[32];
    uint8_t *bytes;
    size_t len;
} sample_frame;

/* One reader. On OK, free each buffer once with uat_v2_free, even after close.
   UPDATE is SessionUpdate JSON or a gap marker before durable replay.
   APPROVAL is request JSON, FINAL is plain text. Cancel suppresses queued approvals.
   CANCELLED/FAILED end a turn; UNKNOWN poisons the handle. */
int32_t uat_v3_next(const uat_v2_session *session, uint64_t id, sample_frame *out);
/* May overlap next. Approval tokens are single-use. 0 denies, 1 allows. */
int32_t uat_v3_decide(const uat_v2_session *session, uint64_t id, const uint8_t token[32], uint32_t allow);
