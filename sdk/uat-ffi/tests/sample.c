#define _POSIX_C_SOURCE 200809L
#include "sample.h"
#include <assert.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>

static uat_v2_session *session;
static uint64_t id;
static uint8_t stale[32];

static void *cancel(void *arg) {
    const struct timespec delay = {0, 100000000};
    nanosleep(&delay, NULL);
    assert(uat_v2_cancel(session, id) == UAT_V2_OK);
    assert(uat_v3_decide(session, id, arg, 1) == UAT_V2_INVALID);
    return NULL;
}

static void run(const char *mode) {
    assert(uat_v2_submit(session, mode, &id) == UAT_V2_OK);
    uint8_t *bytes;
    size_t len;
    assert(uat_v2_wait(session, id, &bytes, &len) == UAT_V2_INVALID);
    int queued = !strcmp(mode, "queued");
    struct pollfd transport = {.fd = 3, .events = POLLIN};
    if (queued) {
        int type;
        socklen_t size = sizeof type;
        while (transport.fd < 128 && getsockopt(transport.fd, SOL_SOCKET, SO_TYPE, &type, &size)) transport.fd++;
        assert(transport.fd < 128 && type == SOCK_STREAM);
    }
    int cancelled = !strcmp(mode, "lag-cancel");
    if (!strncmp(mode, "lag", 3)) {
        assert(getchar() == 'g');
        if (!strcmp(mode, "lag-close")) return;
        if (cancelled) assert(uat_v2_cancel(session, id) == UAT_V2_OK);
    }
    if (!strcmp(mode, "unread")) {
        assert(getchar() == 'g');
        assert(uat_v2_cancel(session, id) == UAT_V2_OK);
        return;
    }
    int flood = !strcmp(mode, "flood");
    if (flood) assert(uat_v2_cancel(session, id) == UAT_V2_OK);
    pthread_t thread;
    int requested = 0;
    for (;;) {
        sample_frame f;
        if (queued && !cancelled) {
            char prefix[15];
            assert(poll(&transport, 1, 5000) == 1);
            assert(recv(transport.fd, prefix, sizeof prefix, MSG_PEEK | MSG_WAITALL) == sizeof prefix);
            if (!memcmp(prefix + 4, "{\"Approval\"", 11)) {
                assert(uat_v2_cancel(session, id) == UAT_V2_OK);
                cancelled = 1;
            }
        }
        int status = uat_v3_next(session, id, &f);
        if (flood) {
            if (status == UAT_V2_UNKNOWN) return;
            assert(status == UAT_V2_OK && f.kind == SAMPLE_UPDATE);
            assert(uat_v2_cancel(session, id) == UAT_V2_OK);
            puts("tick");
            uat_v2_free(f.bytes, f.len);
            continue;
        }
        if (status == UAT_V2_CANCELLED) {
            assert(!f.bytes);
            if (!cancelled) {
                assert(!strcmp(mode, "cancel") && requested);
                assert(pthread_join(thread, NULL) == 0);
            }
            assert(uat_v3_next(session, id, &f) == UAT_V2_INVALID);
            puts("cancelled");
            return;
        }
        assert(status == UAT_V2_OK);
        printf("%u %.*s\n", f.kind, (int)f.len, f.bytes);
        uat_v2_free(f.bytes, f.len);
        if (f.kind == SAMPLE_FINAL) {
            assert(uat_v3_next(session, id, &f) == UAT_V2_INVALID);
            return;
        }
        if (f.kind != SAMPLE_APPROVAL) continue;
        assert(!cancelled && !queued);
        assert(!requested++);
        assert(uat_v3_decide(session, id, stale, 1) == UAT_V2_INVALID);
        assert(uat_v3_decide(session, id + 1, f.token, 1) == UAT_V2_INVALID);
        assert(uat_v3_decide(session, id, f.token, 2) == UAT_V2_INVALID);
        if (!strcmp(mode, "close")) return;
        if (!strcmp(mode, "cancel")) {
            memcpy(stale, f.token, sizeof stale);
            assert(pthread_create(&thread, NULL, cancel, stale) == 0);
        } else {
            assert(uat_v3_decide(session, id, f.token, !strcmp(mode, "allow")) == UAT_V2_OK);
            assert(uat_v3_decide(session, id, f.token, 1) == UAT_V2_INVALID);
        }
    }
}

int main(int argc, char **argv) {
    assert(argc == 5);
    uat_v2_options options = {"fixture", argv[1], "offline", argv[2], argv[3], NULL, UAT_V2_READ};
    assert(uat_v3_open(&options, &session) == UAT_V2_INVALID && !session);
    options.tools = UAT_V2_NONE;
    assert(uat_v3_open(&options, &session) == UAT_V2_OK);
    if (!strcmp(argv[4], "sequence")) {
        run("cancel");
        run("deny");
        assert(uat_v2_close(session) == UAT_V2_OK);
        assert(uat_v3_open(&options, &session) == UAT_V2_OK);
        run("allow");
    } else {
        run(argv[4]);
    }
    int expected = !strcmp(argv[4], "flood") ? UAT_V2_UNKNOWN : UAT_V2_OK;
    assert(uat_v2_close(session) == expected);
    return 0;
}
