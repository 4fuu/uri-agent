#include "uat.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

static const char *ticket = "{\"ok\":true,\"content\":\"Open #42\"}";
static uint8_t expired[32];

static void turn(uat_v3_session *session, const char *mode) {
    uint64_t id;
    char input[128];
    snprintf(input, sizeof input, "{\"content\":[{\"type\":\"text\",\"text\":\"%s\"}]}", mode);
    assert(uat_v3_submit(session, input, &id) == UAT_V3_OK);
    for (;;) {
        uat_v3_frame f;
        assert(uat_v3_next(session, &f) == UAT_V3_OK && f.input_id == id);
        if (f.kind == UAT_V3_FINAL) {
            if (!strcmp(mode, "cancel")) {
                assert(f.status == UAT_V3_CANCELLED && !f.bytes);
                assert(uat_v3_respond(session, id, expired, ticket) == UAT_V3_INVALID);
            } else {
                assert(f.status == UAT_V3_OK && f.len == strlen(mode) && !memcmp(f.bytes, mode, f.len));
            }
            uat_v3_free(f.bytes, f.len);
            return;
        }
        printf("%s %u %.*s\n", mode, f.kind, (int)f.len, f.bytes);
        uat_v3_free(f.bytes, f.len);
        if (f.kind == UAT_V3_UPDATE) continue;
        if (f.kind == UAT_V3_APPROVAL) {
            assert(uat_v3_respond(session, id, f.token, ticket) == UAT_V3_INVALID);
            assert(uat_v3_decide(session, id, f.token, strcmp(mode, "deny") != 0) == UAT_V3_OK);
            continue;
        }
        assert(f.kind == UAT_V3_CALLBACK);
        assert(uat_v3_decide(session, id, f.token, 1) == UAT_V3_INVALID);
        assert(uat_v3_respond(session, id, expired, ticket) == UAT_V3_INVALID);
        assert(uat_v3_respond(session, id + 1, f.token, ticket) == UAT_V3_INVALID);
        assert(uat_v3_respond(session, id, f.token, "{\"ok\":true,\"content\":\"\",\"stop_turn\":true}") == UAT_V3_INVALID);
        if (!strcmp(mode, "close")) return;
        if (!strcmp(mode, "cancel")) {
            memcpy(expired, f.token, sizeof expired);
            assert(uat_v3_cancel(session, id) == UAT_V3_OK);
        } else {
            const char *answer = ticket;
            if (!strcmp(mode, "error")) answer = "{\"ok\":false,\"message\":\"Unknown ticket\"}";
            if (!strcmp(mode, "ask")) answer = "{\"ok\":true,\"content\":\"staging\"}";
            if (!strcmp(mode, "image")) answer = "{\"ok\":true,\"content\":\"chart\",\"images\":[{\"mimeType\":\"image/png\",\"data\":\"iVBORw0KGgo=\"}]}";
            assert(uat_v3_respond(session, id, f.token, answer) == UAT_V3_OK);
        }
        assert(uat_v3_respond(session, id, f.token, ticket) == UAT_V3_INVALID);
    }
}

int main(int argc, char **argv) {
    assert(argc == 2);
    uat_v3_session *session;
    const char *sid;
    char options[16384];
    assert(fgets(options, sizeof options, stdin));
    int status = uat_v3_open(options, &session, &sid);
    if (!strcmp(argv[1], "reject")) {
        assert(status == UAT_V3_FAILED && !session && !sid);
        return 0;
    }
    assert(status == UAT_V3_OK);
    printf("session %s\n", sid);
    if (!strcmp(argv[1], "run")) {
        turn(session, "cancel");
        char resume[17000];
        snprintf(resume, sizeof resume, "{\"resume\":\"%s\",%s", sid, options + 1);
        assert(uat_v3_close(session) == UAT_V3_OK);
        assert(uat_v3_open(resume, &session, &sid) == UAT_V3_OK);
        turn(session, "ticket");
        turn(session, "invalid");
        turn(session, "deny");
        turn(session, "error");
        turn(session, "ask");
        turn(session, "image");
        turn(session, "hidden");
        turn(session, "close");
    }
    assert(uat_v3_close(session) == UAT_V3_OK);
    return 0;
}
