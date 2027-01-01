#pragma once

#include "trobot.h"
#include <memory>
#include <optional>
#include <span>
#include <stdexcept>

namespace trobot {

class error : public std::runtime_error {
public:
    explicit error(int status) : std::runtime_error(trobot_error_string(status)), code(status) {}
    int code;
};

namespace detail {

inline void check(int status) {
    if (status != TROBOT_OK) throw error(status);
}

template <class T, auto Close>
class handle {
public:
    void close() { check(Close(ptr_.release())); }

protected:
    std::unique_ptr<T, decltype(Close)> ptr_{nullptr, Close};
};

}

class receiver : public detail::handle<trobot_receiver, trobot_receiver_close> {
public:
    trobot_sample_info sample(std::span<uint8_t> data) {
        trobot_sample_info info;
        detail::check(trobot_sample(ptr_.get(), data.data(), data.size(), &info, 1));
        return info;
    }

    std::optional<trobot_sample_info> try_sample(std::span<uint8_t> data) {
        trobot_sample_info info;
        const int status = trobot_sample(ptr_.get(), data.data(), data.size(), &info, 0);
        if (status == TROBOT_AGAIN) return std::nullopt;
        detail::check(status);
        return info;
    }

private:
    friend class board;
    receiver(const trobot_board *board, int dir, const char *name, size_t size, int mode) {
        trobot_receiver *out;
        detail::check(trobot_receiver_open(board, dir, name, size, mode, &out));
        ptr_.reset(out);
    }
};

class sender : public detail::handle<trobot_sender, trobot_sender_close> {
public:
    uint32_t send(std::span<const uint8_t> data) {
        uint32_t request;
        detail::check(trobot_send(ptr_.get(), data.data(), data.size(), &request));
        return request;
    }

private:
    friend class board;
    sender(const trobot_board *board, const char *name, size_t size) {
        trobot_sender *out;
        detail::check(trobot_sender_open(board, name, size, &out));
        ptr_.reset(out);
    }
};

class board : public detail::handle<trobot_board, trobot_board_close> {
public:
    explicit board(const char *name) : board(name, trobot_open) {}
    static board open_uid(const char *hex24) { return board(hex24, trobot_open_uid); }

    trobot::receiver receiver(int dir, const char *name, size_t size, int mode = TROBOT_QUEUE) const {
        return {ptr_.get(), dir, name, size, mode};
    }

    trobot::sender sender(const char *name, size_t size) const {
        return {ptr_.get(), name, size};
    }

    std::optional<trobot_event> poll_event() {
        trobot_event event;
        const int status = trobot_poll_event(ptr_.get(), &event);
        if (status == TROBOT_AGAIN) return std::nullopt;
        detail::check(status);
        return event;
    }

private:
    board(const char *target, decltype(&trobot_open) open) {
        trobot_board *out;
        detail::check(open(target, &out));
        ptr_.reset(out);
    }
};

}
