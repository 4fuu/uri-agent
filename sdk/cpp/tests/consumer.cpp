#include <uat/uat.hpp>

#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <string>
#include <thread>
#include <type_traits>
#include <utility>

using uat::options;
using uat::session;
using uat::session_options;
using uat::status;
using uat::tool;
using uat::turn;

static_assert(!std::is_copy_constructible_v<turn>);
static_assert(!std::is_copy_assignable_v<turn>);
static_assert(std::is_nothrow_move_constructible_v<turn>);
static_assert(std::is_nothrow_move_assignable_v<turn>);
static_assert(std::is_nothrow_destructible_v<turn>);
static_assert(!std::is_copy_constructible_v<session>);
static_assert(!std::is_copy_assignable_v<session>);
static_assert(std::is_nothrow_move_constructible_v<session>);
static_assert(std::is_nothrow_move_assignable_v<session>);
static_assert(std::is_nothrow_destructible_v<session>);

static std::string with_nul(const std::string& value, const char* suffix) {
    std::string result = value;
    result.push_back('\0');
    result.append(suffix);
    return result;
}

static std::string expected_answer(const char* prompt) {
    std::string result = "answer-";
    result += prompt;
    result.push_back('\0');
    result += "ok";
    return result;
}

static void run_session(const char* endpoint, const char* cwd, const char* data,
                        const char* mode, const char* probe_cwd, const char* probe_data,
                        const char* data2) {
    session_options base;
    base.model = "fixture";
    base.endpoint = endpoint;
    base.key = "offline-fixture";
    base.cwd = cwd;
    base.data = data;
    base.tools = tool::none;

    auto expect_invalid = [](const session_options& candidate) {
        auto opened = session::open(candidate);
        assert(opened.code == status::invalid && !opened.ok() && !opened.handle.has_value());
    };
    auto expect_failed = [](const session_options& candidate) {
        auto opened = session::open(candidate);
        assert(opened.code == status::failed && !opened.ok() && !opened.handle.has_value());
    };

    if (std::strcmp(mode, "session_close") == 0) {
        auto opened = session::open(base);
        assert(opened.ok() && opened.code == status::ok && opened.handle.has_value());
        session owned = std::move(*opened.handle);
        auto submitted = owned.submit("session-close");
        assert(submitted.ok() && submitted.id == 1);
        assert(std::getchar() == 'g');
        assert(owned.close() == status::ok);
        assert(!owned.valid());
        assert(owned.wait(1).code == status::invalid);
        assert(owned.cancel(1) == status::invalid);
        auto after = owned.submit("closed");
        assert(after.code == status::invalid && after.id == 0);
        return;
    }

    if (std::strcmp(mode, "session_fault") == 0) {
        auto opened = session::open(base);
        assert(opened.ok() && opened.handle.has_value());
        session owned = std::move(*opened.handle);
        auto submitted = owned.submit("session-fault");
        assert(submitted.ok() && submitted.id == 1);
        assert(std::getchar() == 'g');
        assert(owned.close() == status::unknown);
        assert(!owned.valid());
        assert(owned.wait(1).code == status::invalid);
        assert(owned.cancel(1) == status::invalid);
        return;
    }

    if (std::strcmp(mode, "session_destroy") == 0) {
        auto opened = session::open(base);
        assert(opened.ok() && opened.handle.has_value());
        session owned = std::move(*opened.handle);
        auto submitted = owned.submit("destroy");
        assert(submitted.ok() && submitted.id == 1);
        assert(std::getchar() == 'g');
        {
            session scoped = std::move(owned);
            assert(!owned.valid());
            assert(owned.id().empty());
            assert(scoped.valid());
            assert(owned.submit("moved").code == status::invalid);
            assert(owned.cancel(1) == status::invalid);
            assert(owned.wait(1).code == status::invalid);
            assert(owned.close() == status::invalid);
        }
        assert(!owned.valid());
        assert(owned.close() == status::invalid);
        return;
    }

    if (std::strcmp(mode, "session_move_assign") == 0) {
        auto opened = session::open(base);
        assert(opened.ok() && opened.handle.has_value());
        session owned = std::move(*opened.handle);
        auto first = owned.submit("session-move-first");
        assert(first.ok() && first.id == 1);
        assert(std::getchar() == 'd');

        session_options source_options = base;
        source_options.data = data2;
        auto source_opened = session::open(source_options);
        assert(source_opened.ok() && source_opened.handle.has_value());
        session source = std::move(*source_opened.handle);
        auto second = source.submit("session-move-source");
        assert(second.ok() && second.id == 1);

        owned = std::move(source);
        assert(!source.valid());
        assert(source.id().empty());
        assert(owned.valid());
        assert(source.submit("moved").code == status::invalid);
        assert(source.cancel(1) == status::invalid);
        assert(source.wait(1).code == status::invalid);
        assert(source.close() == status::invalid);

        auto result = owned.wait(1);
        assert(result.ok() && result.text == expected_answer("session-move-source"));
        assert(owned.close() == status::ok);
        assert(!owned.valid());
        return;
    }

    if (std::strcmp(mode, "session_unknown") == 0) {
        auto opened = session::open(base);
        assert(opened.ok() && opened.handle.has_value());
        session owned = std::move(*opened.handle);
        auto submitted = owned.submit("kill");
        assert(submitted.ok() && submitted.id == 1);
        auto killed = owned.wait(1);
        assert(killed.code == status::unknown && !killed.ok() && killed.text.empty());
        auto retry = owned.submit("retry");
        assert(retry.code == status::unknown && retry.id == 0);
        assert(owned.cancel(1) == status::invalid);
        assert(owned.valid());
        assert(owned.close() == status::unknown);
        assert(!owned.valid());
        assert(owned.close() == status::invalid);
        assert(owned.submit("closed").code == status::invalid);
        return;
    }

    assert(std::strcmp(mode, "session") == 0);

    session_options bad = base;
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    bad.tools = static_cast<tool>(99);
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    bad.model = with_nul(bad.model, "-suffix");
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    bad.endpoint = with_nul(bad.endpoint, "/suffix");
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    bad.key = with_nul(bad.key, "-suffix");
    expect_invalid(bad);

    bad = base;
    bad.cwd = with_nul(probe_cwd, "/private");
    bad.data = probe_data;
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = with_nul(probe_data, "/private");
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    bad.resume = with_nul("resume", "-suffix");
    expect_invalid(bad);

    bad = base;
    bad.cwd = "relative";
    bad.data = probe_data;
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = "relative";
    expect_invalid(bad);

    bad = base;
    bad.endpoint.clear();
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    expect_invalid(bad);

    bad = base;
    bad.cwd = probe_cwd;
    bad.data = probe_data;
    bad.resume = std::string();
    expect_invalid(bad);

    session_options missing = base;
    missing.data = data2;
    missing.resume = "missing";
    expect_failed(missing);

    auto opened = session::open(base);
    assert(opened.ok() && opened.code == status::ok && opened.handle.has_value());
    session owned = std::move(*opened.handle);
    const std::string saved_id = owned.id();
    assert(owned.valid() && !saved_id.empty());
    {
        session& moved_from = *opened.handle;
        assert(!moved_from.valid());
        assert(moved_from.id().empty());
        assert(moved_from.submit("moved").code == status::invalid);
        assert(moved_from.cancel(0) == status::invalid);
        assert(moved_from.wait(0).code == status::invalid);
        assert(moved_from.close() == status::invalid);
    }

    assert(owned.cancel(0) == status::invalid);
    assert(owned.wait(0).code == status::invalid);
    auto empty_prompt = owned.submit("");
    assert(empty_prompt.code == status::invalid && empty_prompt.id == 0);
    auto nul_prompt = owned.submit(with_nul("first", "-suffix"));
    assert(nul_prompt.code == status::invalid && nul_prompt.id == 0);
    auto blank_prompt = owned.submit("   ");
    assert(blank_prompt.code == status::invalid && blank_prompt.id == 0);

    auto first = owned.submit("first");
    assert(first.ok() && first.code == status::ok && first.id == 1);
    auto busy = owned.submit("competing");
    assert(busy.code == status::busy && busy.id == 0 && !busy.ok());
    assert(owned.cancel(2) == status::invalid);
    assert(owned.wait(2).code == status::invalid);
    auto first_result = owned.wait(1);
    assert(first_result.ok() && first_result.code == status::ok);
    assert(first_result.text == expected_answer("first"));
    auto repeated_wait = owned.wait(1);
    assert(repeated_wait.code == status::invalid && repeated_wait.text.empty());
    assert(owned.cancel(1) == status::invalid);

    auto second = owned.submit("second");
    assert(second.ok() && second.id == 2);
    auto second_result = owned.wait(2);
    assert(second_result.ok() && second_result.text == expected_answer("second"));

    auto third = owned.submit("cancel");
    assert(third.ok() && third.id == 3);
    std::thread canceler([&owned] {
        assert(std::getchar() == 'g');
        assert(owned.cancel(3) == status::ok);
    });
    auto cancelled = owned.wait(3);
    assert(cancelled.code == status::cancelled && !cancelled.ok() && cancelled.text.empty());
    canceler.join();
    assert(owned.cancel(3) == status::invalid);

    auto fourth = owned.submit("failure");
    assert(fourth.ok() && fourth.id == 4);
    auto failed = owned.wait(4);
    assert(failed.code == status::failed && !failed.ok() && failed.text.empty());

    auto fifth = owned.submit("after");
    assert(fifth.ok() && fifth.id == 5);
    auto after_result = owned.wait(5);
    assert(after_result.ok() && after_result.text == expected_answer("after"));

    assert(owned.close() == status::ok);
    assert(!owned.valid());
    assert(owned.id() == saved_id);
    assert(owned.close() == status::invalid);
    assert(owned.cancel(5) == status::invalid);
    assert(owned.wait(5).code == status::invalid);
    auto closed_submit = owned.submit("closed");
    assert(closed_submit.code == status::invalid && closed_submit.id == 0);

    session_options mismatch = base;
    mismatch.resume = saved_id;
    bad = mismatch;
    bad.model = "other";
    expect_failed(bad);
    bad = mismatch;
    bad.endpoint += "/other";
    expect_failed(bad);
    bad = mismatch;
    bad.tools = tool::read;
    expect_failed(bad);
    bad = mismatch;
    bad.cwd = probe_cwd;
    expect_failed(bad);
    bad = mismatch;
    bad.resume = "missing";
    expect_failed(bad);

    auto reopened = session::open(mismatch);
    assert(reopened.ok() && reopened.code == status::ok && reopened.handle.has_value());
    session resumed = std::move(*reopened.handle);
    assert(resumed.valid() && resumed.id() == saved_id);
    auto sixth = resumed.submit("resumed");
    assert(sixth.ok() && sixth.id == 1);
    auto resumed_result = resumed.wait(1);
    assert(resumed_result.ok() && resumed_result.text == expected_answer("resumed"));
    assert(resumed.close() == status::ok);
    assert(!resumed.valid());
}

int main(int argc, char** argv) {
    assert(argc == 8);
    const char* endpoint = argv[1];
    const char* cwd = argv[2];
    const char* data = argv[3];
    const char* mode = argv[4];
    const char* probe_cwd = argv[5];
    const char* probe_data = argv[6];
    const char* data2 = argv[7];

    if (std::strncmp(mode, "session", 7) == 0) {
        run_session(endpoint, cwd, data, mode, probe_cwd, probe_data, data2);
        std::puts("closed");
        std::fflush(stdout);
        assert(std::getchar() == 'q');
        return 0;
    }

    options base;
    base.model = "fixture";
    base.endpoint = endpoint;
    base.key = "offline-fixture";
    base.cwd = cwd;
    base.data = data;
    base.prompt = mode;

    {
        auto expect_invalid = [](const options& candidate) {
            auto started = turn::start(candidate);
            assert(started.code == status::invalid && !started.ok() && !started.handle.has_value());
        };

        options bad = base;
        bad.tools = static_cast<tool>(99);
        expect_invalid(bad);

        bad = base;
        bad.prompt.clear();
        expect_invalid(bad);

        bad = base;
        bad.cwd = "relative";
        expect_invalid(bad);

        bad = base;
        bad.data = "relative";
        expect_invalid(bad);

        bad = base;
        bad.endpoint.clear();
        expect_invalid(bad);

        bad = base;
        bad.cwd = probe_cwd;
        bad.data = probe_data;
        bad.model = with_nul(bad.model, "-suffix");
        expect_invalid(bad);

        bad = base;
        bad.cwd = probe_cwd;
        bad.data = probe_data;
        bad.endpoint = with_nul(bad.endpoint, "/suffix");
        expect_invalid(bad);

        bad = base;
        bad.cwd = probe_cwd;
        bad.data = probe_data;
        bad.key = with_nul(bad.key, "-suffix");
        expect_invalid(bad);

        bad = base;
        bad.cwd = probe_cwd;
        bad.data = probe_data;
        bad.prompt = with_nul(bad.prompt, "-suffix");
        expect_invalid(bad);

        bad = base;
        bad.cwd = probe_cwd;
        bad.data = with_nul(probe_data, "/private");
        expect_invalid(bad);

        bad = base;
        bad.cwd = with_nul(probe_cwd, "/private");
        bad.data = probe_data;
        expect_invalid(bad);
    }

    options active = base;
    active.tools = std::strcmp(mode, "read") == 0 ? tool::read : tool::none;
    auto started = turn::start(active);
    assert(started.ok() && started.code == status::ok && started.handle.has_value());
    turn owned = std::move(*started.handle);
    assert(owned.valid());

    if (std::strcmp(mode, "early") == 0) {
        turn& moved_from = *started.handle;
        assert(!moved_from.valid());
        assert(moved_from.cancel() == status::invalid);
        assert(moved_from.close() == status::invalid);
        auto moved_wait = moved_from.wait();
        assert(moved_wait.code == status::invalid && moved_wait.text.empty());

        assert(owned.valid());
        assert(owned.cancel() == status::ok);
        auto result = owned.wait();
        assert(result.code == status::cancelled && !result.ok() && result.text.empty());
        {
            turn scoped = std::move(owned);
            assert(!owned.valid());
            assert(scoped.valid());
        }
        assert(!owned.valid());
        assert(owned.close() == status::invalid);
    } else if (std::strcmp(mode, "cancel") == 0) {
        std::thread canceler([&owned] {
            assert(std::getchar() == 'g');
            assert(owned.cancel() == status::ok);
        });
        auto result = owned.wait();
        assert(result.code == status::cancelled && result.text.empty());
        canceler.join();
        assert(owned.cancel() == status::ok);
        assert(owned.close() == status::ok);
        assert(!owned.valid());
    } else if (std::strcmp(mode, "close") == 0 || std::strcmp(mode, "fault") == 0) {
        assert(std::getchar() == 'g');
        auto closed = owned.close();
        assert(closed == (std::strcmp(mode, "fault") == 0 ? status::failed : status::ok));
        assert(!owned.valid());
        auto after = owned.wait();
        assert(after.code == status::invalid && after.text.empty());
        assert(owned.cancel() == status::invalid);
    } else if (std::strcmp(mode, "failure") == 0) {
        auto result = owned.wait();
        assert(result.code == status::failed && !result.ok() && result.text.empty());
        assert(owned.close() == status::ok);
        assert(!owned.valid());
    } else if (std::strcmp(mode, "destroy") == 0) {
        assert(std::getchar() == 'g');
        {
            turn active = std::move(owned);
            assert(active.valid());
            assert(!owned.valid());
        }
        assert(!owned.valid());
        assert(owned.close() == status::invalid);
    } else if (std::strcmp(mode, "move_assign") == 0) {
        assert(std::getchar() == 'd');
        options source_opts = base;
        source_opts.data = data2;
        source_opts.prompt = "move_assign-source";
        auto source_started = turn::start(source_opts);
        assert(source_started.ok() && source_started.handle.has_value());
        turn source = std::move(*source_started.handle);
        assert(source.valid());
        owned = std::move(source);
        assert(!source.valid());
        assert(owned.valid());
        assert(source.cancel() == status::invalid);
        assert(source.wait().code == status::invalid);
        assert(source.close() == status::invalid);
        auto result = owned.wait();
        assert(result.ok() && result.text == std::string("done\0ok", 7));
        assert(owned.close() == status::ok);
        assert(!owned.valid());
    } else {
        assert(std::strcmp(mode, "read") == 0 || std::strcmp(mode, "disabled") == 0);
        auto result = owned.wait();
        assert(result.ok() && result.code == status::ok);
        const std::string expected("done\0ok", 7);
        assert(result.text == expected);
        auto again = owned.wait();
        assert(again.code == status::invalid && again.text.empty());
        assert(owned.close() == status::ok);
        assert(!owned.valid());
    }

    std::puts("closed");
    std::fflush(stdout);
    assert(std::getchar() == 'q');
    return 0;
}
