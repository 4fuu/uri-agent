#ifndef UAT_CPP_UAT_HPP
#define UAT_CPP_UAT_HPP

#include <algorithm>
#include <array>
#include <atomic>
#include <charconv>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <functional>
#include <iomanip>
#include <locale>
#include <optional>
#include <sstream>
#include <string>
#include <system_error>
#include <utility>
#include <vector>

#include <uat.h>

namespace uat {

enum class status : std::int32_t {
    ok = UAT_V1_OK,
    invalid = UAT_V1_INVALID,
    failed = UAT_V1_FAILED,
    cancelled = UAT_V1_CANCELLED,
    busy = UAT_V2_BUSY,
    unknown = UAT_V2_UNKNOWN,
    invalid_output = UAT_V3_INVALID_OUTPUT,
    invalid_schema = UAT_V3_INVALID_SCHEMA,
    budget_exceeded = UAT_V3_BUDGET_EXCEEDED,
    hook_denied = UAT_V3_HOOK_DENIED,
    hook_timeout = UAT_V3_HOOK_TIMEOUT,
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
    case UAT_V3_INVALID_OUTPUT:
        return status::invalid_output;
    case UAT_V3_INVALID_SCHEMA:
        return status::invalid_schema;
    case UAT_V3_BUDGET_EXCEEDED:
        return status::budget_exceeded;
    case UAT_V3_HOOK_DENIED:
        return status::hook_denied;
    case UAT_V3_HOOK_TIMEOUT:
        return status::hook_timeout;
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

enum class v3_frame_kind : std::uint32_t {
    final = UAT_V3_FINAL,
    update = UAT_V3_UPDATE,
    approval = UAT_V3_APPROVAL,
    callback = UAT_V3_CALLBACK,
    hook = UAT_V3_HOOK,
    accepted = UAT_V3_ACCEPTED,
    result = UAT_V3_RESULT,
    closed = UAT_V3_CLOSED,
};

enum class v3_decision : std::uint32_t {
    deny = 0,
    permit = 1,
};

enum class v3_thinking {
    off,
    minimal,
    low,
    medium,
    high,
    xhigh,
    max,
};

inline const char* v3_thinking_name(v3_thinking level) noexcept {
    switch (level) {
    case v3_thinking::off:
        return "off";
    case v3_thinking::minimal:
        return "minimal";
    case v3_thinking::low:
        return "low";
    case v3_thinking::medium:
        return "medium";
    case v3_thinking::high:
        return "high";
    case v3_thinking::xhigh:
        return "xhigh";
    case v3_thinking::max:
        return "max";
    }
    return "off";
}

struct v3_hooks {
    bool before_input = false;
    bool before_model = false;
    std::uint64_t timeout_ms = 30000;
};

struct v3_system_prompt {
    enum class prompt_mode { inherit, append, replace };
    prompt_mode mode = prompt_mode::inherit;
    std::string content;
};

struct v3_custom_tool {
    std::string name;
    std::string description;
    std::string parameters_json;
};

struct v3_options {
    std::string model;
    std::string endpoint;
    std::string key;
    std::string cwd;
    std::string data;
    std::optional<std::string> resume;
    std::vector<std::string> tools;
    std::vector<v3_custom_tool> custom_tools;
    v3_system_prompt system_prompt;
    std::optional<std::string> api;
    std::optional<std::string> provider;
    std::optional<v3_thinking> thinking;
    std::optional<std::uint64_t> context_window;
    std::optional<std::uint64_t> max_output_tokens;
    std::vector<std::pair<std::string, std::string>> headers;
    bool image_input = false;
    std::optional<v3_hooks> hooks;
    bool queue = false;
    bool reconcile_only = false;
};

struct v3_content_block {
    enum class block_type { text, image };
    block_type type = block_type::text;
    std::string text;
    std::string mime_type;
    std::string data;

    static v3_content_block text_block(std::string value) {
        v3_content_block block;
        block.type = block_type::text;
        block.text = std::move(value);
        return block;
    }

    static v3_content_block image_block(std::string mime, std::string base64) {
        v3_content_block block;
        block.type = block_type::image;
        block.mime_type = std::move(mime);
        block.data = std::move(base64);
        return block;
    }
};

struct v3_budget {
    enum class pricing_mode { automatic, unknown, rates };
    std::optional<std::uint64_t> max_model_calls;
    std::optional<std::uint64_t> max_tokens;
    std::optional<double> max_cost_usd;
    pricing_mode pricing = pricing_mode::automatic;
    double input_rate = 0.0;
    double output_rate = 0.0;
    double cache_read_rate = 0.0;
    double cache_write_rate = 0.0;
};

struct v3_input {
    std::vector<v3_content_block> content;
    std::optional<std::string> output_schema_json;
    std::optional<v3_budget> budget;
    std::optional<std::string> mode;
};

struct v3_tool_image {
    std::string mime_type;
    std::string data;
};

struct v3_tool_result {
    bool ok = true;
    std::string content;
    std::string message;
    std::vector<v3_tool_image> images;

    static v3_tool_result success(std::string value, std::vector<v3_tool_image> result_images = {}) {
        v3_tool_result result;
        result.ok = true;
        result.content = std::move(value);
        result.images = std::move(result_images);
        return result;
    }

    static v3_tool_result failure(std::string error) {
        v3_tool_result result;
        result.ok = false;
        result.message = std::move(error);
        return result;
    }
};

struct v3_frame {
    std::uint64_t input_id = 0;
    std::uint64_t op_id = 0;
    v3_frame_kind kind = v3_frame_kind::final;
    status frame_status = status::ok;
    std::array<std::uint8_t, 32> token{};
    std::string payload;
};

struct v3_next_result {
    status code = status::failed;
    v3_frame frame;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

struct v3_submit_result {
    status code = status::failed;
    std::uint64_t op_id = 0;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

struct v3_command_result {
    status code = status::failed;
    std::uint64_t op_id = 0;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

class v3_session;
struct v3_open_result;

namespace detail {

inline std::string decimal_id(std::uint64_t value) {
    char buffer[24];
    const auto converted = std::to_chars(buffer, buffer + sizeof(buffer), value);
    return std::string(buffer, converted.ptr);
}

inline bool is_complete_json_object(const std::string& value) {
    const auto is_space = [](unsigned char character) {
        return character == ' ' || character == '\t' || character == '\n' || character == '\r';
    };
    const auto is_hex = [](unsigned char character) {
        return (character >= '0' && character <= '9') ||
               (character >= 'a' && character <= 'f') ||
               (character >= 'A' && character <= 'F');
    };
    std::size_t index = 0;
    while (index < value.size() && is_space(static_cast<unsigned char>(value[index]))) {
        ++index;
    }
    if (index == value.size() || value[index] != '{') {
        return false;
    }
    std::size_t braces = 0;
    std::size_t brackets = 0;
    bool in_string = false;
    while (index < value.size()) {
        const unsigned char character = static_cast<unsigned char>(value[index]);
        if (in_string) {
            if (character == '\\') {
                if (++index >= value.size()) {
                    return false;
                }
                const unsigned char escaped = static_cast<unsigned char>(value[index]);
                if (escaped == 'u') {
                    if (value.size() - index < 5) {
                        return false;
                    }
                    for (std::size_t offset = 1; offset <= 4; ++offset) {
                        if (!is_hex(static_cast<unsigned char>(value[index + offset]))) {
                            return false;
                        }
                    }
                    index += 4;
                } else if (escaped != '"' && escaped != '\\' && escaped != '/' &&
                           escaped != 'b' && escaped != 'f' && escaped != 'n' &&
                           escaped != 'r' && escaped != 't') {
                    return false;
                }
            } else if (character == '"') {
                in_string = false;
            } else if (character < 0x20) {
                return false;
            }
            ++index;
            continue;
        }
        if (character == '"') {
            in_string = true;
        } else if (character == '{') {
            ++braces;
        } else if (character == '}') {
            if (braces == 0) {
                return false;
            }
            --braces;
            ++index;
            if (braces == 0 && brackets == 0) {
                while (index < value.size() &&
                       is_space(static_cast<unsigned char>(value[index]))) {
                    ++index;
                }
                return index == value.size();
            }
            continue;
        } else if (character == '[') {
            ++brackets;
        } else if (character == ']') {
            if (brackets == 0) {
                return false;
            }
            --brackets;
        }
        ++index;
    }
    return false;
}

inline void append_json_string(std::string& out, const std::string& value) {
    static const char digits[] = "0123456789abcdef";
    out.push_back('"');
    for (unsigned char character : value) {
        switch (character) {
        case '"':
            out += "\\\"";
            break;
        case '\\':
            out += "\\\\";
            break;
        case '\b':
            out += "\\b";
            break;
        case '\f':
            out += "\\f";
            break;
        case '\n':
            out += "\\n";
            break;
        case '\r':
            out += "\\r";
            break;
        case '\t':
            out += "\\t";
            break;
        default:
            if (character < 0x20) {
                out += "\\u00";
                out.push_back(digits[character >> 4]);
                out.push_back(digits[character & 0x0f]);
            } else {
                out.push_back(static_cast<char>(character));
            }
            break;
        }
    }
    out.push_back('"');
}

inline bool append_json_number(std::string& out, double value) {
    if (!std::isfinite(value) || value < 0.0) {
        return false;
    }
    std::ostringstream stream;
    stream.imbue(std::locale::classic());
    stream << std::setprecision(17) << value;
    out += stream.str();
    return true;
}

inline bool build_v3_budget_json(const v3_budget& budget, std::string& out) {
    out.push_back('{');
    bool first = true;
    auto separate = [&out, &first]() {
        if (!first) {
            out.push_back(',');
        }
        first = false;
    };
    if (budget.max_model_calls.has_value()) {
        separate();
        out += "\"max_model_calls\":";
        out += std::to_string(*budget.max_model_calls);
    }
    if (budget.max_tokens.has_value()) {
        separate();
        out += "\"max_tokens\":";
        out += std::to_string(*budget.max_tokens);
    }
    if (budget.max_cost_usd.has_value()) {
        separate();
        out += "\"max_cost_usd\":";
        if (!append_json_number(out, *budget.max_cost_usd)) {
            return false;
        }
    }
    separate();
    if (budget.pricing == v3_budget::pricing_mode::automatic) {
        out += "\"pricing\":\"auto\"";
    } else if (budget.pricing == v3_budget::pricing_mode::unknown) {
        out += "\"pricing\":\"unknown\"";
    } else {
        out += "\"pricing\":{\"input\":";
        if (!append_json_number(out, budget.input_rate)) {
            return false;
        }
        out += ",\"output\":";
        if (!append_json_number(out, budget.output_rate)) {
            return false;
        }
        out += ",\"cache_read\":";
        if (!append_json_number(out, budget.cache_read_rate)) {
            return false;
        }
        out += ",\"cache_write\":";
        if (!append_json_number(out, budget.cache_write_rate)) {
            return false;
        }
        out.push_back('}');
    }
    out.push_back('}');
    return true;
}

inline bool build_v3_options_json(const v3_options& opts, std::string& out) {
    if (has_embedded_nul(opts.model) || has_embedded_nul(opts.endpoint) ||
        has_embedded_nul(opts.key) || has_embedded_nul(opts.cwd) || has_embedded_nul(opts.data) ||
        (opts.resume.has_value() && has_embedded_nul(*opts.resume)) ||
        (opts.api.has_value() && has_embedded_nul(*opts.api)) ||
        (opts.provider.has_value() && has_embedded_nul(*opts.provider))) {
        return false;
    }
    for (const auto& name : opts.tools) {
        if (has_embedded_nul(name)) {
            return false;
        }
    }
    for (const auto& custom : opts.custom_tools) {
        if (has_embedded_nul(custom.name) || has_embedded_nul(custom.description) ||
            has_embedded_nul(custom.parameters_json) ||
            !is_complete_json_object(custom.parameters_json)) {
            return false;
        }
    }
    if (opts.system_prompt.mode != v3_system_prompt::prompt_mode::inherit &&
        has_embedded_nul(opts.system_prompt.content)) {
        return false;
    }
    for (const auto& header : opts.headers) {
        if (has_embedded_nul(header.first) || has_embedded_nul(header.second)) {
            return false;
        }
    }
    if (opts.hooks.has_value() &&
        (opts.hooks->timeout_ms == 0 || opts.hooks->timeout_ms > 600000)) {
        return false;
    }

    out.clear();
    out += "{\"model\":";
    append_json_string(out, opts.model);
    out += ",\"endpoint\":";
    append_json_string(out, opts.endpoint);
    out += ",\"key\":";
    append_json_string(out, opts.key);
    out += ",\"cwd\":";
    append_json_string(out, opts.cwd);
    out += ",\"data\":";
    append_json_string(out, opts.data);
    if (opts.resume.has_value()) {
        out += ",\"resume\":";
        append_json_string(out, *opts.resume);
    }
    out += ",\"tools\":[";
    for (std::size_t index = 0; index < opts.tools.size(); ++index) {
        if (index != 0) {
            out.push_back(',');
        }
        append_json_string(out, opts.tools[index]);
    }
    out.push_back(']');
    if (!opts.custom_tools.empty()) {
        out += ",\"custom_tools\":[";
        for (std::size_t index = 0; index < opts.custom_tools.size(); ++index) {
            if (index != 0) {
                out.push_back(',');
            }
            const auto& custom = opts.custom_tools[index];
            out += "{\"name\":";
            append_json_string(out, custom.name);
            out += ",\"description\":";
            append_json_string(out, custom.description);
            out += ",\"parameters\":";
            out += custom.parameters_json;
            out.push_back('}');
        }
        out.push_back(']');
    }
    out += ",\"system_prompt\":{\"mode\":";
    switch (opts.system_prompt.mode) {
    case v3_system_prompt::prompt_mode::inherit:
        out += "\"inherit\"";
        break;
    case v3_system_prompt::prompt_mode::append:
        out += "\"append\",\"content\":";
        append_json_string(out, opts.system_prompt.content);
        break;
    case v3_system_prompt::prompt_mode::replace:
        out += "\"replace\",\"content\":";
        append_json_string(out, opts.system_prompt.content);
        break;
    }
    out.push_back('}');
    if (opts.api.has_value()) {
        out += ",\"api\":";
        append_json_string(out, *opts.api);
    }
    if (opts.provider.has_value()) {
        out += ",\"provider\":";
        append_json_string(out, *opts.provider);
    }
    if (opts.thinking.has_value()) {
        out += ",\"thinking\":";
        append_json_string(out, v3_thinking_name(*opts.thinking));
    }
    if (opts.context_window.has_value()) {
        out += ",\"context_window\":";
        out += std::to_string(*opts.context_window);
    }
    if (opts.max_output_tokens.has_value()) {
        out += ",\"max_output_tokens\":";
        out += std::to_string(*opts.max_output_tokens);
    }
    if (!opts.headers.empty()) {
        out += ",\"headers\":{";
        for (std::size_t index = 0; index < opts.headers.size(); ++index) {
            if (index != 0) {
                out.push_back(',');
            }
            append_json_string(out, opts.headers[index].first);
            out.push_back(':');
            append_json_string(out, opts.headers[index].second);
        }
        out.push_back('}');
    }
    out += ",\"image_input\":";
    out += opts.image_input ? "true" : "false";
    if (opts.hooks.has_value()) {
        out += ",\"hooks\":{\"before_input\":";
        out += opts.hooks->before_input ? "true" : "false";
        out += ",\"before_model\":";
        out += opts.hooks->before_model ? "true" : "false";
        out += ",\"timeout_ms\":";
        out += std::to_string(opts.hooks->timeout_ms);
        out.push_back('}');
    }
    if (opts.queue) {
        out += ",\"queue\":true";
    }
    if (opts.reconcile_only) {
        out += ",\"reconcile_only\":true";
    }
    out.push_back('}');
    return true;
}

inline bool build_v3_input_json(const v3_input& input, std::string& out) {
    for (const auto& block : input.content) {
        if (has_embedded_nul(block.text) || has_embedded_nul(block.mime_type) ||
            has_embedded_nul(block.data)) {
            return false;
        }
    }
    if (input.output_schema_json.has_value() &&
        (has_embedded_nul(*input.output_schema_json) ||
         !is_complete_json_object(*input.output_schema_json))) {
        return false;
    }
    if (input.mode.has_value() && has_embedded_nul(*input.mode)) {
        return false;
    }
    out.clear();
    out += "{\"content\":[";
    for (std::size_t index = 0; index < input.content.size(); ++index) {
        if (index != 0) {
            out.push_back(',');
        }
        const auto& block = input.content[index];
        if (block.type == v3_content_block::block_type::text) {
            out += "{\"type\":\"text\",\"text\":";
            append_json_string(out, block.text);
            out.push_back('}');
        } else {
            out += "{\"type\":\"image\",\"mimeType\":";
            append_json_string(out, block.mime_type);
            out += ",\"data\":";
            append_json_string(out, block.data);
            out.push_back('}');
        }
    }
    out.push_back(']');
    if (input.mode.has_value()) {
        out += ",\"mode\":";
        append_json_string(out, *input.mode);
    }
    if (input.output_schema_json.has_value()) {
        out += ",\"output_schema\":";
        out += *input.output_schema_json;
    }
    if (input.budget.has_value()) {
        out += ",\"budget\":";
        if (!build_v3_budget_json(*input.budget, out)) {
            return false;
        }
    }
    out.push_back('}');
    return true;
}

inline bool build_v3_tool_response_json(const v3_tool_result& result, std::string& out) {
    if (result.ok) {
        if (has_embedded_nul(result.content) || !result.message.empty()) {
            return false;
        }
        for (const auto& image : result.images) {
            if (has_embedded_nul(image.mime_type) || has_embedded_nul(image.data)) {
                return false;
            }
        }
        out.clear();
        out += "{\"ok\":true,\"content\":";
        append_json_string(out, result.content);
        if (!result.images.empty()) {
            out += ",\"images\":[";
            for (std::size_t index = 0; index < result.images.size(); ++index) {
                if (index != 0) {
                    out.push_back(',');
                }
                const auto& image = result.images[index];
                out += "{\"mimeType\":";
                append_json_string(out, image.mime_type);
                out += ",\"data\":";
                append_json_string(out, image.data);
                out.push_back('}');
            }
            out.push_back(']');
        }
        out.push_back('}');
        return true;
    }
    if (has_embedded_nul(result.message) || !result.content.empty() || !result.images.empty()) {
        return false;
    }
    out.clear();
    out += "{\"ok\":false,\"message\":";
    append_json_string(out, result.message);
    out.push_back('}');
    return true;
}

}  // namespace detail

class v3_session {
public:
    v3_session(const v3_session&) = delete;
    v3_session& operator=(const v3_session&) = delete;

    v3_session(v3_session&& other) noexcept
        : handle_(other.handle_), id_(std::move(other.id_)), queue_(other.queue_) {
        other.handle_ = nullptr;
        other.id_.clear();
        other.queue_ = false;
    }

    v3_session& operator=(v3_session&& other) noexcept {
        if (this != &other) {
            if (handle_ != nullptr) {
                (void)close();
            }
            handle_ = other.handle_;
            id_ = std::move(other.id_);
            queue_ = other.queue_;
            other.handle_ = nullptr;
            other.id_.clear();
            other.queue_ = false;
        }
        return *this;
    }

    ~v3_session() {
        if (handle_ != nullptr) {
            (void)close();
        }
    }

    static v3_open_result open(const v3_options& opts) noexcept;
    static v3_open_result open_json(const std::string& options_json, bool queue = false) noexcept;

    bool valid() const noexcept { return handle_ != nullptr; }
    const std::string& id() const noexcept { return id_; }
    bool queue() const noexcept { return queue_; }

    v3_submit_result submit(const v3_input& input) {
        v3_submit_result result;
        std::string json;
        if (!detail::build_v3_input_json(input, json)) {
            result.code = status::invalid;
            return result;
        }
        return submit_json(json);
    }

    v3_submit_result submit_text(const std::string& text) {
        v3_input input;
        input.content.push_back(v3_content_block::text_block(text));
        return submit(input);
    }

    v3_submit_result submit_json(const std::string& input_json) noexcept {
        v3_submit_result result;
        if (handle_ == nullptr || detail::has_embedded_nul(input_json)) {
            result.code = status::invalid;
            return result;
        }
        std::uint64_t op_id = 0;
        result.code = detail::to_status(uat_v3_submit(handle_, input_json.c_str(), &op_id));
        if (result.code == status::ok) {
            result.op_id = op_id;
        }
        return result;
    }

    v3_next_result next() { return read_frame(false); }
    v3_next_result next_ex() { return read_frame(true); }

    v3_command_result command_json(const std::string& command_json) noexcept {
        v3_command_result result;
        if (handle_ == nullptr || detail::has_embedded_nul(command_json)) {
            result.code = status::invalid;
            return result;
        }
        std::uint64_t op_id = 0;
        result.code = detail::to_status(uat_v3_command(handle_, command_json.c_str(), &op_id));
        if (result.code == status::ok) {
            result.op_id = op_id;
        }
        return result;
    }

    v3_command_result get_task(std::uint64_t input_id) {
        return command_json("{\"op\":\"get\",\"input_id\":\"" + detail::decimal_id(input_id) + "\"}");
    }

    v3_command_result wait_task(std::uint64_t input_id) {
        return command_json("{\"op\":\"wait\",\"input_id\":\"" + detail::decimal_id(input_id) + "\"}");
    }

    v3_command_result list_tasks(std::optional<std::uint64_t> after_input_id = std::nullopt,
                                std::optional<std::uint32_t> limit = std::nullopt) {
        if (limit.has_value() && (*limit == 0 || *limit > 100)) {
            v3_command_result invalid;
            invalid.code = status::invalid;
            return invalid;
        }
        std::string json = "{\"op\":\"list\"";
        if (after_input_id.has_value()) {
            json += ",\"after_input_id\":\"" + detail::decimal_id(*after_input_id) + "\"";
        }
        if (limit.has_value()) {
            json += ",\"limit\":" + std::to_string(*limit);
        }
        json += "}";
        return command_json(json);
    }

    v3_command_result cancel_op(std::uint64_t op_id) {
        return command_json("{\"op\":\"cancel\",\"op_id\":\"" + detail::decimal_id(op_id) + "\"}");
    }

    v3_command_result cancel_task(std::uint64_t input_id) {
        return command_json("{\"op\":\"cancel\",\"input_id\":\"" + detail::decimal_id(input_id) + "\"}");
    }

    v3_command_result reconcile() {
        return command_json("{\"op\":\"reconcile\"}");
    }

    status shutdown() noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        return detail::to_status(uat_v3_shutdown(handle_));
    }

    status decide(std::uint64_t op_id, const std::array<std::uint8_t, 32>& token,
                  v3_decision decision) noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        return detail::to_status(
            uat_v3_decide(handle_, op_id, token.data(), static_cast<std::uint32_t>(decision)));
    }

    status respond(std::uint64_t op_id, const std::array<std::uint8_t, 32>& token,
                   const v3_tool_result& result) {
        std::string json;
        if (!detail::build_v3_tool_response_json(result, json)) {
            return status::invalid;
        }
        return respond_json(op_id, token, json);
    }

    status respond_json(std::uint64_t op_id, const std::array<std::uint8_t, 32>& token,
                        const std::string& response_json) noexcept {
        if (handle_ == nullptr || detail::has_embedded_nul(response_json)) {
            return status::invalid;
        }
        return detail::to_status(uat_v3_respond(handle_, op_id, token.data(), response_json.c_str()));
    }

    status cancel(std::uint64_t input_id) noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        return detail::to_status(uat_v3_cancel(handle_, input_id));
    }

    status close() noexcept {
        if (handle_ == nullptr) {
            return status::invalid;
        }
        uat_v3_session* handle = handle_;
        handle_ = nullptr;
        return detail::to_status(uat_v3_close(handle));
    }

private:
    v3_session(uat_v3_session* handle, std::string id, bool queue) noexcept
        : handle_(handle), id_(std::move(id)), queue_(queue) {}

    v3_next_result read_frame(bool use_queue) {
        v3_next_result result;
        if (handle_ == nullptr) {
            result.code = status::invalid;
            return result;
        }
        uat_v3_frame raw{};
        std::uint64_t op_id = 0;
        const std::int32_t call_status =
            use_queue ? uat_v3_next_ex(handle_, &raw, &op_id) : uat_v3_next(handle_, &raw);
        struct frame_release {
            std::uint8_t* bytes;
            std::size_t len;
            ~frame_release() {
                if (bytes != nullptr) {
                    uat_v3_free(bytes, len);
                }
            }
        } release{raw.bytes, raw.len};
        result.code = detail::to_status(call_status);
        if (result.code != status::ok) {
            return result;
        }
        if (raw.len != 0 && raw.bytes == nullptr) {
            result.code = status::failed;
            return result;
        }
        result.frame.input_id = raw.input_id;
        result.frame.op_id = use_queue ? op_id : raw.input_id;
        result.frame.kind = static_cast<v3_frame_kind>(raw.kind);
        result.frame.frame_status = detail::to_status(raw.status);
        for (std::size_t index = 0; index < result.frame.token.size(); ++index) {
            result.frame.token[index] = raw.token[index];
        }
        if (raw.len != 0) {
            result.frame.payload.assign(reinterpret_cast<const char*>(raw.bytes), raw.len);
        }
        return result;
    }

    static v3_open_result open_raw(const std::string& options_json, bool queue) noexcept;

    uat_v3_session* handle_ = nullptr;
    std::string id_;
    bool queue_ = false;
};

struct v3_open_result {
    status code = status::failed;
    std::optional<v3_session> handle;

    bool ok() const noexcept { return code == status::ok; }
    explicit operator bool() const noexcept { return ok(); }
};

inline v3_open_result v3_session::open_raw(const std::string& options_json, bool queue) noexcept {
    v3_open_result result;
    if (detail::has_embedded_nul(options_json)) {
        result.code = status::invalid;
        return result;
    }
    uat_v3_session* handle = nullptr;
    const char* id = nullptr;
    result.code = detail::to_status(uat_v3_open(options_json.c_str(), &handle, &id));
    if (result.code != status::ok || handle == nullptr || id == nullptr) {
        if (handle != nullptr) {
            (void)uat_v3_close(handle);
        }
        result.code = result.code == status::ok ? status::failed : result.code;
        return result;
    }
    try {
        v3_session created(handle, std::string(id), queue);
        handle = nullptr;
        result.handle.emplace(std::move(created));
    } catch (...) {
        if (handle != nullptr) {
            (void)uat_v3_close(handle);
        }
        result.code = status::failed;
    }
    return result;
}

inline v3_open_result v3_session::open_json(const std::string& options_json, bool queue) noexcept {
    return open_raw(options_json, queue);
}

inline v3_open_result v3_session::open(const v3_options& opts) noexcept {
    std::string json;
    try {
        if (!detail::build_v3_options_json(opts, json)) {
            v3_open_result invalid;
            invalid.code = status::invalid;
            return invalid;
        }
    } catch (...) {
        v3_open_result failed;
        failed.code = status::failed;
        return failed;
    }
    return open_raw(json, opts.queue);
}

static_assert(static_cast<std::int32_t>(status::invalid_output) == UAT_V3_INVALID_OUTPUT);
static_assert(static_cast<std::int32_t>(status::invalid_schema) == UAT_V3_INVALID_SCHEMA);
static_assert(static_cast<std::int32_t>(status::budget_exceeded) == UAT_V3_BUDGET_EXCEEDED);
static_assert(static_cast<std::int32_t>(status::hook_denied) == UAT_V3_HOOK_DENIED);
static_assert(static_cast<std::int32_t>(status::hook_timeout) == UAT_V3_HOOK_TIMEOUT);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::final) == UAT_V3_FINAL);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::update) == UAT_V3_UPDATE);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::approval) == UAT_V3_APPROVAL);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::callback) == UAT_V3_CALLBACK);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::hook) == UAT_V3_HOOK);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::accepted) == UAT_V3_ACCEPTED);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::result) == UAT_V3_RESULT);
static_assert(static_cast<std::uint32_t>(v3_frame_kind::closed) == UAT_V3_CLOSED);

}  // namespace uat

#endif
