#pragma once

#include "trobot.h"
#include <array>
#include <bit>
#include <cstring>
#include <limits>
#include <memory>
#include <optional>
#include <span>
#include <stdexcept>
#include <type_traits>
#include <utility>

namespace trobot {

class error : public std::runtime_error {
public:
    explicit error(int status) : std::runtime_error(trobot_error_string(status)), code(status) {}
    int code;
};

// 为业务类型特化 wire<T>，给出 size 和需要的 encode / decode。
template <class T>
struct wire;

// 小端主机上，按 Members 顺序连续读写字段，跳过主机结构体的填充。
template <class T, auto... Members>
    requires (std::endian::native == std::endian::little)
struct fields {
private:
    template <class F>
    static consteval size_t width(F T::*) {
        using E = std::remove_all_extents_t<F>;
        static_assert(std::is_same_v<E, uint8_t> || std::is_same_v<E, int8_t> ||
                      std::is_same_v<E, uint16_t> || std::is_same_v<E, int16_t> ||
                      std::is_same_v<E, uint32_t> || std::is_same_v<E, int32_t> ||
                      std::is_same_v<E, uint64_t> || std::is_same_v<E, int64_t> ||
                      (std::is_same_v<E, float> && sizeof(E) == 4 && std::numeric_limits<E>::is_iec559) ||
                      (std::is_same_v<E, double> && sizeof(E) == 8 && std::numeric_limits<E>::is_iec559));
        return sizeof(F);
    }

public:
    static constexpr size_t size = (width(Members) + ...);

    static T decode(std::span<const uint8_t, size> src) {
        T data{};
        auto ptr = src.data();
        auto read = [&](auto &field) {
            std::memcpy(&field, ptr, sizeof(field));
            ptr += sizeof(field);
        };
        (read(data.*Members), ...);
        return data;
    }

    static void encode(const T &data, std::span<uint8_t, size> dst) {
        auto ptr = dst.data();
        auto write = [&](const auto &field) {
            std::memcpy(ptr, &field, sizeof(field));
            ptr += sizeof(field);
        };
        (write(data.*Members), ...);
    }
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

template <class T>
struct sample_t : trobot_sample_info {
    T data;
};

template <class T>
class typed_receiver {
public:
    sample_t<T> sample() {
        std::array<uint8_t, wire<T>::size> buf;
        const auto info = raw_.sample(buf);
        return {info, wire<T>::decode(buf)};
    }

    std::optional<sample_t<T>> try_sample() {
        std::array<uint8_t, wire<T>::size> buf;
        const auto info = raw_.try_sample(buf);
        if (!info) return std::nullopt;
        return sample_t<T>{*info, wire<T>::decode(buf)};
    }

    T recv() { return sample().data; }
    void close() { raw_.close(); }

private:
    friend class board;
    typed_receiver(receiver raw) : raw_(std::move(raw)) {}
    receiver raw_;
};

template <class T>
class typed_sender {
public:
    uint32_t send(const T &data) {
        std::array<uint8_t, wire<T>::size> buf{};
        wire<T>::encode(data, buf);
        return raw_.send(buf);
    }

    void close() { raw_.close(); }

private:
    friend class board;
    typed_sender(sender raw) : raw_(std::move(raw)) {}
    sender raw_;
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

    template <class T>
    typed_receiver<T> receiver(const char *name, int mode = TROBOT_QUEUE) const {
        return {receiver(TROBOT_TX, name, wire<T>::size, mode)};
    }

    template <class T>
    typed_receiver<T> observer(const char *name, int mode = TROBOT_QUEUE) const {
        return {receiver(TROBOT_RX, name, wire<T>::size, mode)};
    }

    template <class T>
    typed_sender<T> sender(const char *name) const {
        return {sender(name, wire<T>::size)};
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
