#include "uat.h"
#include <assert.h>
#include <poll.h>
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

static void submissions(uat_v3_session *session, int log_updates) {
    char input[4096];
    uint64_t id;
    assert(uat_v3_submit(session, "{\"content\":[{\"type\":\"text\",\"text\":\"bad\"}],\"output_schema\":[]}", &id) == UAT_V3_INVALID);
    while (fgets(input, sizeof input, stdin)) {
        int expected = input[0] - '0';
        if (expected == UAT_V3_INVALID) {
            assert(uat_v3_submit(session, input + 2, &id) == UAT_V3_INVALID && !id);
            continue;
        }
        assert(uat_v3_submit(session, input + 2, &id) == UAT_V3_OK);
        int calls = 0;
        for (;;) {
            uat_v3_frame f;
            assert(uat_v3_next(session, &f) == UAT_V3_OK && f.input_id == id);
            if (f.kind == UAT_V3_FINAL) {
                assert(f.status == expected);
                if (expected != UAT_V3_OK) assert(!f.bytes && !f.len);
                printf("%d %d ", expected, calls);
                if (f.len) fwrite(f.bytes, 1, f.len, stdout);
                puts("");
                uat_v3_free(f.bytes, f.len);
                break;
            }
            assert(expected != UAT_V3_INVALID_SCHEMA);
            if (log_updates) {
                assert(f.kind == UAT_V3_UPDATE);
                printf("%.*s\n", (int)f.len, f.bytes);
            }
            if (f.kind == UAT_V3_APPROVAL) {
                assert(uat_v3_decide(session, id, f.token, 1) == UAT_V3_OK);
            } else if (f.kind == UAT_V3_CALLBACK) {
                assert(++calls == 1);
                if (expected == UAT_V3_CANCELLED) assert(uat_v3_cancel(session, id) == UAT_V3_OK);
                else assert(uat_v3_respond(session, id, f.token, ticket) == UAT_V3_OK);
            }
            uat_v3_free(f.bytes, f.len);
        }
    }
}

static void hooks(uat_v3_session *session) {
    char line[4096];
    while (fgets(line, sizeof line, stdin)) {
        char *action = line;
        uint64_t id;
        assert(uat_v3_submit(session, strchr(line, ' ') + 1, &id) == UAT_V3_OK);
        for (;;) {
            uat_v3_frame f;
            assert(uat_v3_next(session, &f) == UAT_V3_OK && f.input_id == id);
            if (f.kind == UAT_V3_FINAL) {
                assert(*action == ' ' && (!f.status || (!f.bytes && !f.len)));
                assert(uat_v3_decide(session, id, expired, 1) == UAT_V3_INVALID);
                printf("final %d\n", f.status);
                uat_v3_free(f.bytes, f.len);
                break;
            }
            printf("%u %.*s\n", f.kind, (int)f.len, f.bytes);
            uat_v3_free(f.bytes, f.len);
            if (f.kind == UAT_V3_UPDATE) continue;
            assert(f.kind == UAT_V3_HOOK && *action != ' ');
            assert(uat_v3_respond(session, id, f.token, ticket) == UAT_V3_INVALID);
            assert(uat_v3_decide(session, id, expired, 1) == UAT_V3_INVALID);
            memcpy(expired, f.token, sizeof expired);
            char step = *action++;
            if (step == 'x') return;
            if (step == 't') continue;
            if (step == 'c') {
                assert(uat_v3_cancel(session, id) == UAT_V3_OK);
            } else {
                if (step == 'l') assert(poll(NULL, 0, 700) == 0);
                assert(uat_v3_decide(session, id, f.token, step != 'd') == UAT_V3_OK);
            }
            assert(uat_v3_decide(session, id, f.token, 1) == UAT_V3_INVALID);
        }
    }
}

int main(int argc, char **argv) {
    assert(argc == 2);
    uat_v3_session *session;
    const char *sid;
    char options[16384];
    assert(fgets(options, sizeof options, stdin));
    int status = uat_v3_open(options, &session, &sid);
    if (!strcmp(argv[1], "invalid")) {
        assert(status == UAT_V3_INVALID && !session && !sid);
        return 0;
    }
    if (!strcmp(argv[1], "reject")) {
        assert(status == UAT_V3_FAILED && !session && !sid);
        return 0;
    }
    assert(status == UAT_V3_OK);
    printf("session %s\n", sid);
    if (!strcmp(argv[1], "hooks")) hooks(session);
    if (!strcmp(argv[1], "structured")) submissions(session, 0);
    if (!strcmp(argv[1], "budget")) submissions(session, 1);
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
