// Test-only fault-injection hooks for binding.cc. Never linked into dist/uat.node.
// Build this file with -Wl,-Bsymbolic and -Wl,--wrap=... (see fault-injection.mjs).
#include <node_api.h>
#include <fcntl.h>
#include <sys/prctl.h>

#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <new>
#include <pthread.h>
#include <unistd.h>

namespace {

pthread_t g_main_thread;
std::atomic<int> g_event_fd{-1};
std::atomic<long> g_new_calls{0};
std::atomic<long> g_new_failed{0};
#ifndef FAULT_PRELOAD
thread_local bool closing = false;
napi_threadsafe_function_call_js deliver;
std::atomic<long> g_tsfn_calls{0};
std::atomic<long> g_tsfn_failed{0};
std::atomic<long> g_make_tsfn_calls{0};
std::atomic<long> g_make_tsfn_failed{0};
std::atomic<long> g_obj_calls{0};
std::atomic<long> g_obj_failed{0};

std::atomic<long> g_tsfn_cfg{0};
std::atomic<long> g_tsfn_budget{0};
std::atomic<long> g_make_tsfn_cfg{0};
std::atomic<long> g_make_tsfn_budget{0};
std::atomic<long> g_obj_cfg{0};
std::atomic<long> g_obj_budget{0};
#endif

__attribute__((constructor)) void InitMainThread() {
    g_main_thread = pthread_self();
}

// Writes one line to an O_APPEND log file using raw syscalls (no C++ allocation).
// Synchronizes scenarios with exact fault occurrences without fixed sleeps.
void EmitFaultEvent(const char* line, unsigned int len) {
    const char* path = std::getenv("UAT_FAULT_EVENT_FILE");
    if (path == nullptr || path[0] == '\0') return;
    int fd = g_event_fd.load(std::memory_order_relaxed);
    if (fd < 0) {
        int opened = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
        if (opened < 0) return;
        int expected = -1;
        if (g_event_fd.compare_exchange_strong(expected, opened, std::memory_order_relaxed)) {
            fd = opened;
        } else {
            close(opened);
            fd = expected;
        }
    }
    if (fd >= 0) (void)write(fd, line, len);
}

long ReadEnvLong(const char* key, long fallback) {
    const char* v = std::getenv(key);
    return v == nullptr ? fallback : std::strtol(v, nullptr, 10);
}

#ifndef FAULT_PRELOAD
// Atomic budget decrement with serial-based reset. Environment serials are only
// changed by the main thread while no background call is inside these wrappers.
bool ConsumeBudget(std::atomic<long>& cfgSlot, std::atomic<long>& budgetSlot, const char* cfgKey, const char* budgetKey) {
    long cfg = ReadEnvLong(cfgKey, 0);
    if (cfg == 0) return false;
    if (cfgSlot.load(std::memory_order_relaxed) != cfg) {
        budgetSlot.store(ReadEnvLong(budgetKey, 0), std::memory_order_relaxed);
        cfgSlot.store(cfg, std::memory_order_relaxed);
    }
    long cur = budgetSlot.load(std::memory_order_relaxed);
    while (cur > 0) {
        if (budgetSlot.compare_exchange_weak(cur, cur - 1, std::memory_order_relaxed)) return true;
    }
    return false;
}
#endif

bool ThreadMatchesForNew() {
    const char* nameEnv = std::getenv("UAT_FAULT_THREAD_NAME");
    if (nameEnv != nullptr && nameEnv[0] != '\0') {
        char comm[16] = {0};
        if (prctl(PR_GET_NAME, reinterpret_cast<unsigned long>(comm), 0, 0, 0) != 0) return false;
        return std::strncmp(comm, nameEnv, sizeof(comm) - 1) == 0;
    }
    return !pthread_equal(pthread_self(), g_main_thread);
}

bool ShouldFailNew(std::size_t /*size*/, bool nothrowMode, bool& threw) {
    threw = false;
    if (!ThreadMatchesForNew()) return false;
    // Cache target per thread so changing env later never races this thread.
    static thread_local long target = -1;
    static thread_local long callsOnThread = 0;
    static thread_local bool initialized = false;
    if (!initialized) {
        target = ReadEnvLong("UAT_FAULT_NEW_AT", 0);
        initialized = true;
    }
    if (target <= 0) return false;
    ++g_new_calls;
    ++callsOnThread;
    if (callsOnThread == target) {
        ++g_new_failed;
        EmitFaultEvent("new_fail\n", sizeof("new_fail\n") - 1);
        if (!nothrowMode) threw = true;
        return true;
    }
    return false;
}

__attribute__((destructor)) void ReportStats() {
    char buf[512];
#ifdef FAULT_PRELOAD
    int n = std::snprintf(buf, sizeof(buf),
        "FAULT_STATS {\"pid\":%ld,\"newCalls\":%ld,\"newFailed\":%ld,\"tsfnCalls\":0,\"tsfnFailed\":0,\"makeTsfnCalls\":0,\"makeTsfnFailed\":0,\"objCalls\":0,\"objFailed\":0}\n",
        (long)getpid(), g_new_calls.load(), g_new_failed.load());
#else
    int n = std::snprintf(buf, sizeof(buf),
        "FAULT_STATS {\"pid\":%ld,\"newCalls\":%ld,\"newFailed\":%ld,\"tsfnCalls\":%ld,\"tsfnFailed\":%ld,\"makeTsfnCalls\":%ld,\"makeTsfnFailed\":%ld,\"objCalls\":%ld,\"objFailed\":%ld}\n",
        (long)getpid(), g_new_calls.load(), g_new_failed.load(),
        g_tsfn_calls.load(), g_tsfn_failed.load(),
        g_make_tsfn_calls.load(), g_make_tsfn_failed.load(),
        g_obj_calls.load(), g_obj_failed.load());
#endif
    if (n > 0) (void)write(STDERR_FILENO, buf, static_cast<size_t>(n));
}

} // namespace

void* operator new(std::size_t size) {
    bool threw = false;
    if (ShouldFailNew(size, false, threw)) throw std::bad_alloc();
    void* p = std::malloc(size ? size : 1);
    if (p == nullptr) throw std::bad_alloc();
    return p;
}
void* operator new[](std::size_t size) { return operator new(size); }
void operator delete(void* p) noexcept { std::free(p); }
void operator delete[](void* p) noexcept { std::free(p); }
void operator delete(void* p, std::size_t) noexcept { std::free(p); }
void operator delete[](void* p, std::size_t) noexcept { std::free(p); }
void* operator new(std::size_t size, const std::nothrow_t&) noexcept {
    bool threw = false;
    if (ShouldFailNew(size, true, threw)) return nullptr;
    return std::malloc(size ? size : 1);
}
void operator delete(void* p, const std::nothrow_t&) noexcept { std::free(p); }

#ifndef FAULT_PRELOAD
extern "C" {

napi_status NAPI_CDECL __real_napi_release_threadsafe_function(
    napi_threadsafe_function func, napi_threadsafe_function_release_mode mode);
napi_status NAPI_CDECL __wrap_napi_release_threadsafe_function(
    napi_threadsafe_function func, napi_threadsafe_function_release_mode mode) {
    if (closing) std::abort();
    return __real_napi_release_threadsafe_function(func, mode);
}

void __real_uat_v2_free(uint8_t*, size_t);
void __wrap_uat_v2_free(uint8_t* bytes, size_t length) {
    __real_uat_v2_free(bytes, length);
    if (length == 1024 * 1024) EmitFaultEvent("free_big\n", sizeof("free_big\n") - 1);
}

napi_status NAPI_CDECL __real_napi_call_threadsafe_function(
    napi_threadsafe_function func, void* data, napi_threadsafe_function_call_mode is_blocking);
napi_status NAPI_CDECL __wrap_napi_call_threadsafe_function(
    napi_threadsafe_function func, void* data, napi_threadsafe_function_call_mode is_blocking) {
    ++g_tsfn_calls;
    if (closing) std::abort();
    if (ReadEnvLong("UAT_FAULT_CLOSING", 0)) {
        // Simulate Node consuming this thread's reference on napi_closing.
        __real_napi_release_threadsafe_function(func, napi_tsfn_release);
        closing = true;
        return napi_closing;
    }
    if (ConsumeBudget(g_tsfn_cfg, g_tsfn_budget, "UAT_FAULT_TSFN_CFG", "UAT_FAULT_TSFN_BUDGET")) {
        ++g_tsfn_failed;
        EmitFaultEvent("tsfn_fail\n", sizeof("tsfn_fail\n") - 1);
        return napi_generic_failure;
    }
    auto status = __real_napi_call_threadsafe_function(func, data, is_blocking);
    if (status == napi_ok) EmitFaultEvent("queued\n", sizeof("queued\n") - 1);
    return status;
}

napi_status NAPI_CDECL __real_napi_create_threadsafe_function(
    napi_env env, napi_value func, napi_value async_resource, napi_value async_resource_name,
    size_t max_queue_size, size_t initial_thread_count,
    void* thread_finalize_data, napi_finalize thread_finalize_cb,
    void* context, napi_threadsafe_function_call_js call_js_cb, napi_threadsafe_function* result);
napi_status NAPI_CDECL __wrap_napi_create_threadsafe_function(
    napi_env env, napi_value func, napi_value async_resource, napi_value async_resource_name,
    size_t max_queue_size, size_t initial_thread_count,
    void* thread_finalize_data, napi_finalize thread_finalize_cb,
    void* context, napi_threadsafe_function_call_js call_js_cb, napi_threadsafe_function* result) {
    ++g_make_tsfn_calls;
    if (ConsumeBudget(g_make_tsfn_cfg, g_make_tsfn_budget, "UAT_FAULT_MAKE_TSFN_CFG", "UAT_FAULT_MAKE_TSFN_BUDGET")) {
        ++g_make_tsfn_failed;
        EmitFaultEvent("make_tsfn_fail\n", sizeof("make_tsfn_fail\n") - 1);
        if (result != nullptr) *result = nullptr;
        return napi_generic_failure;
    }
    if (ReadEnvLong("UAT_FAULT_NULL_ENV", 0)) {
        deliver = call_js_cb;
        call_js_cb = [](napi_env, napi_value, void*, void* data) {
            deliver(nullptr, nullptr, nullptr, data);
        };
    }
    return __real_napi_create_threadsafe_function(
        env, func, async_resource, async_resource_name, max_queue_size, initial_thread_count,
        thread_finalize_data, thread_finalize_cb, context, call_js_cb, result);
}

napi_status NAPI_CDECL __real_napi_create_object(napi_env env, napi_value* result);
napi_status NAPI_CDECL __wrap_napi_create_object(napi_env env, napi_value* result) {
    long n = ++g_obj_calls;
    EmitFaultEvent("obj_call\n", sizeof("obj_call\n") - 1);
    long failAt = ReadEnvLong("UAT_FAULT_OBJ_FAIL_AT", 0);
    bool fail = failAt > 0
        ? (n == failAt)
        : ConsumeBudget(g_obj_cfg, g_obj_budget, "UAT_FAULT_OBJ_CFG", "UAT_FAULT_OBJ_BUDGET");
    if (fail) {
        ++g_obj_failed;
        EmitFaultEvent("obj_fail\n", sizeof("obj_fail\n") - 1);
        if (result != nullptr) *result = nullptr;
        return napi_generic_failure;
    }
    return __real_napi_create_object(env, result);
}

} // extern "C"
#endif // FAULT_PRELOAD
