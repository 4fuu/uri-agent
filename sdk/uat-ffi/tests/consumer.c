#include "uat.h"
#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>

static void *cancel_on_request(void *turn) {
    assert(getchar() == 'g');
    assert(uat_v1_cancel(turn) == UAT_V1_OK);
    return NULL;
}

int main(int argc, char **argv) {
    assert(argc == 5);
    const char *mode = argv[4];
    uat_v1_options options = {"fixture", argv[1], "offline-fixture", argv[2], argv[3], mode, 99};
    uat_v1_turn *invalid = (void *)&options;
    assert(uat_v1_start(&options, &invalid) == UAT_V1_INVALID && !invalid);
    uat_v1_turn *turn;
    options.tools = strcmp(mode, "read") == 0 ? UAT_V1_READ : UAT_V1_NONE;
    assert(uat_v1_start(&options, &turn) == UAT_V1_OK && turn);
    const uint8_t *bytes;
    size_t len;
    if (!strcmp(mode, "early")) {
        assert(uat_v1_cancel(turn) == UAT_V1_OK);
        assert(uat_v1_wait(turn, &bytes, &len) == UAT_V1_CANCELLED);
        assert(!bytes && !len);
    } else if (!strcmp(mode, "cancel")) {
        pthread_t thread;
        assert(pthread_create(&thread, NULL, cancel_on_request, turn) == 0);
        assert(uat_v1_wait(turn, &bytes, &len) == UAT_V1_CANCELLED);
        assert(!bytes && !len);
        assert(pthread_join(thread, NULL) == 0);
    } else if (!strcmp(mode, "close") || !strcmp(mode, "fault")) {
        assert(getchar() == 'g');
    } else if (!strcmp(mode, "failure")) {
        bytes = (const uint8_t *)mode;
        len = SIZE_MAX;
        assert(uat_v1_wait(turn, &bytes, &len) == UAT_V1_FAILED);
        assert(!bytes && !len);
    } else {
        size_t sentinel = SIZE_MAX;
        const uint8_t *marker = (const uint8_t *)mode;
        assert(uat_v1_wait(turn, NULL, &sentinel) == UAT_V1_INVALID && sentinel == SIZE_MAX);
        assert(uat_v1_wait(turn, &marker, NULL) == UAT_V1_INVALID && marker == (const uint8_t *)mode);
        assert(uat_v1_wait(turn, &bytes, &len) == UAT_V1_OK);
        const char expected[] = "done\0ok";
        assert(len == sizeof expected - 1 && !memcmp(bytes, expected, len));
        assert(uat_v1_wait(turn, &bytes, &len) == UAT_V1_INVALID);
        assert(!bytes && !len);
    }
    int expected_close = !strcmp(mode, "fault") ? UAT_V1_FAILED : UAT_V1_OK;
    assert(uat_v1_close(turn) == expected_close);
    puts("closed");
    fflush(stdout);
    assert(getchar() == 'q');
    return 0;
}
