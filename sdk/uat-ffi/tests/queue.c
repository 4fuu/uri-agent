#include "uat.h"
#include <assert.h>
#include <inttypes.h>
#include <stdio.h>
#include <string.h>

static char line[4 * 1024 * 1024 + 1];

int main(int argc, char **argv) {
    uat_v3_session *session;
    const char *sid;
    uint8_t tokens[128][32];
    unsigned count = 0;
    setvbuf(stdout, NULL, _IONBF, 0);
    assert(fgets(line, sizeof line, stdin));
    if (argc == 2 && !strcmp(argv[1], "manage")) {
        uint8_t *bytes = NULL;
        size_t len = 0;
        int status = uat_v3_manage(line, &bytes, &len);
        if (bytes) {
            fwrite(bytes, 1, len, stdout);
            uat_v3_free(bytes, len);
        }
        return status;
    }
    int rc = uat_v3_open(line, &session, &sid);
    printf("%d %s\n", rc, sid ? sid : "");
    if (rc) return 0;
    uat_v3_frame frame;
    assert(uat_v3_next(session, &frame) == UAT_V3_INVALID);
    assert(uat_v3_cancel(session, 1) == UAT_V3_INVALID);
    while (fgets(line, sizeof line, stdin)) {
        uint64_t op = 0;
        if (*line == 'n') {
            rc = uat_v3_next_ex(session, &frame, &op);
            assert(rc == UAT_V3_OK);
            if (frame.kind == UAT_V3_HOOK || frame.kind == UAT_V3_APPROVAL || frame.kind == UAT_V3_CALLBACK) {
                assert(count < 128);
                memcpy(tokens[count++], frame.token, 32);
            }
            printf("%" PRIu64 " %" PRIu64 " %u %d %.*s\n", op, frame.input_id, frame.kind, frame.status,
                   (int)frame.len, frame.bytes ? (char *)frame.bytes : "");
            uat_v3_free(frame.bytes, frame.len);
        } else if (*line == 's' || *line == 'c') {
            rc = *line == 's' ? uat_v3_submit(session, line + 2, &op) : uat_v3_command(session, line + 2, &op);
            printf("%d %" PRIu64 "\n", rc, op);
        } else if (*line == 'd') {
            unsigned index, allow;
            assert(sscanf(line + 2, "%" SCNu64 " %u %u", &op, &index, &allow) == 3 && index < count);
            printf("%d\n", uat_v3_decide(session, op, tokens[index], allow));
        } else if (*line == 'q') {
            printf("%d\n", uat_v3_shutdown(session));
        } else {
            assert(*line == 'x');
            break;
        }
    }
    printf("%d\n", uat_v3_close(session));
    return 0;
}
