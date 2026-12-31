#include <napi.h>
#include <uat.h>
#include <condition_variable>
#include <cstdint>
#include <functional>
#include <memory>
#include <mutex>
#ifdef __linux__
#include <pthread.h>
#endif
#include <string>
#include <thread>
#include <vector>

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

Napi::Object Init(Napi::Env env, Napi::Object exports) {
    exports.Set("start", Napi::Function::New(env, [](const Napi::CallbackInfo& args) {
        auto worker = std::make_unique<Turn>(args);
        auto handle = worker->Handle();
        worker->Queue();
        worker.release(); // AsyncWorker destroys itself after completion.
        return handle;
    }));
    exports.Set("openSession", Napi::Function::New(env, OpenSession, "openSession"));
    return exports;
}
} // namespace

NODE_API_MODULE(uat, Init)
