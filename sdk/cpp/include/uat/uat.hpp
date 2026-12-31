#ifndef UAT_CPP_UAT_HPP
#define UAT_CPP_UAT_HPP

#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <utility>

#include <uat.h>

namespace uat {

enum class status : std::int32_t {
    ok = UAT_V1_OK,
    invalid = UAT_V1_INVALID,
    failed = UAT_V1_FAILED,
    cancelled = UAT_V1_CANCELLED,
    busy = UAT_V2_BUSY,
    unknown = UAT_V2_UNKNOWN,
};

enum class tool : std::uint32_t {
    none = UAT_V1_NONE,
    read = UAT_V1_READ,
};

struct options {
    std::string model;
    std::string endpoint;
    std::string key;
    std::string cwd;
    std::string data;
    std::string prompt;
    tool tools = tool::none;
};

struct session_options {
    std::string model;
    std::string endpoint;
    std::string key;
    std::string cwd;
    std::string data;
    std::optional<std::string> resume;
    tool tools = tool::none;
};

class turn;
struct start_result;
class session;
struct open_result;

struct wait_result {
    status code = status::failed;
    std::string text;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

struct submit_result {
    status code = status::failed;
    std::uint64_t id = 0;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

namespace detail {

inline status to_status(std::int32_t code) noexcept {
    switch (code) {
    case UAT_V1_OK:
        return status::ok;
    case UAT_V1_INVALID:
        return status::invalid;
    case UAT_V1_FAILED:
        return status::failed;
    case UAT_V1_CANCELLED:
        return status::cancelled;
    case UAT_V2_BUSY:
        return status::busy;
    case UAT_V2_UNKNOWN:
        return status::unknown;
    default:
        return status::failed;
    }
}

inline bool has_embedded_nul(const std::string& value) noexcept {
    return value.find('\0') != std::string::npos;
}

}  // namespace detail

class turn {
public:
    turn(const turn&) = delete;
    turn& operator=(const turn&) = delete;

    turn(turn&& other) noexcept : handle_(other.handle_) {
        other.handle_ = nullptr;
    }

    turn& operator=(turn&& other) noexcept {
        if (this != &other) {
            if (handle_ != nullptr) {
                (void)close();
            }
            handle_ = other.handle_;
            other.handle_ = nullptr;
        }
        return *this;
    }

    ~turn() {
        if (handle_ != nullptr) {
            (void)close();
        }
    }

    static start_result start(const options& opts) noexcept;

    bool valid() const noexcept { return handle_ != nullptr; }

    status cancel() noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        return detail::to_status(uat_v1_cancel(handle_));
    }

    wait_result wait() {
        wait_result result;
        if (handle_ == nullptr) {
            result.code = status::invalid;
            return result;
        }
        const std::uint8_t* bytes = nullptr;
        std::size_t len = 0;
        result.code = detail::to_status(uat_v1_wait(handle_, &bytes, &len));
        if (result.code != status::ok) {
            return result;
        }
        if (len != 0) {
            if (bytes == nullptr) {
                result.code = status::failed;
                return result;
            }
            result.text.assign(reinterpret_cast<const char*>(bytes), len);
        }
        return result;
    }

    status close() noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        uat_v1_turn* handle = handle_;
        handle_ = nullptr;
        return detail::to_status(uat_v1_close(handle));
    }

private:
    explicit turn(uat_v1_turn* handle) noexcept : handle_(handle) {}

    uat_v1_turn* handle_ = nullptr;
};

struct start_result {
    status code = status::failed;
    std::optional<turn> handle;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

class session {
public:
    session(const session&) = delete;
    session& operator=(const session&) = delete;

    session(session&& other) noexcept : handle_(other.handle_), id_(std::move(other.id_)) {
        other.handle_ = nullptr;
        other.id_.clear();
    }

    session& operator=(session&& other) noexcept {
        if (this != &other) {
            if (handle_ != nullptr) {
                (void)close();
            }
            handle_ = other.handle_;
            id_ = std::move(other.id_);
            other.handle_ = nullptr;
            other.id_.clear();
        }
        return *this;
    }

    ~session() {
        if (handle_ != nullptr) {
            (void)close();
        }
    }

    static open_result open(const session_options& opts) noexcept;

    bool valid() const noexcept { return handle_ != nullptr; }
    const std::string& id() const noexcept { return id_; }

    submit_result submit(const std::string& prompt) noexcept {
        submit_result result;
        if (handle_ == nullptr || detail::has_embedded_nul(prompt)) {
            result.code = status::invalid;
            return result;
        }
        std::uint64_t id = 0;
        result.code = detail::to_status(uat_v2_submit(handle_, prompt.c_str(), &id));
        if (result.code == status::ok) {
            result.id = id;
        }
        return result;
    }

    status cancel(std::uint64_t id) noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        return detail::to_status(uat_v2_cancel(handle_, id));
    }

    wait_result wait(std::uint64_t id) {
        wait_result result;
        if (handle_ == nullptr) {
            result.code = status::invalid;
            return result;
        }
        std::uint8_t* bytes = nullptr;
        std::size_t len = 0;
        result.code = detail::to_status(uat_v2_wait(handle_, id, &bytes, &len));
        if (result.code != status::ok) {
            return result;
        }
        struct releaser {
            std::uint8_t* bytes;
            std::size_t len;
            ~releaser() {
                if (bytes != nullptr) {
                    uat_v2_free(bytes, len);
                }
            }
        } release{bytes, len};
        if (len != 0) {
            if (bytes == nullptr) {
                result.code = status::failed;
                return result;
            }
            result.text.assign(reinterpret_cast<const char*>(bytes), len);
        }
        return result;
    }

    status close() noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        uat_v2_session* handle = handle_;
        handle_ = nullptr;
        return detail::to_status(uat_v2_close(handle));
    }

private:
    session(uat_v2_session* handle, std::string id) noexcept
        : handle_(handle), id_(std::move(id)) {}

    uat_v2_session* handle_ = nullptr;
    std::string id_;
};

struct open_result {
    status code = status::failed;
    std::optional<session> handle;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

inline start_result turn::start(const options& opts) noexcept {
    start_result result;
    if (detail::has_embedded_nul(opts.model) || detail::has_embedded_nul(opts.endpoint) ||
        detail::has_embedded_nul(opts.key) || detail::has_embedded_nul(opts.cwd) ||
        detail::has_embedded_nul(opts.data) || detail::has_embedded_nul(opts.prompt)) {
        result.code = status::invalid;
        return result;
    }

    uat_v1_options raw{};
    raw.model = opts.model.c_str();
    raw.endpoint = opts.endpoint.c_str();
    raw.key = opts.key.c_str();
    raw.cwd = opts.cwd.c_str();
    raw.data = opts.data.c_str();
    raw.prompt = opts.prompt.c_str();
    raw.tools = static_cast<std::uint32_t>(opts.tools);

    uat_v1_turn* handle = nullptr;
    result.code = detail::to_status(uat_v1_start(&raw, &handle));
    if (result.code == status::ok && handle != nullptr) {
        result.handle.emplace(turn(handle));
    } else if (result.code == status::ok) {
        result.code = status::failed;
    }
    return result;
}

inline open_result session::open(const session_options& opts) noexcept {
    open_result result;
    if (detail::has_embedded_nul(opts.model) || detail::has_embedded_nul(opts.endpoint) ||
        detail::has_embedded_nul(opts.key) || detail::has_embedded_nul(opts.cwd) ||
        detail::has_embedded_nul(opts.data) ||
        (opts.resume.has_value() && detail::has_embedded_nul(*opts.resume))) {
        result.code = status::invalid;
        return result;
    }

    uat_v2_options raw{};
    raw.model = opts.model.c_str();
    raw.endpoint = opts.endpoint.c_str();
    raw.key = opts.key.c_str();
    raw.cwd = opts.cwd.c_str();
    raw.data = opts.data.c_str();
    raw.resume = opts.resume.has_value() ? opts.resume->c_str() : nullptr;
    raw.tools = static_cast<std::uint32_t>(opts.tools);

    uat_v2_session* handle = nullptr;
    const char* id = nullptr;
    result.code = detail::to_status(uat_v2_open(&raw, &handle, &id));
    if (result.code != status::ok || handle == nullptr || id == nullptr) {
        if (handle != nullptr) {
            (void)uat_v2_close(handle);
        }
        result.code = result.code == status::ok ? status::failed : result.code;
        return result;
    }
    try {
        session created(handle, std::string(id));
        handle = nullptr;
        result.handle.emplace(std::move(created));
    } catch (...) {
        if (handle != nullptr) {
            (void)uat_v2_close(handle);
        }
        result.code = status::failed;
    }
    return result;
}

static_assert(static_cast<std::int32_t>(status::ok) == UAT_V1_OK);
static_assert(static_cast<std::int32_t>(status::invalid) == UAT_V1_INVALID);
static_assert(static_cast<std::int32_t>(status::failed) == UAT_V1_FAILED);
static_assert(static_cast<std::int32_t>(status::cancelled) == UAT_V1_CANCELLED);
static_assert(static_cast<std::int32_t>(status::busy) == UAT_V2_BUSY);
static_assert(static_cast<std::int32_t>(status::unknown) == UAT_V2_UNKNOWN);
static_assert(static_cast<std::uint32_t>(tool::none) == UAT_V1_NONE);
static_assert(static_cast<std::uint32_t>(tool::read) == UAT_V1_READ);
static_assert(static_cast<std::int32_t>(status::ok) == UAT_V2_OK);
static_assert(static_cast<std::int32_t>(status::invalid) == UAT_V2_INVALID);
static_assert(static_cast<std::int32_t>(status::failed) == UAT_V2_FAILED);
static_assert(static_cast<std::int32_t>(status::cancelled) == UAT_V2_CANCELLED);
static_assert(static_cast<std::uint32_t>(tool::none) == UAT_V2_NONE);
static_assert(static_cast<std::uint32_t>(tool::read) == UAT_V2_READ);

}  // namespace uat

#endif
