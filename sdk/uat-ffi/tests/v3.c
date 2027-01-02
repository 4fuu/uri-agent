#define _POSIX_C_SOURCE 200809L
#include "uat.h"
#include <assert.h>
#include <poll.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>

static uat_v3_session *session;
static uint64_t id;
static uint8_t stale[32];

static void *cancel(void *arg) {
    const struct timespec delay = {0, 100000000};
    nanosleep(&delay, NULL);
    assert(uat_v3_cancel(session, id) == UAT_V3_OK);
    assert(uat_v3_decide(session, id, arg, 1) == UAT_V3_INVALID);
    return NULL;
}

static void run(const char *mode) {
    char input[256];
    snprintf(input, sizeof input, "{\"content\":[{\"type\":\"text\",\"text\":\"%s\"}]}", mode);
    uint64_t other;
    uat_v3_frame f;
    assert(uat_v3_next(session, &f) == UAT_V3_INVALID);
    assert(uat_v3_submit(session, "{\"content\":[]}", &other) == UAT_V3_INVALID);
    const char *image = "{\"content\":[{\"type\":\"text\",\"text\":\"image\"},"
                        "{\"type\":\"image\",\"mimeType\":\"image/png\",\"data\":\"iVBORw0KGgo=\"},"
                        "{\"type\":\"text\",\"text\":\"after\"}]}";
    if (!strcmp(mode, "image")) {
        strcpy(input, image);
    } else {
        assert(uat_v3_submit(session, image, &other) == UAT_V3_INVALID);
    }
    assert(uat_v3_submit(session, input, &id) == UAT_V3_OK);
    assert(uat_v3_submit(session, input, &other) == UAT_V3_BUSY && other == 0);
    uint8_t *bytes;
    size_t len;
    assert(uat_v2_wait((uat_v2_session *)session, id, &bytes, &len) == UAT_V2_INVALID);
    int queued = !strcmp(mode, "queued");
    struct pollfd transport = {.fd = 3, .events = POLLIN};
    if (queued) {
        int type;
        socklen_t size = sizeof type;
        while (transport.fd < 128 && getsockopt(transport.fd, SOL_SOCKET, SO_TYPE, &type, &size)) transport.fd++;
        assert(transport.fd < 128 && type == SOCK_STREAM);
    }
    int cancelled = !strcmp(mode, "lag-cancel");
    if (!strncmp(mode, "lag", 3) && strcmp(mode, "lag-host")) {
        assert(getchar() == 'g');
        if (!strcmp(mode, "lag-close")) return;
        if (cancelled) assert(uat_v3_cancel(session, id) == UAT_V3_OK);
    }
    if (!strcmp(mode, "unread")) {
        assert(getchar() == 'g');
        assert(uat_v3_cancel(session, id) == UAT_V3_OK);
        return;
    }
    int flood = !strcmp(mode, "flood");
    if (flood) assert(uat_v3_cancel(session, id) == UAT_V3_OK);
    pthread_t thread;
    int requested = 0;
    for (;;) {
        if (queued && !cancelled) {
            char prefix[15];
            assert(poll(&transport, 1, 5000) == 1);
            assert(recv(transport.fd, prefix, sizeof prefix, MSG_PEEK | MSG_WAITALL) == sizeof prefix);
            if (!memcmp(prefix + 4, "{\"Request\"", 10)) {
                assert(uat_v3_cancel(session, id) == UAT_V3_OK);
                cancelled = 1;
            }
        }
        int status = uat_v3_next(session, &f);
        if (flood) {
            if (status == UAT_V3_UNKNOWN) return;
            assert(status == UAT_V3_OK && f.kind == UAT_V3_UPDATE);
            assert(uat_v3_cancel(session, id) == UAT_V3_OK);
            puts("tick");
            uat_v3_free(f.bytes, f.len);
            continue;
        }
        assert(status == UAT_V3_OK && f.input_id == id);
        if (f.status == UAT_V3_FAILED) {
            assert(!strcmp(mode, "failure") && f.kind == UAT_V3_FINAL && !f.bytes && !f.len);
            puts("failed");
            return;
        }
        if (f.status == UAT_V3_CANCELLED) {
            assert(f.kind == UAT_V3_FINAL && !f.bytes && !f.len);
            if (!cancelled) {
                assert(!strcmp(mode, "cancel") && requested);
                assert(pthread_join(thread, NULL) == 0);
            }
            assert(uat_v3_next(session, &f) == UAT_V3_INVALID);
            puts("cancelled");
            return;
        }
        assert(f.status == UAT_V3_OK);
        printf("%u %.*s\n", f.kind, (int)f.len, f.bytes);
        if (!strcmp(mode, "image") && f.kind == UAT_V3_FINAL) {
            assert(uat_v3_close(session) == UAT_V3_OK);
            assert(f.len == 5 && !memcmp(f.bytes, "image", 5));
            uat_v3_free(f.bytes, f.len);
            session = NULL;
            return;
        }
        uat_v3_free(f.bytes, f.len);
        if (f.kind == UAT_V3_FINAL) {
            assert(uat_v3_next(session, &f) == UAT_V3_INVALID);
            return;
        }
        if (f.kind == UAT_V3_HOOK) {
            assert(!strcmp(mode, "lag-host"));
            assert(uat_v3_decide(session, id, f.token, 1) == UAT_V3_OK);
            if (!requested) assert(getchar() == 'g');
            continue;
        }
        if (f.kind == UAT_V3_CALLBACK) {
            assert(!strcmp(mode, "lag-host") && requested == 1);
            assert(uat_v3_respond(session, id, f.token, "{\"ok\":true,\"content\":\"recorded\"}") == UAT_V3_OK);
            continue;
        }
        if (f.kind != UAT_V3_APPROVAL) continue;
        assert(!cancelled && !queued);
        assert(!requested++);
        assert(uat_v3_decide(session, id, stale, 1) == UAT_V3_INVALID);
        assert(uat_v3_decide(session, id + 1, f.token, 1) == UAT_V3_INVALID);
        assert(uat_v3_decide(session, id, f.token, 2) == UAT_V3_INVALID);
        if (!strcmp(mode, "close")) return;
        if (!strcmp(mode, "cancel")) {
            memcpy(stale, f.token, sizeof stale);
            assert(pthread_create(&thread, NULL, cancel, stale) == 0);
        } else {
            int allow = !strcmp(mode, "allow") || !strcmp(mode, "lag-host");
            assert(uat_v3_decide(session, id, f.token, allow) == UAT_V3_OK);
            assert(uat_v3_decide(session, id, f.token, 1) == UAT_V3_INVALID);
        }
    }
}

int main(int argc, char **argv) {
    assert(argc == 3);
    setvbuf(stdout, NULL, _IOLBF, 0);
    const char *sid;
    if (!strcmp(argv[2], "invalid")) {
        assert(uat_v3_open(argv[1], &session, &sid) == UAT_V3_INVALID && !session && !sid);
        return 0;
    }
    assert(uat_v3_open(argv[1], &session, &sid) == UAT_V3_OK);
    if (!strcmp(argv[2], "sequence")) {
        static char large[4 * 1024 * 1024 + 1];
        const char *prefix = "{\"content\":[{\"type\":\"text\",\"text\":\"";
        memset(large, 'a', sizeof large);
        memcpy(large, prefix, strlen(prefix));
        strcpy(large + sizeof large - 5, "\"}]}");
        assert(uat_v3_submit(session, large, &id) == UAT_V3_INVALID && !id);
        char options[4096], saved[128];
        assert(strlen(sid) < sizeof saved);
        strcpy(saved, sid);
        snprintf(options, sizeof options, "{\"resume\":\"%s\",%s", saved, argv[1]+1);
        run("cancel");
        run("failure");
        run("deny");
        assert(uat_v3_close(session) == UAT_V3_OK);
        assert(uat_v3_open(options, &session, &sid) == UAT_V3_OK && !strcmp(saved, sid));
        run("allow");
    } else {
        run(argv[2]);
    }
    if (!session) return 0;
    int expected = !strcmp(argv[2], "flood") ? UAT_V3_UNKNOWN : UAT_V3_OK;
    assert(uat_v3_close(session) == expected);
    return 0;
}
