#include <napi.h>
#include <uat.h>
#include <atomic>
#include <charconv>
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <functional>
#include <new>
#include <memory>
#include <mutex>
#include <string_view>
#ifdef __linux__
#include <pthread.h>
#endif
#include <string>
#include <thread>
#include <vector>
#if defined(_WIN32)
#include <windows.h>
#else
#include <dlfcn.h>
#endif

namespace {
struct Cancellation {
    std::mutex mutex;
    bool requested = false;
    napi_async_work queued = nullptr;
    uat_v1_turn* active = nullptr;
};

class Turn : public Napi::AsyncWorker {
    std::string model, endpoint, key, cwd, data, prompt;
    uint32_t tools;
    std::shared_ptr<Cancellation> cancellation = std::make_shared<Cancellation>();
    Napi::Promise::Deferred done;
    int32_t status = UAT_V1_FAILED;
    int32_t closed = UAT_V1_OK;
    std::string answer;

public:
    explicit Turn(const Napi::CallbackInfo& args)
        : AsyncWorker(args.Env(), "uat.turn"),
          model(args[0].As<Napi::String>().Utf8Value()),
          endpoint(args[1].As<Napi::String>().Utf8Value()),
          key(args[2].As<Napi::String>().Utf8Value()),
          cwd(args[3].As<Napi::String>().Utf8Value()),
          data(args[4].As<Napi::String>().Utf8Value()),
          prompt(args[5].As<Napi::String>().Utf8Value()),
          tools(args[6].As<Napi::Boolean>().Value() ? UAT_V1_READ : UAT_V1_NONE),
          done(Napi::Promise::Deferred::New(args.Env())) {}

    Napi::Object Handle() {
        cancellation->queued = *this;
        auto handle = Napi::Object::New(Env());
        handle.Set("result", done.Promise());
        handle.Set("cancel", Napi::Function::New(Env(), [state = cancellation](const Napi::CallbackInfo& info) {
            std::lock_guard lock(state->mutex);
            state->requested = true;
            if (state->queued) {
                // If dequeue loses to Execute, the startup latch still applies.
                napi_cancel_async_work(info.Env(), state->queued);
                state->queued = nullptr;
            }
            if (state->active && uat_v1_cancel(state->active) != UAT_V1_OK)
                throw Napi::Error::New(info.Env(), "UAT cancellation failed");
        }));
        return handle;
    }

    void OnWorkComplete(Napi::Env env, napi_status completion) override {
        // AsyncWorker skips OnOK for cancelled queue entries, leaving result pending.
        if (completion == napi_cancelled) {
            status = UAT_V1_CANCELLED;
            completion = napi_ok;
        }
        AsyncWorker::OnWorkComplete(env, completion);
    }

    void Execute() override {
        {
            std::lock_guard lock(cancellation->mutex);
            cancellation->queued = nullptr;
            if (cancellation->requested) {
                status = UAT_V1_CANCELLED;
                return;
            }
        }
        uat_v1_options options{model.c_str(), endpoint.c_str(), key.c_str(), cwd.c_str(),
                               data.c_str(), prompt.c_str(), tools};
        uat_v1_turn* raw = nullptr;
        status = uat_v1_start(&options, &raw);
        if (status != UAT_V1_OK) return;

        auto close = [this](uat_v1_turn* turn) { closed = uat_v1_close(turn); };
        std::unique_ptr<uat_v1_turn, decltype(close)> owner(raw, close);
        {
            std::lock_guard lock(cancellation->mutex);
            if (cancellation->requested && uat_v1_cancel(raw) != UAT_V1_OK) {
                status = UAT_V1_FAILED;
                return;
            }
            cancellation->active = raw;
        }
        const uint8_t* bytes;
        size_t length;
        status = uat_v1_wait(raw, &bytes, &length);
        {
            std::lock_guard lock(cancellation->mutex);
            cancellation->active = nullptr;
        }
        if (status == UAT_V1_OK) answer.assign(reinterpret_cast<const char*>(bytes), length);
    }

    void OnOK() override {
        auto result = Napi::Object::New(Env());
        if (closed != UAT_V1_OK) {
            result.Set("status", "close_failed");
        } else if (status == UAT_V1_OK) {
            result.Set("status", "completed");
            result.Set("text", answer);
        } else if (status == UAT_V1_CANCELLED) {
            result.Set("status", "cancelled");
        } else {
            result.Set("status", status == UAT_V1_INVALID ? "invalid" : "failed");
        }
        done.Resolve(result);
    }

    void OnError(const Napi::Error& error) override { done.Reject(error.Value()); }
};

struct DeferredSlot;

// Pure C++ state only: contains no N-API handles and is safe to destroy on any thread.
struct SessionCore {
    std::mutex mutex;
    std::condition_variable cv;
    uat_v2_session* raw;
    bool closing = false;
    bool close_requested = false;
    bool poisoned = false; // any 'unknown' turn result forbids further submissions
    uint64_t waiting_id = 0;
    bool close_done = false;
    int32_t close_status = UAT_V2_UNKNOWN;
    std::vector<DeferredSlot*> close_waiters; // owned slots, drained without N-API if needed

    explicit SessionCore(uat_v2_session* handle) noexcept : raw(handle) {}
    void FinishWait(int32_t status) {
        std::lock_guard lock(mutex);
        if (status == UAT_V2_UNKNOWN) poisoned = true;
        waiting_id = 0;
        cv.notify_all();
    }
    ~SessionCore() {
        // Runs only when no thread holds a reference to this core, so no FFI call can be active.
        if (raw != nullptr) (void)uat_v2_close(raw);
    }
};

// Holds N-API values. Its N-API members are only resolved/reset on the main thread.
struct DeferredSlot {
    Napi::Promise::Deferred deferred;
    Napi::ObjectReference keepalive;

    explicit DeferredSlot(napi_env env) : deferred(Napi::Promise::Deferred::New(env)) {
        keepalive.Reset(deferred.Promise(), 1);
    }

    // Pure C++ destruction path for delivery-failure cleanup on non-main threads.
    // Suppresses napi_delete_reference; never touches the isolate.
    void DisposeOffThread() noexcept {
        keepalive.SuppressDestruct();
        delete this;
    }
};

struct SlotCleanup {
    DeferredSlot* slot;
    ~SlotCleanup() noexcept {
        if (slot == nullptr) return;
        try {
            slot->keepalive.Reset();
        } catch (...) {
            slot->keepalive.SuppressDestruct();
        }
        delete slot;
    }
};

const char* TurnStatusName(int32_t status) {
    switch (status) {
        case UAT_V2_OK: return "completed";
        case UAT_V2_CANCELLED: return "cancelled";
        case UAT_V2_INVALID: return "invalid";
        case UAT_V2_BUSY: return "busy";
        case UAT_V2_UNKNOWN: return "unknown";
        default: return "failed";
    }
}

const char* CloseStatusName(int32_t status) {
    switch (status) {
        case UAT_V2_OK: return "closed";
        case UAT_V2_INVALID: return "invalid";
        case UAT_V2_UNKNOWN: return "unknown";
        default: return "failed";
    }
}

enum class TaskKind { Open, Wait, Close };

// Completion record allocated once on the main thread BEFORE the background thread
// starts. Background threads only write scalars/pointers into it and never allocate
// C++ objects (no std::string copies, std::function or heap Delivery creation).
struct Completion {
    TaskKind kind;
    std::shared_ptr<SessionCore> core;
    DeferredSlot* slot = nullptr; // main-thread cleanup via SlotCleanup, or DisposeOffThread
    int32_t status = UAT_V2_FAILED;
    uint64_t id = 0;
    uat_v2_session* raw = nullptr;  // Open: owned FFI handle until moved into SessionCore
    const char* sid = nullptr;      // Open: borrowed from raw, valid while core keeps raw open
    uint8_t* bytes = nullptr;       // Wait: owned FFI buffer until uat_v2_free
    size_t length = 0;
    std::string model, endpoint, key, cwd, data, resume;
    bool hasResume = false;
    uint32_t tools = 0;

    Completion(TaskKind k, std::shared_ptr<SessionCore> c, DeferredSlot* s) noexcept
        : kind(k), core(std::move(c)), slot(s) {}

    ~Completion() {
        // C FFI cleanup only; safe on any thread and never throws.
        if (bytes != nullptr) uat_v2_free(bytes, length);
        if (raw != nullptr) (void)uat_v2_close(raw);
    }
};

void ResolveCloseSlots(std::vector<DeferredSlot*> slots, napi_env env, int32_t status) {
    for (DeferredSlot* s : slots) {
        SlotCleanup cleanup{s};
        try {
            Napi::Object result = Napi::Object::New(env);
            result.Set("status", CloseStatusName(status));
            s->deferred.Resolve(result);
        } catch (...) {
        }
    }
}

void FinishCloseOnMain(const std::shared_ptr<SessionCore>& core, napi_env env, int32_t status) {
    std::vector<DeferredSlot*> slots;
    {
        std::lock_guard lock(core->mutex);
        core->close_done = true;
        core->close_status = status;
        slots.swap(core->close_waiters);
    }
    ResolveCloseSlots(std::move(slots), env, status);
}

void ResolveSlotStatus(DeferredSlot* slot, napi_env env, uint64_t id, const char* status) noexcept {
    SlotCleanup cleanup{slot};
    if (slot == nullptr) return;
    try {
        Napi::Object result = Napi::Object::New(env);
        result.Set("status", status);
        if (id != 0) result.Set("id", Napi::Number::New(env, static_cast<double>(id)));
        slot->deferred.Resolve(result);
    } catch (...) {
    }
}

void ResolveSlotOpenFailure(DeferredSlot* slot, napi_env env, const char* status) noexcept {
    SlotCleanup cleanup{slot};
    if (slot == nullptr) return;
    try {
        Napi::Object result = Napi::Object::New(env);
        result.Set("status", status);
        slot->deferred.Resolve(result);
    } catch (...) {
    }
}

void BeginClose(std::shared_ptr<SessionCore> core, DeferredSlot* slot, napi_env env);
Napi::Object MakeSessionObject(napi_env env, std::shared_ptr<SessionCore> core);
void CleanupTaskOffThread(Completion* task) noexcept;

// Main-thread TSFN entry for raw napi_call_threadsafe_function. Owns task and slot
// on entry and guarantees their release on every normal or exceptional exit.
void CallCompletionOnMain(napi_env env, napi_value, void*, void* data) {
    if (env == nullptr) {
        CleanupTaskOffThread(static_cast<Completion*>(data));
        return;
    }
    std::unique_ptr<Completion> owner(static_cast<Completion*>(data));
    if (owner == nullptr) return;
    Completion* task = owner.get();

    if (task->kind == TaskKind::Close) {
        try {
            Napi::HandleScope scope(env);
            FinishCloseOnMain(task->core, env, task->status);
        } catch (...) {
        }
        return;
    }

    SlotCleanup slotCleanup{task->slot};
    task->slot = nullptr;
    DeferredSlot* slot = slotCleanup.slot;
    if (slot == nullptr) return;

    std::shared_ptr<SessionCore> openedCore;
    try {
        Napi::HandleScope scope(env);
        if (task->kind == TaskKind::Wait) {
            Napi::Object result = Napi::Object::New(env);
            result.Set("id", Napi::Number::New(env, static_cast<double>(task->id)));
            if (task->status == UAT_V2_OK && task->bytes != nullptr) {
                result.Set("status", "completed");
                result.Set("text", Napi::String::New(env, reinterpret_cast<const char*>(task->bytes), task->length));
            } else {
                result.Set("status", TurnStatusName(task->status == UAT_V2_OK ? UAT_V2_FAILED : task->status));
            }
            if (task->bytes != nullptr) {
                uat_v2_free(task->bytes, task->length);
                task->bytes = nullptr;
            }
            slot->deferred.Resolve(result);
            task->core->FinishWait(task->status);
            return;
        }

        // TaskKind::Open
        if (task->status != UAT_V2_OK || task->raw == nullptr || task->sid == nullptr) {
            Napi::Object result = Napi::Object::New(env);
            result.Set("status", task->status == UAT_V2_INVALID ? "invalid" : "failed");
            slot->deferred.Resolve(result);
            return;
        }
        openedCore = std::make_shared<SessionCore>(task->raw);
        task->raw = nullptr; // now owned by openedCore (~SessionCore closes raw on failure)
        Napi::Object session = MakeSessionObject(env, openedCore);
        Napi::Object result = Napi::Object::New(env);
        result.Set("status", "ok");
        result.Set("sessionId", task->sid);
        result.Set("session", session);
        slot->deferred.Resolve(result);
        return;
    } catch (...) {
        slotCleanup.slot = nullptr; // disarm outer guard before passing slot to resolver
        try {
            if (openedCore != nullptr) {
                BeginClose(openedCore, nullptr, env); // closes handle off-thread, reaps worker
            }
        } catch (...) {
        }
        openedCore.reset();
        if (task->raw != nullptr) {
            (void)uat_v2_close(task->raw);
            task->raw = nullptr;
        }
        if (task->kind == TaskKind::Wait) {
            task->core->FinishWait(UAT_V2_UNKNOWN);
            ResolveSlotStatus(slot, env, task->id, "unknown");
        } else {
            ResolveSlotOpenFailure(slot, env, "failed");
        }
    }
}

void OnTsfnFinalize(napi_env, void*, void*) {}

napi_threadsafe_function MakeDispatcher(napi_env env) {
    Napi::Function noop = Napi::Function::New(env, [](const Napi::CallbackInfo& info) {
        return info.Env().Undefined();
    }, "uat.session.noop");
    napi_threadsafe_function tsfn = nullptr;
    napi_status status = napi_create_threadsafe_function(
        env, noop, Napi::Object::New(env), Napi::String::New(env, "uat.session"),
        0 /* unlimited queue */, 1 /* initial thread count */,
        nullptr /* finalize_data */, OnTsfnFinalize, nullptr /* context */,
        CallCompletionOnMain, &tsfn);
    if (status != napi_ok || tsfn == nullptr) throw Napi::Error::New(env);
    return tsfn;
}

void FailCloseOffThread(Completion* task, int32_t status) noexcept;

// Also used by Node when draining queued calls without a live environment.
void CleanupTaskOffThread(Completion* task) noexcept {
    if (task == nullptr) return;
    try {
        if (task->kind == TaskKind::Close) FailCloseOffThread(task, task->status);
        if (task->kind == TaskKind::Wait) task->core->FinishWait(UAT_V2_UNKNOWN);
        if (task->slot != nullptr) {
            task->slot->DisposeOffThread();
            task->slot = nullptr;
        }
        delete task; // ~Completion frees bytes via uat_v2_free and raw via uat_v2_close
    } catch (...) {
    }
}

void FailCloseOffThread(Completion* task, int32_t status) noexcept {
    if (task == nullptr || task->core == nullptr) return;
    try {
        std::vector<DeferredSlot*> waiters;
        uat_v2_session* handle = nullptr;
        {
            std::lock_guard lock(task->core->mutex);
            task->core->close_done = true;
            task->core->close_status = status;
            waiters.swap(task->core->close_waiters);
            handle = task->core->raw;
            task->core->raw = nullptr;
        }
        if (handle != nullptr) (void)uat_v2_close(handle);
        for (DeferredSlot* s : waiters) {
            if (s != nullptr) s->DisposeOffThread();
        }
    } catch (...) {
    }
}

// Hands ownership of tsfn and task to the main thread using raw N-API (no C++ new).
// napi_closing consumes this thread's reference; no retry or release is legal then.
// When task cannot be enqueued (even after one retry), cleans all native resources off-thread.
void HandoffBackground(napi_threadsafe_function& tsfn, Completion*& task) noexcept {
    napi_threadsafe_function t = tsfn;
    tsfn = nullptr;
    Completion* p = task;
    task = nullptr;

    napi_status st = napi_generic_failure;
    if (t != nullptr && p != nullptr) {
        st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        if (st != napi_ok && st != napi_closing) {
            st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        }
    }
    if (st != napi_closing && t != nullptr) napi_release_threadsafe_function(t, napi_tsfn_release);
    if (st != napi_ok) CleanupTaskOffThread(p);
}

void NameCurrentThread(const char* name) noexcept {
#ifdef __linux__
    (void)pthread_setname_np(pthread_self(), name);
#else
    (void)name;
#endif
}

// Exclusive uat_v2_close after cancelling and joining any outstanding native wait.
// Never overlaps another FFI call on this handle: submit and cancel run on the main
// thread under core->mutex. Wait delivery or cleanup publishes poison before waking close.
// Takes ownership of slot (when non-null) on every path.
void BeginClose(std::shared_ptr<SessionCore> core, DeferredSlot* slot, napi_env env) {
    {
        std::unique_lock lock(core->mutex);
        if (core->closing) {
            if (slot == nullptr) return;
            if (!core->close_done) {
                core->close_waiters.push_back(slot);
                return;
            }
            int32_t status = core->close_status;
            lock.unlock();
            ResolveCloseSlots({slot}, env, status);
            return;
        }
        if (slot != nullptr) core->close_waiters.push_back(slot);
        core->close_requested = true;
        core->closing = true;
    }

    Completion* task = nullptr;
    napi_threadsafe_function tsfn = nullptr;
    try {
        task = new Completion(TaskKind::Close, core, nullptr);
        tsfn = MakeDispatcher(env);
        std::thread([task, tsfn]() mutable {
            NameCurrentThread("uat-close");
            int32_t status = UAT_V2_UNKNOWN;
            try {
                uat_v2_session* handle = nullptr;
                bool poisoned = false;
                {
                    std::lock_guard lock(task->core->mutex);
                    poisoned = task->core->poisoned;
                    if (task->core->waiting_id != 0 && task->core->raw != nullptr) {
                        (void)uat_v2_cancel(task->core->raw, task->core->waiting_id);
                    }
                }
                {
                    std::unique_lock lock(task->core->mutex);
                    task->core->cv.wait(lock, [&task] { return task->core->waiting_id == 0; });
                    handle = task->core->raw;
                    task->core->raw = nullptr;
                    poisoned = poisoned || task->core->poisoned;
                }
                status = handle != nullptr ? uat_v2_close(handle) : UAT_V2_INVALID;
                // A poisoned session closes and reaps its worker cleanly but still reports UNKNOWN.
                if (poisoned) status = UAT_V2_UNKNOWN;
            } catch (...) {
                status = UAT_V2_UNKNOWN;
            }
            task->status = status;
            HandoffBackground(tsfn, task); // noexcept; nulls tsfn and task
        }).detach();
        task = nullptr; // owned by thread lambda from detach onwards
        tsfn = nullptr; // thread lambda owns the reference and releases via HandoffBackground
    } catch (...) {
        if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
        if (task != nullptr) { delete task; task = nullptr; }
        std::vector<DeferredSlot*> slots;
        {
            std::lock_guard lock(core->mutex);
            core->closing = false; // close thread never started; raw still owned by core
            slots.swap(core->close_waiters);
        }
        ResolveCloseSlots(std::move(slots), env, UAT_V2_FAILED);
    }
}

Napi::Object MakeSessionObject(napi_env env, std::shared_ptr<SessionCore> core) {
    auto session = Napi::Object::New(env);

    session.Set("submit", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        if (!args[0].IsString()) throw Napi::TypeError::New(nenv, "Expected string prompt");
        std::string prompt = args[0].As<Napi::String>().Utf8Value();

        uat_v2_session* handle = nullptr;
        uint64_t id = 0;
        int32_t status = UAT_V2_INVALID;
        {
            std::lock_guard lock(core->mutex);
            if (core->close_requested || core->raw == nullptr) {
                Napi::Object rejected = Napi::Object::New(nenv);
                rejected.Set("status", "invalid");
                return rejected;
            }
            if (core->poisoned || core->waiting_id != 0) {
                Napi::Object rejected = Napi::Object::New(nenv);
                rejected.Set("status", core->poisoned ? "unknown" : "busy");
                return rejected;
            }
            status = uat_v2_submit(core->raw, prompt.c_str(), &id);
            if (status == UAT_V2_UNKNOWN) core->poisoned = true;
            if (status != UAT_V2_OK || id == 0) {
                Napi::Object rejected = Napi::Object::New(nenv);
                rejected.Set("status", TurnStatusName(status));
                return rejected;
            }
            core->waiting_id = id;
            handle = core->raw;
        }

        DeferredSlot* slot = nullptr;
        Completion* task = nullptr;
        napi_threadsafe_function tsfn = nullptr;
        Napi::Promise promise;
        try {
            slot = new DeferredSlot(nenv);
            promise = slot->deferred.Promise();
            task = new Completion(TaskKind::Wait, core, slot);
            task->id = id;
            slot = nullptr; // ownership moved into task->slot
            tsfn = MakeDispatcher(nenv);
            std::thread([handle, task, tsfn]() mutable {
                NameCurrentThread("uat-wait");
                try {
                    // Task owns task->bytes from the moment uat_v2_wait writes it (~Completion frees).
                    int32_t ws = uat_v2_wait(handle, task->id, &task->bytes, &task->length);
                    task->status = (ws == UAT_V2_OK && task->bytes == nullptr) ? UAT_V2_FAILED : ws;
                } catch (...) {
                    task->status = UAT_V2_UNKNOWN;
                }
                HandoffBackground(tsfn, task); // noexcept; nulls tsfn and task
            }).detach();
            task = nullptr;
            tsfn = nullptr;
        } catch (...) {
            core->FinishWait(UAT_V2_UNKNOWN);
            if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
            DeferredSlot* s = (slot != nullptr) ? slot : (task != nullptr ? task->slot : nullptr);
            if (task != nullptr) { task->slot = nullptr; delete task; task = nullptr; }
            if (s != nullptr) {
                ResolveSlotStatus(s, nenv, id, "unknown");
                Napi::Object turn = Napi::Object::New(nenv);
                turn.Set("status", "submitted");
                turn.Set("id", Napi::Number::New(nenv, static_cast<double>(id)));
                turn.Set("result", promise);
                turn.Set("cancel", Napi::Function::New(nenv, [](const Napi::CallbackInfo& cb) {
                    return cb.Env().Undefined();
                }, "uat.noopCancel"));
                return turn;
            }
            throw Napi::Error::New(nenv, "Failed to allocate turn result slot");
        }

        Napi::Object turn = Napi::Object::New(nenv);
        turn.Set("status", "submitted");
        turn.Set("id", Napi::Number::New(nenv, static_cast<double>(id)));
        turn.Set("result", promise);
        turn.Set("cancel", Napi::Function::New(nenv, [weak = std::weak_ptr<SessionCore>(core), id](const Napi::CallbackInfo& cb) {
            if (auto c = weak.lock()) {
                std::lock_guard lock(c->mutex);
                if (!c->closing && c->raw != nullptr) (void)uat_v2_cancel(c->raw, id);
            }
            return cb.Env().Undefined();
        }, "uat.cancelTurn"));
        return turn;
    }, "submit"));

    session.Set("close", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) {
        DeferredSlot* slot = new DeferredSlot(args.Env());
        Napi::Promise promise = slot->deferred.Promise();
        BeginClose(core, slot, args.Env());
        return promise;
    }, "close"));

    session.Set("closeStatus", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        std::lock_guard lock(core->mutex);
        if (!core->closing) return args.Env().Null();
        if (!core->close_done) return args.Env().Undefined();
        return Napi::String::New(args.Env(), CloseStatusName(core->close_status));
    }, "closeStatus"));

    session.Set("dispose", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) {
        BeginClose(core, nullptr, args.Env());
        return args.Env().Undefined();
    }, "dispose"));

    return session;
}

Napi::Value OpenSession(const Napi::CallbackInfo& args) {
    napi_env env = args.Env();
    if (args.Length() < 7 || !args[0].IsString() || !args[1].IsString() ||
        !args[2].IsString() || !args[3].IsString() || !args[4].IsString() ||
        (!args[5].IsNull() && !args[5].IsString()) || !args[6].IsBoolean()) {
        throw Napi::TypeError::New(env, "Invalid native session options");
    }

    DeferredSlot* slot = nullptr;
    Completion* task = nullptr;
    napi_threadsafe_function tsfn = nullptr;
    Napi::Promise promise;
    try {
        slot = new DeferredSlot(env);
        promise = slot->deferred.Promise();
        task = new Completion(TaskKind::Open, nullptr, slot);
        slot = nullptr; // ownership moved into task->slot

        task->model = args[0].As<Napi::String>().Utf8Value();
        task->endpoint = args[1].As<Napi::String>().Utf8Value();
        task->key = args[2].As<Napi::String>().Utf8Value();
        task->cwd = args[3].As<Napi::String>().Utf8Value();
        task->data = args[4].As<Napi::String>().Utf8Value();
        task->hasResume = args[5].IsString();
        if (task->hasResume) task->resume = args[5].As<Napi::String>().Utf8Value();
        task->tools = args[6].As<Napi::Boolean>().Value() ? UAT_V2_READ : UAT_V2_NONE;

        tsfn = MakeDispatcher(env);
        std::thread([task, tsfn]() mutable {
            NameCurrentThread("uat-open");
            try {
                uat_v2_options options{
                    task->model.c_str(), task->endpoint.c_str(), task->key.c_str(),
                    task->cwd.c_str(), task->data.c_str(),
                    task->hasResume ? task->resume.c_str() : nullptr, task->tools
                };
                uat_v2_session* raw = nullptr;
                const char* sid = nullptr;
                int32_t status = uat_v2_open(&options, &raw, &sid);
                if (status == UAT_V2_OK && raw != nullptr && sid != nullptr) {
                    task->raw = raw; // owned by task (~Completion) until main thread moves it
                    task->sid = sid;
                    task->status = UAT_V2_OK;
                } else {
                    if (raw != nullptr) (void)uat_v2_close(raw);
                    task->raw = nullptr;
                    task->status = (status == UAT_V2_INVALID) ? UAT_V2_INVALID : UAT_V2_FAILED;
                }
            } catch (...) {
                task->status = UAT_V2_FAILED; // task->raw (if any) stays owned by ~Completion
            }
            HandoffBackground(tsfn, task); // noexcept; nulls tsfn and task
        }).detach();
        task = nullptr;
        tsfn = nullptr;
        return promise;
    } catch (...) {
        if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
        DeferredSlot* s = (slot != nullptr) ? slot : (task != nullptr ? task->slot : nullptr);
        if (task != nullptr) { task->slot = nullptr; delete task; task = nullptr; }
        if (s != nullptr) {
            ResolveSlotOpenFailure(s, env, "failed");
            return promise;
        }
        throw Napi::Error::New(env, "Failed to allocate session open state");
    }
}

// ---------------------------------------------------------------------------
// Streaming agent v3 bridge (uat_v3_*).
// v1/v2 state machines above are intentionally left untouched.
//
// Concurrency invariants:
// - One native reader thread per active input, started only after uat_v3_submit OK.
// - The reader never holds core->mutex inside uat_v3_next and never blocks on JS:
//   frames are handed to main thread via an unbounded TSFN with napi_tsfn_nonblocking.
// - submit/decide/cancel run on main thread under core->mutex and check closing/raw.
// - close sets closing under core->mutex first (blocking new submit/decide/cancel),
//   cancels the active input so a blocked uat_v3_next observes its native deadline,
//   waits for readers_alive == 0, then detaches raw and calls exclusive uat_v3_close.
// - Buffers from a successful uat_v3_next are freed exactly once with uat_v3_free.
// - A preallocated terminal V3StreamItem guarantees the JS turn settles even on OOM.
// ---------------------------------------------------------------------------

constexpr size_t V3_MAX_JSON_BYTES = 4 * 1024 * 1024;

struct V3FrameHandlerSlot {
    Napi::FunctionReference on_frame;
};

struct V3Core {
    std::mutex mutex;
    std::condition_variable cv;
    uat_v3_session* raw = nullptr;
    bool closing = false;
    bool close_done = false;
    int32_t close_status = UAT_V3_UNKNOWN;
    bool poisoned = false;
    bool queue = false;
    bool shutdown_sent = false;
    uint64_t active_input = 0;
    uint64_t cancelled_input = 0;
    int readers_alive = 0;
    std::vector<DeferredSlot*> close_waiters;
    V3FrameHandlerSlot* handler = nullptr;
    // Bounded TSFN backlog for non-terminal UPDATE items only. Approvals, callbacks
    // and FINAL are never dropped; the native reader never blocks on JS consumption.
    std::atomic<long> queued_updates{0};
    std::atomic<size_t> queued_update_bytes{0};
    std::atomic<long> dropped_updates{0};
    std::atomic<bool> backpressure_marked{false};

    ~V3Core() {
        // Only runs after every reader and close thread released its reference.
        if (raw != nullptr) (void)uat_v3_close(raw);
    }
};

constexpr long V3_MAX_QUEUED_UPDATES = 256;
constexpr size_t V3_MAX_QUEUED_UPDATE_BYTES = 8 * 1024 * 1024;
constexpr uint32_t V3_ITEM_BACKPRESSURE = 100;
constexpr uint32_t V3_ITEM_QUEUE_END = 101;

struct V3BytesGuard {
    uint8_t* bytes;
    size_t len;
    ~V3BytesGuard() {
        if (bytes != nullptr) uat_v3_free(bytes, len);
    }
};

struct V3StreamItem {
    std::shared_ptr<V3Core> core;
    uint64_t input_id = 0;
    uint64_t op_id = 0;
    bool queue_item = false;
    uint32_t kind = UAT_V3_FINAL;
    int32_t status = UAT_V3_OK;
    uint8_t token[32]{};
    bool has_text = false;
    std::string payload;
    bool counted_update = false;
    size_t byte_size = 0;

    ~V3StreamItem() {
        if (counted_update && core != nullptr) {
            core->queued_update_bytes.fetch_sub(byte_size, std::memory_order_relaxed);
            core->queued_updates.fetch_sub(1, std::memory_order_relaxed);
        }
    }
};

Napi::Object MakeV3StatusObject(napi_env env, const char* status) {
    Napi::Object obj = Napi::Object::New(env);
    obj.Set("status", Napi::String::New(env, status));
    return obj;
}

const char* V3CloseStatusName(int32_t status) {
    switch (status) {
        case UAT_V3_OK: return "closed";
        case UAT_V3_INVALID: return "invalid";
        case UAT_V3_UNKNOWN: return "unknown";
        default: return "failed";
    }
}

const char* V3SubmitStatusName(int32_t status) {
    switch (status) {
        case UAT_V3_INVALID: return "invalid";
        case UAT_V3_BUSY: return "busy";
        case UAT_V3_UNKNOWN: return "unknown";
        default: return "failed";
    }
}

struct JsonScan {
    const char* p;
    size_t len;
    size_t i;

    void skipWs() noexcept {
        while (i < len) {
            char c = p[i];
            if (c == ' ' || c == '\t' || c == '\n' || c == '\r') ++i;
            else break;
        }
    }

    bool parseString() noexcept {
        if (i >= len || p[i] != '"') return false;
        ++i;
        while (i < len) {
            unsigned char c = static_cast<unsigned char>(p[i]);
            if (c == '"') { ++i; return true; }
            if (c < 0x20) return false;
            if (c == '\\') {
                ++i;
                if (i >= len) return false;
                char esc = p[i];
                if (esc == 'u') {
                    if (i + 4 >= len) return false;
                    for (size_t k = 1; k <= 4; ++k) {
                        char h = p[i + k];
                        bool hex = (h >= '0' && h <= '9') || (h >= 'a' && h <= 'f') || (h >= 'A' && h <= 'F');
                        if (!hex) return false;
                    }
                    i += 5;
                } else if (esc == '"' || esc == '\\' || esc == '/' || esc == 'b' ||
                           esc == 'f' || esc == 'n' || esc == 'r' || esc == 't') {
                    ++i;
                } else {
                    return false;
                }
            } else {
                ++i;
            }
        }
        return false;
    }

    bool skipValue(unsigned depth = 0) noexcept {
        if (depth > 64) return false;
        skipWs();
        if (i >= len) return false;
        char c = p[i];
        if (c == '"') return parseString();
        if (c == '{') {
            ++i;
            skipWs();
            if (i < len && p[i] == '}') { ++i; return true; }
            for (;;) {
                skipWs();
                if (!parseString()) return false;
                skipWs();
                if (i >= len || p[i] != ':') return false;
                ++i;
                if (!skipValue(depth + 1)) return false;
                skipWs();
                if (i >= len) return false;
                if (p[i] == ',') { ++i; continue; }
                if (p[i] == '}') { ++i; return true; }
                return false;
            }
        }
        if (c == '[') {
            ++i;
            skipWs();
            if (i < len && p[i] == ']') { ++i; return true; }
            for (;;) {
                if (!skipValue(depth + 1)) return false;
                skipWs();
                if (i >= len) return false;
                if (p[i] == ',') { ++i; continue; }
                if (p[i] == ']') { ++i; return true; }
                return false;
            }
        }
        size_t start = i;
        while (i < len && p[i] != ',' && p[i] != '}' && p[i] != ']' &&
               p[i] != ' ' && p[i] != '\t' && p[i] != '\n' && p[i] != '\r') {
            ++i;
        }
        return i > start;
    }
};

bool IsBudgetReportBytes(const uint8_t* bytes, size_t len) noexcept {
    if (bytes == nullptr || len == 0) return false;
    JsonScan scan{reinterpret_cast<const char*>(bytes), len, 0};
    scan.skipWs();
    if (scan.i >= scan.len || scan.p[scan.i] != '{') return false;
    ++scan.i;
    scan.skipWs();
    if (scan.i < scan.len && scan.p[scan.i] == '}') return false;

    bool sawUpdate = false;
    bool isBudget = false;
    for (;;) {
        scan.skipWs();
        size_t keyStart = scan.i;
        if (!scan.parseString()) return false;
        size_t keyLen = scan.i - keyStart - 2;
        bool isUpdateKey = keyLen == 6 && std::memcmp(scan.p + keyStart + 1, "update", 6) == 0;
        scan.skipWs();
        if (scan.i >= scan.len || scan.p[scan.i] != ':') return false;
        ++scan.i;
        scan.skipWs();
        if (isUpdateKey) {
            if (sawUpdate) return false;
            sawUpdate = true;
            if (scan.i + 8 <= scan.len && std::memcmp(scan.p + scan.i, "\"budget\"", 8) == 0) {
                size_t save = scan.i;
                scan.i += 8;
                scan.skipWs();
                if (scan.i < scan.len && (scan.p[scan.i] == ',' || scan.p[scan.i] == '}')) {
                    isBudget = true;
                } else {
                    scan.i = save;
                    if (!scan.skipValue()) return false;
                }
            } else if (!scan.skipValue()) {
                return false;
            }
        } else if (!scan.skipValue()) {
            return false;
        }
        scan.skipWs();
        if (scan.i >= scan.len) return false;
        if (scan.p[scan.i] == ',') { ++scan.i; continue; }
        if (scan.p[scan.i] == '}') {
            ++scan.i;
            scan.skipWs();
            return isBudget && scan.i == scan.len;
        }
        return false;
    }
}

V3StreamItem* MakeV3FrameItem(std::shared_ptr<V3Core>& core, const uat_v3_frame& frame) noexcept {
    V3StreamItem* item = nullptr;
    try {
        item = new V3StreamItem();
        item->core = core;
        item->queue_item = core->queue;
        item->input_id = frame.input_id;
        item->kind = frame.kind;
        item->status = frame.status;
        if (frame.kind == UAT_V3_APPROVAL || frame.kind == UAT_V3_CALLBACK || frame.kind == UAT_V3_HOOK) {
            std::memcpy(item->token, frame.token, 32);
        }
        if (frame.bytes != nullptr && frame.len > 0) {
            item->payload.assign(reinterpret_cast<const char*>(frame.bytes), frame.len);
        }
        if (frame.kind == UAT_V3_UPDATE && !IsBudgetReportBytes(frame.bytes, frame.len)) {
            item->byte_size = item->payload.size();
            item->counted_update = true;
            core->queued_update_bytes.fetch_add(item->byte_size, std::memory_order_relaxed);
            core->queued_updates.fetch_add(1, std::memory_order_relaxed);
        }
        return item;
    } catch (...) {
        delete item;
        return nullptr;
    }
}

void V3StreamCallJs(napi_env env, napi_value, void*, void* data) {
    std::unique_ptr<V3StreamItem> item(static_cast<V3StreamItem*>(data));
    if (!item || env == nullptr) return;

    V3FrameHandlerSlot* handler = nullptr;
    {
        std::lock_guard lock(item->core->mutex);
        handler = item->core->handler;
    }
    if (handler == nullptr) return;

    try {
        Napi::HandleScope scope(env);
        if (item->kind == V3_ITEM_BACKPRESSURE) {
            item->core->backpressure_marked.store(false, std::memory_order_relaxed);
            Napi::Object obj = Napi::Object::New(env);
            obj.Set("kind", Napi::String::New(env, "backpressure"));
            if (item->queue_item) {
                obj.Set("opId", Napi::String::New(env, std::to_string(item->op_id)));
                obj.Set("inputId", Napi::String::New(env, std::to_string(item->input_id)));
            } else {
                obj.Set("inputId", Napi::Number::New(env, static_cast<double>(item->input_id)));
            }
            obj.Set("dropped", Napi::Number::New(env, static_cast<double>(item->core->dropped_updates.exchange(0, std::memory_order_relaxed))));
            try { handler->on_frame.Call({ obj }); } catch (...) {}
            return;
        }

        if (item->queue_item) {
            const char* kind = "unknown";
            switch (item->kind) {
                case UAT_V3_FINAL: kind = "final"; break;
                case UAT_V3_UPDATE: kind = "update"; break;
                case UAT_V3_APPROVAL: kind = "approval"; break;
                case UAT_V3_CALLBACK: kind = "callback"; break;
                case UAT_V3_HOOK: kind = "hook"; break;
                case UAT_V3_ACCEPTED: kind = "accepted"; break;
                case UAT_V3_RESULT: kind = "result"; break;
                case UAT_V3_CLOSED: kind = "closed"; break;
                case V3_ITEM_QUEUE_END: kind = "queue_end"; break;
                default: break;
            }
            Napi::Object obj = Napi::Object::New(env);
            obj.Set("kind", Napi::String::New(env, kind));
            obj.Set("opId", Napi::String::New(env, std::to_string(item->op_id)));
            obj.Set("inputId", Napi::String::New(env, std::to_string(item->input_id)));
            obj.Set("status", Napi::Number::New(env, item->status));
            if (item->kind == UAT_V3_UPDATE || item->kind == UAT_V3_ACCEPTED ||
                item->kind == UAT_V3_RESULT || item->kind == UAT_V3_FINAL) {
                obj.Set("data", Napi::String::New(env, item->payload.data(), item->payload.size()));
            } else if (item->kind == UAT_V3_APPROVAL || item->kind == UAT_V3_CALLBACK || item->kind == UAT_V3_HOOK) {
                Napi::Uint8Array token = Napi::Uint8Array::New(env, 32);
                std::memcpy(token.Data(), item->token, 32);
                obj.Set("token", token);
                obj.Set("data", Napi::String::New(env, item->payload.data(), item->payload.size()));
            }
            try { handler->on_frame.Call({ obj }); } catch (...) {}
            return;
        }

        Napi::Object obj = Napi::Object::New(env);
        const char* kind = item->kind == UAT_V3_UPDATE ? "update"
                         : (item->kind == UAT_V3_APPROVAL ? "approval"
                         : (item->kind == UAT_V3_CALLBACK ? "callback"
                         : (item->kind == UAT_V3_HOOK ? "hook" : "final")));
        obj.Set("kind", Napi::String::New(env, kind));
        obj.Set("inputId", Napi::Number::New(env, static_cast<double>(item->input_id)));
        if (item->kind == UAT_V3_UPDATE) {
            obj.Set("data", Napi::String::New(env, item->payload.data(), item->payload.size()));
        } else if (item->kind == UAT_V3_APPROVAL || item->kind == UAT_V3_CALLBACK || item->kind == UAT_V3_HOOK) {
            Napi::Uint8Array token = Napi::Uint8Array::New(env, 32);
            std::memcpy(token.Data(), item->token, 32);
            obj.Set("token", token);
            obj.Set("data", Napi::String::New(env, item->payload.data(), item->payload.size()));
        } else {
            obj.Set("status", Napi::Number::New(env, item->status));
            if (item->has_text && item->status == UAT_V3_OK) {
                obj.Set("text", Napi::String::New(env, item->payload.data(), item->payload.size()));
            }
        }
        try {
            handler->on_frame.Call({ obj });
        } catch (...) {
            // JS listener errors are isolated from native stream delivery.
        }
    } catch (...) {
        // Failing to construct a native frame object leaves stream state uncertain.
        std::lock_guard lock(item->core->mutex);
        item->core->poisoned = true;
    }
}

napi_threadsafe_function MakeV3StreamTsfn(napi_env env) {
    Napi::Function noop = Napi::Function::New(env, [](const Napi::CallbackInfo& info) {
        return info.Env().Undefined();
    }, "uat.v3.stream.noop");
    // max_queue_size = 0 with napi_tsfn_nonblocking means the reader thread never blocks.
    // Backlog size is bounded at the producer by coalescing excess UPDATE items.
    napi_threadsafe_function tsfn = nullptr;
    napi_status status = napi_create_threadsafe_function(
        env, noop, Napi::Object::New(env), Napi::String::New(env, "uat.v3.stream"),
        0, 1, nullptr, nullptr, nullptr, V3StreamCallJs, &tsfn);
    if (status != napi_ok || tsfn == nullptr) throw Napi::Error::New(env, "Failed to create v3 stream dispatcher");
    return tsfn;
}

struct V3ReaderArgs {
    std::shared_ptr<V3Core> core;
    uat_v3_session* raw;
    uint64_t input_id;
    napi_threadsafe_function tsfn;
    V3StreamItem* terminal; // preallocated on main thread; sole owner is this reader
};

void RunV3Reader(V3ReaderArgs* raw_args) {
    std::unique_ptr<V3ReaderArgs> args(raw_args);
    std::shared_ptr<V3Core> core = args->core;
    uat_v3_session* raw = args->raw;
    const uint64_t input_id = args->input_id;
    napi_threadsafe_function tsfn = args->tsfn;
    std::unique_ptr<V3StreamItem> terminal(args->terminal);
    args.reset();

    bool tsfn_live = true;
    auto send_item = [&](V3StreamItem* item) noexcept -> bool {
        if (item == nullptr) return false;
        if (!tsfn_live) {
            delete item;
            return false;
        }
        napi_status st = napi_call_threadsafe_function(tsfn, item, napi_tsfn_nonblocking);
        if (st == napi_ok) return true;
        if (st == napi_closing) {
            tsfn_live = false;
            delete item;
        } else {
            delete item;
            std::lock_guard lock(core->mutex);
            core->poisoned = true;
        }
        return false;
    };

    NameCurrentThread("uat-v3-next");
    bool terminal_sent = false;
    int32_t synth_status = UAT_V3_CANCELLED;

    for (;;) {
        {
            std::lock_guard lock(core->mutex);
            if (core->closing || core->raw != raw) {
                synth_status = core->poisoned ? UAT_V3_UNKNOWN : UAT_V3_CANCELLED;
                break;
            }
        }

        uat_v3_frame frame{};
        int32_t rc = uat_v3_next(raw, &frame);
        V3BytesGuard bytes_guard{frame.bytes, frame.len};

        bool closing_now = false;
        {
            std::lock_guard lock(core->mutex);
            closing_now = core->closing || core->raw != raw;
        }

        if (rc == UAT_V3_OK && frame.kind == UAT_V3_FINAL) {
            terminal->kind = UAT_V3_FINAL;
            terminal->input_id = input_id;
            terminal->status = frame.status;
            terminal->has_text = (frame.status == UAT_V3_OK);
            terminal->payload.clear();
            if (terminal->has_text && frame.bytes != nullptr && frame.len > 0) {
                try {
                    terminal->payload.assign(reinterpret_cast<const char*>(frame.bytes), frame.len);
                } catch (...) {
                    terminal->status = UAT_V3_UNKNOWN;
                    terminal->has_text = false;
                    std::lock_guard lock(core->mutex);
                    core->poisoned = true;
                }
            }
            {
                std::lock_guard lock(core->mutex);
                if (core->active_input == input_id) core->active_input = 0;
                core->readers_alive -= 1;
                core->cv.notify_all();
            }
            terminal_sent = true;
            send_item(terminal.release());
            break;
        }

        if (rc == UAT_V3_OK && !closing_now &&
            (frame.kind == UAT_V3_UPDATE || frame.kind == UAT_V3_APPROVAL ||
             frame.kind == UAT_V3_CALLBACK || frame.kind == UAT_V3_HOOK)) {
            if (frame.kind == UAT_V3_UPDATE && !IsBudgetReportBytes(frame.bytes, frame.len)) {
                const long queued = core->queued_updates.load(std::memory_order_relaxed);
                const size_t bytes = core->queued_update_bytes.load(std::memory_order_relaxed);
                if (queued >= V3_MAX_QUEUED_UPDATES || bytes + frame.len > V3_MAX_QUEUED_UPDATE_BYTES) {
                    // Coalesce excess UPDATEs into one gap/backpressure marker; keep draining uat_v3_next.
                    core->dropped_updates.fetch_add(1, std::memory_order_relaxed);
                    bool expected = false;
                    if (core->backpressure_marked.compare_exchange_strong(expected, true)) {
                        V3StreamItem* mark = nullptr;
                        try {
                            mark = new V3StreamItem();
                            mark->core = core;
                            mark->input_id = input_id;
                            mark->kind = V3_ITEM_BACKPRESSURE;
                        } catch (...) {
                            delete mark;
                            mark = nullptr;
                        }
                        const bool sent = mark != nullptr && send_item(mark);
                        if (!sent) {
                            core->backpressure_marked.store(false, std::memory_order_relaxed);
                            if (!tsfn_live) {
                                synth_status = UAT_V3_CANCELLED;
                                break;
                            }
                        }
                    }
                    continue;
                }
            }
            V3StreamItem* item = MakeV3FrameItem(core, frame);
            if (item == nullptr) {
                {
                    std::lock_guard lock(core->mutex);
                    core->poisoned = true;
                }
                synth_status = UAT_V3_UNKNOWN;
                break;
            }
            if (!send_item(item)) {
                synth_status = tsfn_live ? UAT_V3_UNKNOWN : UAT_V3_CANCELLED;
                break;
            }
            continue;
        }

        if (rc != UAT_V3_OK) {
            synth_status = UAT_V3_UNKNOWN;
            std::lock_guard lock(core->mutex);
            core->poisoned = true;
        } else if (closing_now) {
            synth_status = core->poisoned ? UAT_V3_UNKNOWN : UAT_V3_CANCELLED;
        } else {
            synth_status = UAT_V3_UNKNOWN;
            std::lock_guard lock(core->mutex);
            core->poisoned = true;
        }
        break;
    }

    if (!terminal_sent) {
        {
            std::lock_guard lock(core->mutex);
            if (core->active_input == input_id) core->active_input = 0;
            core->readers_alive -= 1;
            core->cv.notify_all();
        }
        terminal->kind = UAT_V3_FINAL;
        terminal->input_id = input_id;
        terminal->status = synth_status;
        terminal->has_text = false;
        terminal->payload.clear();
        send_item(terminal.release());
    }

    if (tsfn_live) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
}

struct V3QueueReaderArgs {
    std::shared_ptr<V3Core> core;
    uat_v3_session* raw;
    napi_threadsafe_function tsfn;
    V3StreamItem* end_item;
};

void RunV3QueueReader(V3QueueReaderArgs* raw_args) {
    std::unique_ptr<V3QueueReaderArgs> args(raw_args);
    std::shared_ptr<V3Core> core = args->core;
    uat_v3_session* raw = args->raw;
    napi_threadsafe_function tsfn = args->tsfn;
    std::unique_ptr<V3StreamItem> end_item(args->end_item);

    bool tsfn_live = true;
    auto send_item = [&](V3StreamItem* item) noexcept -> bool {
        if (item == nullptr) return false;
        if (!tsfn_live) {
            delete item;
            return false;
        }
        napi_status st = napi_call_threadsafe_function(tsfn, item, napi_tsfn_nonblocking);
        if (st == napi_ok) return true;
        if (st == napi_closing) {
            tsfn_live = false;
            delete item;
        } else {
            delete item;
            std::lock_guard lock(core->mutex);
            core->poisoned = true;
        }
        return false;
    };

    NameCurrentThread("uat-v3-next-ex");
    bool clean_end = false;

    for (;;) {
        {
            std::lock_guard lock(core->mutex);
            if (core->raw != raw) { clean_end = true; break; }
        }

        uat_v3_frame frame{};
        uint64_t op_id = 0;
        int32_t rc = uat_v3_next_ex(raw, &frame, &op_id);
        V3BytesGuard bytes_guard{frame.bytes, frame.len};

        bool closing_now = false;
        bool detached = false;
        {
            std::lock_guard lock(core->mutex);
            closing_now = core->closing;
            detached = core->raw != raw;
        }

        if (rc != UAT_V3_OK) {
            if (!closing_now && !detached) {
                std::lock_guard lock(core->mutex);
                core->poisoned = true;
            }
            clean_end = closing_now || detached;
            break;
        }

        if (frame.kind == UAT_V3_CLOSED) {
            if (!closing_now && !detached) {
                V3StreamItem* item = MakeV3FrameItem(core, frame);
                if (item != nullptr) {
                    item->op_id = op_id;
                    (void)send_item(item);
                }
            }
            clean_end = true;
            break;
        }

        if (closing_now || detached) {
            clean_end = true;
            break;
        }

        if (frame.kind == UAT_V3_UPDATE && !IsBudgetReportBytes(frame.bytes, frame.len)) {
            const long queued = core->queued_updates.load(std::memory_order_relaxed);
            const size_t bytes = core->queued_update_bytes.load(std::memory_order_relaxed);
            if (queued >= V3_MAX_QUEUED_UPDATES || bytes + frame.len > V3_MAX_QUEUED_UPDATE_BYTES) {
                core->dropped_updates.fetch_add(1, std::memory_order_relaxed);
                bool expected = false;
                if (core->backpressure_marked.compare_exchange_strong(expected, true)) {
                    V3StreamItem* mark = nullptr;
                    try {
                        mark = new V3StreamItem();
                        mark->core = core;
                        mark->queue_item = true;
                        mark->input_id = frame.input_id;
                        mark->op_id = op_id;
                        mark->kind = V3_ITEM_BACKPRESSURE;
                    } catch (...) {
                        delete mark;
                        mark = nullptr;
                    }
                    const bool sent = mark != nullptr && send_item(mark);
                    if (!sent) {
                        core->backpressure_marked.store(false, std::memory_order_relaxed);
                        clean_end = !tsfn_live;
                        break;
                    }
                }
                continue;
            }
        }

        V3StreamItem* item = MakeV3FrameItem(core, frame);
        if (item == nullptr) {
            { std::lock_guard lock(core->mutex); core->poisoned = true; }
            clean_end = false;
            break;
        }
        item->op_id = op_id;
        if (!send_item(item)) {
            clean_end = !tsfn_live;
            break;
        }
    }

    {
        std::lock_guard lock(core->mutex);
        core->readers_alive -= 1;
        core->cv.notify_all();
    }

    if (!clean_end && end_item != nullptr) {
        send_item(end_item.release());
    }
    if (tsfn_live) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
}

bool StartV3QueueReader(std::shared_ptr<V3Core>& core, napi_env env) {
    std::unique_ptr<V3StreamItem> end_item;
    V3QueueReaderArgs* rargs = nullptr;
    napi_threadsafe_function tsfn = nullptr;
    bool counted = false;
    try {
        end_item.reset(new V3StreamItem());
        end_item->core = core;
        end_item->queue_item = true;
        end_item->kind = V3_ITEM_QUEUE_END;
        end_item->status = UAT_V3_UNKNOWN;
        tsfn = MakeV3StreamTsfn(env);
        uat_v3_session* raw = nullptr;
        {
            std::lock_guard lock(core->mutex);
            if (core->raw == nullptr || core->closing) {
                if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
                return false;
            }
            raw = core->raw;
            core->readers_alive += 1;
            counted = true;
        }
        rargs = new V3QueueReaderArgs{core, raw, tsfn, end_item.get()};
        std::thread(RunV3QueueReader, rargs).detach();
        end_item.release();
        rargs = nullptr;
        tsfn = nullptr;
        return true;
    } catch (...) {
        delete rargs;
        if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
        if (counted) {
            std::lock_guard lock(core->mutex);
            core->readers_alive -= 1;
            core->cv.notify_all();
        }
        return false;
    }
}

struct V3CloseTask {
    std::shared_ptr<V3Core> core;
    DeferredSlot* slot;
    int32_t status = UAT_V3_FAILED;

    V3CloseTask(std::shared_ptr<V3Core> c, DeferredSlot* s) noexcept
        : core(std::move(c)), slot(s) {}
};

void ResolveV3CloseSlots(std::vector<DeferredSlot*>& slots, napi_env env, int32_t status) noexcept {
    for (DeferredSlot* s : slots) {
        SlotCleanup cleanup{s};
        if (s == nullptr) continue;
        try {
            s->deferred.Resolve(MakeV3StatusObject(env, V3CloseStatusName(status)));
        } catch (...) {
        }
    }
    slots.clear();
}

void V3FailCloseOffThread(V3CloseTask* task, int32_t status) noexcept {
    if (task == nullptr || task->core == nullptr) return;
    try {
        std::vector<DeferredSlot*> waiters;
        uat_v3_session* handle = nullptr;
        {
            std::lock_guard lock(task->core->mutex);
            task->core->close_done = true;
            task->core->close_status = status;
            waiters.swap(task->core->close_waiters);
            handle = task->core->raw;
            task->core->raw = nullptr;
        }
        if (handle != nullptr) (void)uat_v3_close(handle);
        for (DeferredSlot* s : waiters) {
            if (s != nullptr) s->DisposeOffThread();
        }
    } catch (...) {
    }
}

void V3CloseCleanupOffThread(V3CloseTask* task) noexcept {
    if (task == nullptr) return;
    try {
        V3FailCloseOffThread(task, task->status);
        if (task->slot != nullptr) {
            task->slot->DisposeOffThread();
            task->slot = nullptr;
        }
        delete task;
    } catch (...) {
    }
}

void V3CloseCallJs(napi_env env, napi_value, void*, void* data) {
    V3CloseTask* task = static_cast<V3CloseTask*>(data);
    if (task == nullptr) return;
    if (env == nullptr) {
        V3CloseCleanupOffThread(task);
        return;
    }
    std::unique_ptr<V3CloseTask> owner(task);
    DeferredSlot* slot = task->slot;
    task->slot = nullptr;
    SlotCleanup slotCleanup{slot};
    try {
        Napi::HandleScope scope(env);
        std::vector<DeferredSlot*> waiters;
        {
            std::lock_guard lock(task->core->mutex);
            task->core->close_done = true;
            task->core->close_status = task->status;
            waiters.swap(task->core->close_waiters);
        }
        if (slot != nullptr) {
            try {
                slot->deferred.Resolve(MakeV3StatusObject(env, V3CloseStatusName(task->status)));
            } catch (...) {
            }
        }
        ResolveV3CloseSlots(waiters, env, task->status);
    } catch (...) {
    }
}

napi_threadsafe_function MakeV3CloseTsfn(napi_env env) {
    Napi::Function noop = Napi::Function::New(env, [](const Napi::CallbackInfo& info) {
        return info.Env().Undefined();
    }, "uat.v3.close.noop");
    napi_threadsafe_function tsfn = nullptr;
    napi_status status = napi_create_threadsafe_function(
        env, noop, Napi::Object::New(env), Napi::String::New(env, "uat.v3.close"),
        0, 1, nullptr, nullptr, nullptr, V3CloseCallJs, &tsfn);
    if (status != napi_ok || tsfn == nullptr) throw Napi::Error::New(env, "Failed to create v3 close dispatcher");
    return tsfn;
}

void V3HandoffClose(napi_threadsafe_function& tsfn, V3CloseTask*& task) noexcept {
    napi_threadsafe_function t = tsfn;
    tsfn = nullptr;
    V3CloseTask* p = task;
    task = nullptr;

    napi_status st = napi_generic_failure;
    if (t != nullptr && p != nullptr) {
        st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        if (st != napi_ok && st != napi_closing) {
            st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        }
    }
    if (st != napi_closing && t != nullptr) napi_release_threadsafe_function(t, napi_tsfn_release);
    if (st != napi_ok) V3CloseCleanupOffThread(p);
}

void BeginV3Close(std::shared_ptr<V3Core> core, DeferredSlot* slot, napi_env env) {
    {
        std::unique_lock lock(core->mutex);
        if (core->closing) {
            if (slot == nullptr) return;
            if (!core->close_done) {
                core->close_waiters.push_back(slot);
                return;
            }
            int32_t status = core->close_status;
            lock.unlock();
            std::vector<DeferredSlot*> one{slot};
            ResolveV3CloseSlots(one, env, status);
            return;
        }
        if (slot != nullptr) core->close_waiters.push_back(slot);
        core->closing = true;
    }

    V3CloseTask* task = nullptr;
    napi_threadsafe_function tsfn = nullptr;
    try {
        task = new V3CloseTask(core, nullptr);
        tsfn = MakeV3CloseTsfn(env);
        std::thread([task, tsfn]() mutable {
            NameCurrentThread("uat-v3-close");
            int32_t status = UAT_V3_UNKNOWN;
            try {
                uat_v3_session* shutdown_raw = nullptr;
                {
                    std::lock_guard lock(task->core->mutex);
                    if (task->core->queue) {
                        if (!task->core->shutdown_sent && task->core->raw != nullptr) {
                            task->core->shutdown_sent = true;
                            shutdown_raw = task->core->raw;
                        }
                    } else {
                        uint64_t cancel_id = task->core->active_input;
                        if (cancel_id != 0 && task->core->cancelled_input != cancel_id &&
                            task->core->raw != nullptr) {
                            task->core->cancelled_input = cancel_id;
                            (void)uat_v3_cancel(task->core->raw, cancel_id);
                        }
                    }
                }
                if (shutdown_raw != nullptr) {
                    (void)uat_v3_shutdown(shutdown_raw);
                }
                {
                    std::unique_lock lock(task->core->mutex);
                    task->core->cv.wait(lock, [&task] { return task->core->readers_alive == 0; });
                }
                uat_v3_session* handle = nullptr;
                bool poisoned = false;
                {
                    std::lock_guard lock(task->core->mutex);
                    handle = task->core->raw;
                    task->core->raw = nullptr;
                    poisoned = task->core->poisoned;
                }
                status = handle != nullptr ? uat_v3_close(handle) : UAT_V3_INVALID;
                if (poisoned) status = UAT_V3_UNKNOWN;
            } catch (...) {
                status = UAT_V3_UNKNOWN;
            }
            task->status = status;
            V3HandoffClose(tsfn, task);
        }).detach();
        task = nullptr;
        tsfn = nullptr;
    } catch (...) {
        if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
        delete task;
        std::vector<DeferredSlot*> slots;
        {
            std::lock_guard lock(core->mutex);
            core->closing = false;
            slots.swap(core->close_waiters);
        }
        ResolveV3CloseSlots(slots, env, UAT_V3_FAILED);
    }
}

bool ParseV3IdArg(const Napi::Value& value, uint64_t& out) {
    if (value.IsNumber()) {
        double d = value.As<Napi::Number>().DoubleValue();
        if (!(d >= 1.0) || d > 9007199254740991.0) return false;
        uint64_t n = static_cast<uint64_t>(d);
        if (static_cast<double>(n) != d) return false;
        out = n;
        return true;
    }
    if (value.IsString()) {
        std::string s = value.As<Napi::String>().Utf8Value();
        if (s.empty() || s.size() > 20 || s[0] == '0') return false;
        uint64_t parsed = 0;
        auto res = std::from_chars(s.data(), s.data() + s.size(), parsed);
        if (res.ec != std::errc() || res.ptr != s.data() + s.size() || parsed == 0) return false;
        out = parsed;
        return true;
    }
    return false;
}

Napi::Object MakeV3SessionObject(napi_env env, std::shared_ptr<V3Core> core) {
    auto session = Napi::Object::New(env);

    session.Set("submit", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        if (!args[0].IsString()) throw Napi::TypeError::New(nenv, "Expected JSON input string");
        std::string json = args[0].As<Napi::String>().Utf8Value();
        if (json.empty() || json.size() > V3_MAX_JSON_BYTES || json.find('\0') != std::string::npos) {
            return MakeV3StatusObject(nenv, "invalid");
        }

        uat_v3_session* raw = nullptr;
        uint64_t input_id = 0;
        bool queue_mode = false;
        {
            std::lock_guard lock(core->mutex);
            if (core->closing || core->raw == nullptr) return MakeV3StatusObject(nenv, "invalid");
            if (core->poisoned) return MakeV3StatusObject(nenv, "unknown");
            queue_mode = core->queue;
            if (!queue_mode && (core->active_input != 0 || core->readers_alive != 0)) {
                return MakeV3StatusObject(nenv, "busy");
            }
            int32_t st = uat_v3_submit(core->raw, json.c_str(), &input_id);
            if (st != UAT_V3_OK || input_id == 0) {
                if (st == UAT_V3_UNKNOWN) core->poisoned = true;
                return MakeV3StatusObject(nenv, V3SubmitStatusName(st));
            }
            if (queue_mode) {
                Napi::Object out = Napi::Object::New(nenv);
                out.Set("status", Napi::String::New(nenv, "submitted"));
                out.Set("opId", Napi::String::New(nenv, std::to_string(input_id)));
                return out;
            }
            core->active_input = input_id;
            core->cancelled_input = 0;
            core->readers_alive += 1;
            raw = core->raw;
        }

        std::unique_ptr<V3StreamItem> terminal;
        V3ReaderArgs* rargs = nullptr;
        napi_threadsafe_function tsfn = nullptr;
        bool spawned = false;
        try {
            terminal.reset(new V3StreamItem());
            terminal->core = core;
            tsfn = MakeV3StreamTsfn(nenv);
            rargs = new V3ReaderArgs{core, raw, input_id, tsfn, terminal.get()};
            std::thread(RunV3Reader, rargs).detach();
            spawned = true;
            terminal.release();
            rargs = nullptr;
            tsfn = nullptr;
        } catch (...) {
        }

        if (!spawned) {
            delete rargs;
            if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
            {
                std::lock_guard lock(core->mutex);
                core->active_input = 0;
                core->readers_alive -= 1;
                core->poisoned = true;
                if (!core->closing) (void)uat_v3_cancel(raw, input_id);
            }
            return MakeV3StatusObject(nenv, "unknown");
        }

        Napi::Object out = Napi::Object::New(nenv);
        out.Set("status", Napi::String::New(nenv, "submitted"));
        out.Set("id", Napi::Number::New(nenv, static_cast<double>(input_id)));
        return out;
    }, "v3.submit"));

    session.Set("respond", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        if (args.Length() < 3 || !args[1].IsTypedArray() || !args[2].IsString()) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        Napi::TypedArray base = args[1].As<Napi::TypedArray>();
        if (base.TypedArrayType() != napi_uint8_array || base.ByteLength() != 32) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        Napi::Uint8Array arr = args[1].As<Napi::Uint8Array>();
        uint8_t token[32];
        std::memcpy(token, arr.Data(), 32);
        std::string response = args[2].As<Napi::String>().Utf8Value();
        if (response.empty() || response.size() > V3_MAX_JSON_BYTES || response.find('\0') != std::string::npos) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        uint64_t id = 0;
        if (!ParseV3IdArg(args[0], id)) return Napi::Number::New(nenv, UAT_V3_INVALID);

        std::lock_guard lock(core->mutex);
        if (core->closing || core->raw == nullptr) return Napi::Number::New(nenv, UAT_V3_INVALID);
        if (!core->queue && (core->active_input != id || core->cancelled_input == id)) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        int32_t st = uat_v3_respond(core->raw, id, token, response.c_str());
        if (st == UAT_V3_UNKNOWN) core->poisoned = true;
        return Napi::Number::New(nenv, st);
    }, "v3.respond"));

    session.Set("cancel", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        if (args.Length() < 1 || !args[0].IsNumber()) return Napi::Number::New(nenv, UAT_V3_INVALID);
        int64_t raw_id = args[0].As<Napi::Number>().Int64Value();
        if (raw_id <= 0) return Napi::Number::New(nenv, UAT_V3_INVALID);
        uint64_t id = static_cast<uint64_t>(raw_id);
        std::lock_guard lock(core->mutex);
        if (core->queue) return Napi::Number::New(nenv, UAT_V3_INVALID);
        if (core->closing || core->raw == nullptr) return Napi::Number::New(nenv, UAT_V3_INVALID);
        if (core->active_input == 0 || core->active_input != id) return Napi::Number::New(nenv, UAT_V3_INVALID);
        if (core->cancelled_input == id) return Napi::Number::New(nenv, UAT_V3_OK);
        int32_t st = uat_v3_cancel(core->raw, id);
        if (st == UAT_V3_OK) core->cancelled_input = id;
        return Napi::Number::New(nenv, st);
    }, "v3.cancel"));

    session.Set("decide", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        if (args.Length() < 3 || !args[1].IsTypedArray() || !args[2].IsBoolean()) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        Napi::TypedArray base = args[1].As<Napi::TypedArray>();
        if (base.TypedArrayType() != napi_uint8_array || base.ByteLength() != 32) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        Napi::Uint8Array arr = args[1].As<Napi::Uint8Array>();
        uint8_t token[32];
        std::memcpy(token, arr.Data(), 32);
        uint64_t id = 0;
        if (!ParseV3IdArg(args[0], id)) return Napi::Number::New(nenv, UAT_V3_INVALID);
        uint32_t allow = args[2].As<Napi::Boolean>().Value() ? 1u : 0u;

        std::lock_guard lock(core->mutex);
        if (core->closing || core->raw == nullptr) return Napi::Number::New(nenv, UAT_V3_INVALID);
        if (!core->queue && (core->active_input != id || core->cancelled_input == id)) {
            return Napi::Number::New(nenv, UAT_V3_INVALID);
        }
        int32_t st = uat_v3_decide(core->raw, id, token, allow);
        if (st == UAT_V3_UNKNOWN) core->poisoned = true;
        return Napi::Number::New(nenv, st);
    }, "v3.decide"));

    session.Set("command", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        if (args.Length() < 1 || !args[0].IsString()) return MakeV3StatusObject(nenv, "invalid");
        std::string json = args[0].As<Napi::String>().Utf8Value();
        if (json.empty() || json.size() > V3_MAX_JSON_BYTES || json.find('\0') != std::string::npos) {
            return MakeV3StatusObject(nenv, "invalid");
        }
        std::lock_guard lock(core->mutex);
        if (!core->queue || core->closing || core->raw == nullptr) return MakeV3StatusObject(nenv, "invalid");
        if (core->poisoned) return MakeV3StatusObject(nenv, "unknown");
        uint64_t command_op = 0;
        int32_t st = uat_v3_command(core->raw, json.c_str(), &command_op);
        if (st != UAT_V3_OK || command_op == 0) {
            if (st == UAT_V3_UNKNOWN) core->poisoned = true;
            return MakeV3StatusObject(nenv, V3SubmitStatusName(st));
        }
        Napi::Object out = Napi::Object::New(nenv);
        out.Set("status", Napi::String::New(nenv, "submitted"));
        out.Set("opId", Napi::String::New(nenv, std::to_string(command_op)));
        return out;
    }, "v3.command"));

    session.Set("shutdown", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        napi_env nenv = args.Env();
        std::lock_guard lock(core->mutex);
        if (!core->queue || core->raw == nullptr) return Napi::Number::New(nenv, UAT_V3_INVALID);
        if (core->poisoned) return Napi::Number::New(nenv, UAT_V3_UNKNOWN);
        if (core->shutdown_sent || core->closing) return Napi::Number::New(nenv, UAT_V3_OK);
        int32_t st = uat_v3_shutdown(core->raw);
        if (st == UAT_V3_OK) core->shutdown_sent = true;
        if (st == UAT_V3_UNKNOWN) core->poisoned = true;
        return Napi::Number::New(nenv, st);
    }, "v3.shutdown"));

    session.Set("close", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) {
        DeferredSlot* slot = new DeferredSlot(args.Env());
        Napi::Promise promise = slot->deferred.Promise();
        BeginV3Close(core, slot, args.Env());
        return promise;
    }, "v3.close"));

    session.Set("closeStatus", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) -> Napi::Value {
        std::lock_guard lock(core->mutex);
        if (!core->closing) return args.Env().Null();
        if (!core->close_done) return args.Env().Undefined();
        return Napi::String::New(args.Env(), V3CloseStatusName(core->close_status));
    }, "v3.closeStatus"));

    session.Set("dispose", Napi::Function::New(env, [core](const Napi::CallbackInfo& args) {
        BeginV3Close(core, nullptr, args.Env());
        return args.Env().Undefined();
    }, "v3.dispose"));

    return session;
}

struct V3HandlerReg {
    std::shared_ptr<V3Core> core;
    V3FrameHandlerSlot* slot;
};

void V3HandlerCleanup(void* data) {
    V3HandlerReg* reg = static_cast<V3HandlerReg*>(data);
    if (reg == nullptr) return;
    if (reg->slot != nullptr) {
        {
            std::lock_guard lock(reg->core->mutex);
            if (reg->core->handler == reg->slot) reg->core->handler = nullptr;
        }
        reg->slot->on_frame.Reset();
        delete reg->slot;
        reg->slot = nullptr;
    }
    delete reg;
}

struct V3OpenTask {
    DeferredSlot* slot = nullptr;
    napi_ref callback_ref = nullptr;
    std::shared_ptr<V3Core> core;
    std::string options_json;
    uat_v3_session* raw = nullptr;
    const char* sid = nullptr;
    int32_t status = UAT_V3_FAILED;

    ~V3OpenTask() {
        if (raw != nullptr) (void)uat_v3_close(raw);
    }
};

void V3OpenCleanupOffThread(V3OpenTask* task) noexcept {
    if (task == nullptr) return;
    if (task->slot != nullptr) {
        task->slot->DisposeOffThread();
        task->slot = nullptr;
    }
    // callback_ref belongs to an environment being torn down; do not touch N-API here.
    delete task;
}

void V3OpenCallJs(napi_env env, napi_value, void*, void* data) {
    V3OpenTask* task = static_cast<V3OpenTask*>(data);
    if (task == nullptr) return;
    if (env == nullptr) {
        V3OpenCleanupOffThread(task);
        return;
    }
    std::unique_ptr<V3OpenTask> owner(task);
    struct RefCleanup {
        napi_env env;
        napi_ref ref;
        ~RefCleanup() { if (env != nullptr && ref != nullptr) (void)napi_delete_reference(env, ref); }
    } refCleanup{env, task->callback_ref};

    DeferredSlot* slot = task->slot;
    task->slot = nullptr;
    SlotCleanup slotCleanup{slot};

    if (task->status != UAT_V3_OK || task->raw == nullptr || task->sid == nullptr) {
        try {
            if (slot != nullptr) {
                slot->deferred.Resolve(MakeV3StatusObject(env, task->status == UAT_V3_INVALID ? "invalid" : "failed"));
            }
        } catch (...) {
        }
        return;
    }

    std::shared_ptr<V3Core> openedCore = task->core;
    V3FrameHandlerSlot* fslot = nullptr;
    V3HandlerReg* reg = nullptr;
    try {
        Napi::HandleScope scope(env);
        std::string sessionId = task->sid;

        napi_value cbValue = nullptr;
        if (task->callback_ref == nullptr ||
            napi_get_reference_value(env, task->callback_ref, &cbValue) != napi_ok || cbValue == nullptr) {
            throw Napi::Error::New(env, "Missing v3 frame callback");
        }

        fslot = new V3FrameHandlerSlot();
        fslot->on_frame.Reset(Napi::Function(env, cbValue), 1);

        {
            std::lock_guard lock(openedCore->mutex);
            openedCore->raw = task->raw;
            task->raw = nullptr;
            openedCore->handler = fslot;
        }

        if (openedCore->queue && !StartV3QueueReader(openedCore, env)) {
            throw Napi::Error::New(env, "Failed to start v3 queue reader");
        }

        Napi::Object session = MakeV3SessionObject(env, openedCore);
        Napi::Object result = Napi::Object::New(env);
        result.Set("status", Napi::String::New(env, "ok"));
        result.Set("sessionId", Napi::String::New(env, sessionId.data(), sessionId.size()));
        result.Set("session", session);

        reg = new V3HandlerReg{openedCore, fslot};
        if (napi_add_env_cleanup_hook(env, V3HandlerCleanup, reg) != napi_ok) {
            V3HandlerCleanup(reg); // deletes both fslot and reg
            reg = nullptr;
            fslot = nullptr;
            throw Napi::Error::New(env, "Failed to register v3 cleanup hook");
        }
        fslot = nullptr; // both are now owned by the env cleanup hook
        reg = nullptr;

        if (slot != nullptr) slot->deferred.Resolve(result);
        return;
    } catch (...) {
        if (reg != nullptr) {
            V3HandlerCleanup(reg); // deletes both fslot and reg
        } else if (fslot != nullptr) {
            {
                std::lock_guard lock(openedCore->mutex);
                if (openedCore->handler == fslot) openedCore->handler = nullptr;
            }
            try { fslot->on_frame.Reset(); } catch (...) {}
            delete fslot;
        }
        BeginV3Close(openedCore, nullptr, env);
        try {
            if (slot != nullptr) slot->deferred.Resolve(MakeV3StatusObject(env, "failed"));
        } catch (...) {
        }
    }
}

napi_threadsafe_function MakeV3OpenTsfn(napi_env env) {
    Napi::Function noop = Napi::Function::New(env, [](const Napi::CallbackInfo& info) {
        return info.Env().Undefined();
    }, "uat.v3.open.noop");
    napi_threadsafe_function tsfn = nullptr;
    napi_status status = napi_create_threadsafe_function(
        env, noop, Napi::Object::New(env), Napi::String::New(env, "uat.v3.open"),
        0, 1, nullptr, nullptr, nullptr, V3OpenCallJs, &tsfn);
    if (status != napi_ok || tsfn == nullptr) throw Napi::Error::New(env, "Failed to create v3 open dispatcher");
    return tsfn;
}

void V3HandoffOpen(napi_threadsafe_function& tsfn, V3OpenTask*& task) noexcept {
    napi_threadsafe_function t = tsfn;
    tsfn = nullptr;
    V3OpenTask* p = task;
    task = nullptr;

    napi_status st = napi_generic_failure;
    if (t != nullptr && p != nullptr) {
        st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        if (st != napi_ok && st != napi_closing) {
            st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        }
    }
    if (st != napi_closing && t != nullptr) napi_release_threadsafe_function(t, napi_tsfn_release);
    if (st != napi_ok) V3OpenCleanupOffThread(p);
}

Napi::Value OpenV3Session(const Napi::CallbackInfo& args) {
    napi_env env = args.Env();
    if (args.Length() < 2 || !args[0].IsString() || !args[1].IsFunction()) {
        throw Napi::TypeError::New(env, "Expected options JSON string and frame callback");
    }

    std::string optionsJson = args[0].As<Napi::String>().Utf8Value();
    if (optionsJson.empty() || optionsJson.size() > V3_MAX_JSON_BYTES ||
        optionsJson.find('\0') != std::string::npos) {
        Napi::Promise::Deferred deferred = Napi::Promise::Deferred::New(env);
        deferred.Resolve(MakeV3StatusObject(env, "invalid"));
        return deferred.Promise();
    }

    Napi::Promise promise;
    std::unique_ptr<V3OpenTask> task;
    try {
        task = std::make_unique<V3OpenTask>();
        task->options_json = std::move(optionsJson);
        task->core = std::make_shared<V3Core>();
        task->core->queue = args.Length() >= 3 && args[2].IsBoolean() && args[2].As<Napi::Boolean>().Value();
        task->slot = new DeferredSlot(env);
        promise = task->slot->deferred.Promise();
        if (napi_create_reference(env, args[1], 1, &task->callback_ref) != napi_ok || task->callback_ref == nullptr) {
            task->callback_ref = nullptr;
            throw Napi::Error::New(env, "Failed to reference v3 frame callback");
        }

        napi_threadsafe_function tsfn = MakeV3OpenTsfn(env);
        V3OpenTask* rawTask = task.get();
        try {
            std::thread([rawTask, tsfn]() mutable {
                NameCurrentThread("uat-v3-open");
                try {
                    uat_v3_session* raw = nullptr;
                    const char* sid = nullptr;
                    int32_t st = uat_v3_open(rawTask->options_json.c_str(), &raw, &sid);
                    if (st == UAT_V3_OK && raw != nullptr && sid != nullptr) {
                        rawTask->raw = raw;
                        rawTask->sid = sid;
                        rawTask->status = UAT_V3_OK;
                    } else {
                        if (raw != nullptr) (void)uat_v3_close(raw);
                        rawTask->raw = nullptr;
                        rawTask->status = (st == UAT_V3_INVALID) ? UAT_V3_INVALID : UAT_V3_FAILED;
                    }
                } catch (...) {
                    rawTask->status = UAT_V3_FAILED;
                }
                V3HandoffOpen(tsfn, rawTask);
            }).detach();
        } catch (...) {
            napi_release_threadsafe_function(tsfn, napi_tsfn_release);
            throw;
        }
        task.release(); // owned by thread until handoff to V3OpenCallJs / off-thread cleanup
        return promise;
    } catch (...) {
        if (task != nullptr) {
            if (task->callback_ref != nullptr) {
                (void)napi_delete_reference(env, task->callback_ref);
                task->callback_ref = nullptr;
            }
            if (task->slot != nullptr) {
                DeferredSlot* s = task->slot;
                task->slot = nullptr;
                SlotCleanup cleanup{s};
                try { s->deferred.Resolve(MakeV3StatusObject(env, "failed")); } catch (...) {}
                return promise;
            }
        }
        throw Napi::Error::New(env, "Failed to allocate v3 session open state");
    }
}

// Offline session management (uat_v3_manage). Resolved dynamically so the addon loads
// cleanly against native libraries built before the symbol was exported. All C calls
// run on dedicated detached threads, never on the main JS thread or libuv pool.

using UatV3ManageFn = int32_t (*)(const char*, uint8_t**, size_t*);

UatV3ManageFn ResolveUatV3Manage() noexcept {
#if defined(_WIN32)
    HMODULE mod = GetModuleHandleA("uat_ffi.dll");
    if (mod == nullptr) return nullptr;
    return reinterpret_cast<UatV3ManageFn>(GetProcAddress(mod, "uat_v3_manage"));
#else
    if (void* sym = dlsym(RTLD_DEFAULT, "uat_v3_manage")) {
        return reinterpret_cast<UatV3ManageFn>(sym);
    }
#if defined(__APPLE__)
    const char* soname = "libuat_ffi.dylib";
#else
    const char* soname = "libuat_ffi.so";
#endif
    void* handle = dlopen(soname, RTLD_NOW | RTLD_NOLOAD);
    if (handle == nullptr) return nullptr;
    void* sym = dlsym(handle, "uat_v3_manage");
    dlclose(handle);
    return reinterpret_cast<UatV3ManageFn>(sym);
#endif
}

struct V3ManageTask {
    DeferredSlot* slot = nullptr;
    std::string request_json;
    std::string response_json;
    int32_t status = UAT_V3_FAILED;

    ~V3ManageTask() = default;
};

void V3ManageCleanupOffThread(V3ManageTask* task) noexcept {
    if (task == nullptr) return;
    try {
        if (task->slot != nullptr) task->slot->DisposeOffThread();
        delete task;
    } catch (...) {
    }
}

const char* V3ManageStatusName(int32_t status) noexcept {
    switch (status) {
        case UAT_V3_OK: return "ok";
        case UAT_V3_INVALID: return "invalid";
        case UAT_V3_FAILED: return "failed";
        case UAT_V3_CANCELLED: return "cancelled";
        case UAT_V3_BUSY: return "busy";
        case UAT_V3_UNKNOWN: return "unknown";
        case -1: return "unavailable";
        default: return "failed";
    }
}

void V3ManageCallJs(napi_env env, napi_value, void*, void* data) {
    V3ManageTask* task = static_cast<V3ManageTask*>(data);
    if (task == nullptr) return;
    if (env == nullptr) {
        V3ManageCleanupOffThread(task);
        return;
    }
    std::unique_ptr<V3ManageTask> owner(task);
    DeferredSlot* slot = task->slot;
    task->slot = nullptr;
    SlotCleanup slotCleanup{slot};
    try {
        Napi::HandleScope scope(env);
        Napi::Object obj = Napi::Object::New(env);
        obj.Set("status", Napi::String::New(env, V3ManageStatusName(task->status)));
        obj.Set("code", Napi::Number::New(env, static_cast<double>(task->status)));
        if (task->status == UAT_V3_OK) {
            obj.Set("data", Napi::String::New(env, task->response_json.data(), task->response_json.size()));
        }
        if (slot != nullptr) {
            try { slot->deferred.Resolve(obj); } catch (...) {}
        }
    } catch (...) {
    }
}

napi_threadsafe_function MakeV3ManageTsfn(napi_env env) {
    Napi::Function noop = Napi::Function::New(env, [](const Napi::CallbackInfo& info) {
        return info.Env().Undefined();
    }, "uat.v3.manage.noop");
    napi_threadsafe_function tsfn = nullptr;
    napi_status status = napi_create_threadsafe_function(
        env, noop, Napi::Object::New(env), Napi::String::New(env, "uat.v3.manage"),
        0, 1, nullptr, nullptr, nullptr, V3ManageCallJs, &tsfn);
    if (status != napi_ok || tsfn == nullptr) throw Napi::Error::New(env, "Failed to create v3 manage dispatcher");
    return tsfn;
}

void V3HandoffManage(napi_threadsafe_function& tsfn, V3ManageTask*& task) noexcept {
    napi_threadsafe_function t = tsfn;
    tsfn = nullptr;
    V3ManageTask* p = task;
    task = nullptr;

    napi_status st = napi_generic_failure;
    if (t != nullptr && p != nullptr) {
        st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        if (st != napi_ok && st != napi_closing) {
            st = napi_call_threadsafe_function(t, p, napi_tsfn_blocking);
        }
    }
    if (st != napi_closing && t != nullptr) napi_release_threadsafe_function(t, napi_tsfn_release);
    if (st != napi_ok) V3ManageCleanupOffThread(p);
}

Napi::Value ManageOfflineSessions(const Napi::CallbackInfo& args) {
    napi_env env = args.Env();
    if (args.Length() < 1 || !args[0].IsString()) {
        throw Napi::TypeError::New(env, "Expected manage request JSON string");
    }
    std::string requestJson = args[0].As<Napi::String>().Utf8Value();
    if (requestJson.empty() || requestJson.size() > V3_MAX_JSON_BYTES || requestJson.find('\0') != std::string::npos) {
        Napi::Promise::Deferred d = Napi::Promise::Deferred::New(env);
        Napi::Object out = Napi::Object::New(env);
        out.Set("status", Napi::String::New(env, "invalid"));
        out.Set("code", Napi::Number::New(env, UAT_V3_INVALID));
        d.Resolve(out);
        return d.Promise();
    }

    std::unique_ptr<V3ManageTask> task;
    napi_threadsafe_function tsfn = nullptr;
    Napi::Promise promise;
    try {
        task.reset(new V3ManageTask());
        task->request_json = std::move(requestJson);
        task->slot = new DeferredSlot(env);
        promise = task->slot->deferred.Promise();
        tsfn = MakeV3ManageTsfn(env);
        V3ManageTask* rawTask = task.get();
        std::thread([rawTask, tsfn]() mutable {
            NameCurrentThread("uat-v3-manage");
            try {
                static UatV3ManageFn fn = ResolveUatV3Manage();
                if (fn == nullptr) {
                    rawTask->status = -1;
                } else {
                    uint8_t* bytes = nullptr;
                    size_t len = 0;
                    int32_t rc = fn(rawTask->request_json.c_str(), &bytes, &len);
                    V3BytesGuard guard{bytes, len};
                    rawTask->status = rc;
                    if (rc == UAT_V3_OK) {
                        if (bytes != nullptr && len > 0) {
                            rawTask->response_json.assign(reinterpret_cast<const char*>(bytes), len);
                        } else {
                            rawTask->response_json.clear();
                        }
                    }
                }
            } catch (...) {
                rawTask->status = UAT_V3_FAILED;
            }
            V3HandoffManage(tsfn, rawTask);
        }).detach();
        task.release();
        tsfn = nullptr;
        return promise;
    } catch (...) {
        if (tsfn != nullptr) napi_release_threadsafe_function(tsfn, napi_tsfn_release);
        if (task != nullptr && task->slot != nullptr) {
            DeferredSlot* s = task->slot;
            task->slot = nullptr;
            SlotCleanup cleanup{s};
        }
        throw Napi::Error::New(env, "Failed to allocate v3 manage state");
    }
}

Napi::Object Init(Napi::Env env, Napi::Object exports) {
    exports.Set("start", Napi::Function::New(env, [](const Napi::CallbackInfo& args) {
        auto worker = std::make_unique<Turn>(args);
        auto handle = worker->Handle();
        worker->Queue();
        worker.release(); // AsyncWorker destroys itself after completion.
        return handle;
    }));
    exports.Set("openSession", Napi::Function::New(env, OpenSession, "openSession"));
    exports.Set("openAgentSession", Napi::Function::New(env, OpenV3Session, "openAgentSession"));
    exports.Set("manageOffline", Napi::Function::New(env, ManageOfflineSessions, "manageOffline"));
    return exports;
}
} // namespace

NODE_API_MODULE(uat, Init)
