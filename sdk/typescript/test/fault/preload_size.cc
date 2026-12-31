// Test-only LD_PRELOAD library: fails C++ operator new of an exact byte size on
// non-main threads (intercepts libstdc++ string allocations such as text.assign).
// Never linked into the production addon. Run inside a PID namespace to avoid
// loading it into `unshare` itself (pass via `env LD_PRELOAD=...` after unshare).
#include <atomic>
#include <cstdio>
#include <cstdlib>
#include <new>
#include <pthread.h>
#include <unistd.h>

namespace {
pthread_t g_main_thread;
std::atomic<long> g_failed{0};
__attribute__((constructor)) void InitMain() { g_main_thread = pthread_self(); }

bool Hit(std::size_t size) {
    if (pthread_equal(pthread_self(), g_main_thread)) return false;
    const char* env = std::getenv("UAT_FAULT_NEW_SIZE");
    if (env == nullptr || env[0] == '\0') return false;
    if (size != static_cast<std::size_t>(std::strtoull(env, nullptr, 10))) return false;
    ++g_failed;
    return true;
}
}

void* operator new(std::size_t size) {
    if (Hit(size)) throw std::bad_alloc();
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
    if (Hit(size)) return nullptr;
    return std::malloc(size ? size : 1);
}
void operator delete(void* p, const std::nothrow_t&) noexcept { std::free(p); }

__attribute__((destructor)) static void ReportSizeStats() {
    char buf[128];
    int n = std::snprintf(buf, sizeof(buf), "SIZE_STATS {\"failed\":%ld}\n", g_failed.load());
    if (n > 0) (void)write(STDERR_FILENO, buf, static_cast<size_t>(n));
}
