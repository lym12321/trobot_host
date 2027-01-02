#pragma once

#include "trobot.h"
#include <array>
#include <bit>
#include <chrono>
#include <concepts>
#include <cstring>
#include <functional>
#include <limits>
#include <memory>
#include <optional>
#include <span>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <unordered_map>
#include <utility>
#include <vector>

namespace trobot {

enum class connection { online, offline, disconnected };

class error : public std::runtime_error {
public:
    explicit error(int status) : std::runtime_error(trobot_error_string(status)), code(status) {}
    int code;
};

namespace detail {

template <class T>
consteval int field_type() {
    if constexpr (std::is_same_v<T, uint8_t> || std::is_same_v<T, char>) return TROBOT_U8;
    if constexpr (std::is_same_v<T, int8_t>) return TROBOT_I8;
    if constexpr (std::is_same_v<T, uint16_t>) return TROBOT_U16;
    if constexpr (std::is_same_v<T, int16_t>) return TROBOT_I16;
    if constexpr (std::is_same_v<T, uint32_t>) return TROBOT_U32;
    if constexpr (std::is_same_v<T, int32_t>) return TROBOT_I32;
    if constexpr (std::is_same_v<T, uint64_t>) return TROBOT_U64;
    if constexpr (std::is_same_v<T, int64_t>) return TROBOT_I64;
    if constexpr (std::is_same_v<T, float> && sizeof(float) == 4 && std::numeric_limits<float>::is_iec559)
        return TROBOT_F32;
    if constexpr (std::is_same_v<T, double> && sizeof(double) == 8 && std::numeric_limits<double>::is_iec559)
        return TROBOT_F64;
    return 0;
}

// 让聚合初始化按声明顺序展开数组，记录每个标量的类型和起始字节。
struct scalar {
    uint8_t *types;
    size_t &offset;

    template <class T> requires (field_type<T>() != 0)
    constexpr operator T() const {
        types[offset] = field_type<T>();
        offset += sizeof(T);
        return {};
    }
};

template <class T, size_t Low = 0, size_t High = sizeof(T) + 1>
consteval auto layout() {
    constexpr size_t n = (Low + High) / 2;
    return []<size_t... I>(std::index_sequence<I...>) {
        if constexpr (Low + 1 == High) {
            std::array<uint8_t, sizeof(T)> types{};
            size_t used = 0;
            const T probe{(static_cast<void>(I), scalar{types.data(), used})...};
            if (used != sizeof(T)) throw "padding or unsupported field, specialize trobot::wire<T>";
            // 位域也可能占满一个整数的存储单元。常量求值禁止读取其中的填充位。
            if (std::bit_cast<decltype(types)>(probe) != decltype(types){})
                throw "unsupported representation, specialize trobot::wire<T>";
            return types;
        } else if constexpr (requires (scalar s) { T{(static_cast<void>(I), s)...}; }) {
            return layout<T, n, High>();
        } else {
            return layout<T, Low, n>();
        }
    }(std::make_index_sequence<n>{});
}

}

// 默认支持小端、无填充的定宽数值聚合。其他布局显式特化 wire<T>。
template <class T>
struct wire {
    static_assert(std::endian::native == std::endian::little && std::is_aggregate_v<T> &&
                  std::is_standard_layout_v<T> && std::is_trivially_copyable_v<T> && !std::is_union_v<T>);
    static constexpr size_t size = sizeof(T);
    static constexpr auto types = detail::layout<T>();

    static T decode(std::span<const uint8_t, size> src) {
        T data{};
        std::memcpy(&data, src.data(), size);
        return data;
    }

    static void encode(const T &data, std::span<uint8_t, size> dst) {
        std::memcpy(dst.data(), &data, size);
    }
};

// 小端主机上，按 Members 顺序连续读写字段，跳过主机结构体的填充。
template <class T, auto... Members>
    requires (std::endian::native == std::endian::little)
struct fields {
private:
    template <class F>
    static consteval size_t width(F T::*) {
        using E = std::remove_all_extents_t<F>;
        static_assert(detail::field_type<E>() != 0);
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

inline uint32_t timeout_ms(std::chrono::milliseconds timeout) {
    if (!std::in_range<uint32_t>(timeout.count())) throw std::invalid_argument("invalid timeout");
    return static_cast<uint32_t>(timeout.count());
}

template <class T>
uint32_t validate(const trobot_board *board, int dir, const char *name) {
    uint32_t generation = 0;
    if constexpr (requires { wire<T>::types; }) {
        struct match {
            size_t bytes = 0;
            bool valid = true;
        } result;
        auto visit = [](void *ctx, const char *, int type, uint16_t offset, uint16_t count) {
            auto &out = *static_cast<match *>(ctx);
            constexpr size_t widths[] = {0, 1, 1, 2, 2, 4, 4, 8, 8, 4, 8};
            const size_t width = widths[type];
            for (size_t i = offset; i < offset + count * width; i += width) {
                if (i >= sizeof(T) || wire<T>::types[i] != type) out.valid = false;
            }
            out.bytes += count * width;
        };
        uint16_t size;
        check(trobot_schema(board, dir, name, visit, &result, &size, &generation));
        if (size != sizeof(T)) throw error(TROBOT_SIZE);
        if (result.bytes != size) throw error(TROBOT_NO_SCHEMA);
        if (!result.valid) throw std::invalid_argument("channel field types or offsets differ from the C++ struct");
    } else {
        check(trobot_generation(board, &generation));
    }
    return generation;
}

template <class T, auto Close>
class handle {
public:
    void close() { check(Close(ptr_.release())); }

protected:
    std::unique_ptr<T, decltype(Close)> ptr_{nullptr, Close};
};

}

class raw_subscription : public detail::handle<trobot_subscription, trobot_subscription_close> {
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

    std::optional<trobot_sample_info> try_sample_for(std::span<uint8_t> data, std::chrono::milliseconds timeout) {
        trobot_sample_info info;
        const int status = trobot_sample_for(ptr_.get(), data.data(), data.size(), &info,
                                             detail::timeout_ms(timeout));
        if (status == TROBOT_AGAIN) return std::nullopt;
        detail::check(status);
        return info;
    }

private:
    friend class board;
    raw_subscription(const trobot_board *board, int dir, const char *name, size_t size, size_t depth,
                     size_t *watch = nullptr) {
        trobot_subscription *out;
        detail::check(trobot_subscription_open(board, dir, name, size, depth, watch, &out));
        ptr_.reset(out);
    }
};

template <class T>
struct sample_t : trobot_sample_info {
    T data;
};

template <class T>
class subscription {
public:
    sample_t<T> sample() {
        std::array<uint8_t, wire<T>::size> buf;
        const auto info = raw_.sample(buf);
        return decode(info, buf);
    }

    std::optional<sample_t<T>> try_sample() {
        std::array<uint8_t, wire<T>::size> buf;
        const auto info = raw_.try_sample(buf);
        if (!info) return std::nullopt;
        return decode(*info, buf);
    }

    std::optional<sample_t<T>> try_sample_for(std::chrono::milliseconds timeout) {
        std::array<uint8_t, wire<T>::size> buf;
        const auto info = raw_.try_sample_for(buf, timeout);
        if (!info) return std::nullopt;
        return decode(*info, buf);
    }

    T recv() { return sample().data; }
    void close() {
        board_.reset();
        raw_.close();
    }

private:
    friend class board;
    subscription(raw_subscription raw, const std::shared_ptr<trobot_board> &board, int dir, const char *name)
        : raw_(std::move(raw)), dir_(dir) {
        if constexpr (requires { wire<T>::types; }) {
            board_ = board;
            name_ = name;
            generation_ = detail::validate<T>(board.get(), dir, name);
        }
    }

    sample_t<T> decode(trobot_sample_info info, std::span<const uint8_t, wire<T>::size> buf) {
        if constexpr (requires { wire<T>::types; }) {
            if (generation_ != info.generation) {
                generation_ = detail::validate<T>(board_.get(), dir_, name_.c_str());
                if (generation_ != info.generation) throw error(TROBOT_STALE);
            }
        }
        return {info, wire<T>::decode(buf)};
    }
    raw_subscription raw_;
    std::shared_ptr<trobot_board> board_;
    std::string name_;
    int dir_;
    uint32_t generation_{};
};

class raw_publisher : public detail::handle<trobot_publisher, trobot_publisher_close> {
public:
    uint32_t publish(std::span<const uint8_t> data) {
        return publish(data, generation());
    }

    void close() {
        board_.reset();
        detail::handle<trobot_publisher, trobot_publisher_close>::close();
    }

private:
    friend class board;
    template <class T> friend class publisher;

    raw_publisher(std::shared_ptr<trobot_board> board, const char *name, size_t size)
        : board_(std::move(board)) {
        trobot_publisher *out;
        detail::check(trobot_publisher_open(board_.get(), name, size, &out));
        ptr_.reset(out);
    }

    uint32_t generation() const {
        uint32_t current;
        detail::check(trobot_generation(board_.get(), &current));
        return current;
    }

    uint32_t publish(std::span<const uint8_t> data, uint32_t current) {
        uint32_t request;
        detail::check(trobot_publish(ptr_.get(), current, data.data(), data.size(), &request));
        return request;
    }

    std::shared_ptr<trobot_board> board_;
};

template <class T>
class publisher {
public:
    uint32_t publish(const T &data) {
        if (generation_ != raw_.generation()) {
            generation_ = detail::validate<T>(raw_.board_.get(), TROBOT_RX, name_.c_str());
        }
        std::array<uint8_t, wire<T>::size> buf{};
        wire<T>::encode(data, buf);
        return raw_.publish(buf, generation_);
    }

    void close() { raw_.close(); }

private:
    friend class board;
    publisher(raw_publisher raw, const char *name)
        : raw_(std::move(raw)), name_(name),
          generation_(detail::validate<T>(raw_.board_.get(), TROBOT_RX, name)) {}

    raw_publisher raw_;
    std::string name_;
    uint32_t generation_;
};

class board {
public:
    board() {
        trobot_board *out;
        detail::check(trobot_open_single(&out));
        ptr_.reset(out, trobot_board_close);
    }
    board(board &&) = default;
    board &operator=(board &&) = default;
    explicit board(const char *name) : board(name, trobot_open) {}
    static board open_uid(const char *hex24) { return board(hex24, trobot_open_uid); }
    void close() {
        callbacks_.clear();
        ptr_.reset();
    }

    connection status() const {
        uint32_t generation;
        const int code = trobot_generation(ptr_.get(), &generation);
        if (code == TROBOT_DISCONNECTED) return connection::disconnected;
        if (code == TROBOT_OFFLINE) return connection::offline;
        detail::check(code);
        return connection::online;
    }

    bool wait_channel(const char *name, std::chrono::milliseconds timeout, int dir = TROBOT_TX) const {
        const int status = trobot_wait_channel(ptr_.get(), dir, name, detail::timeout_ms(timeout));
        if (status == TROBOT_AGAIN) return false;
        detail::check(status);
        return true;
    }

    raw_subscription subscribe(const char *name, size_t size, size_t depth = 1) const {
        return {ptr_.get(), TROBOT_TX, name, size, depth};
    }

    raw_subscription observe(const char *name, size_t size, size_t depth = 1) const {
        return {ptr_.get(), TROBOT_RX, name, size, depth};
    }

    raw_publisher publisher(const char *name, size_t size) const {
        return {ptr_, name, size};
    }

    uint32_t write(std::span<const uint8_t> data) const {
        uint32_t request;
        detail::check(trobot_write(ptr_.get(), data.data(), data.size(), &request));
        return request;
    }

    std::optional<std::vector<uint8_t>> read(std::chrono::milliseconds timeout) const {
        std::array<uint8_t, TROBOT_MAX_PAYLOAD> data;
        size_t size;
        const int status = trobot_read(ptr_.get(), data.data(), data.size(), &size, detail::timeout_ms(timeout));
        if (status == TROBOT_AGAIN) return std::nullopt;
        detail::check(status);
        return std::vector<uint8_t>(data.begin(), data.begin() + size);
    }

    std::vector<uint8_t> read() const {
        for (;;) {
            if (auto data = read(std::chrono::milliseconds{UINT32_MAX})) return std::move(*data);
        }
    }

    template <class T>
    subscription<T> subscribe(const char *name, size_t depth = 1) const {
        return {subscribe(name, wire<T>::size, depth), ptr_, TROBOT_TX, name};
    }

    template <class T>
    subscription<T> observe(const char *name, size_t depth = 1) const {
        return {observe(name, wire<T>::size, depth), ptr_, TROBOT_RX, name};
    }

    template <class T>
    trobot::publisher<T> publisher(const char *name) const {
        return {publisher(name, wire<T>::size), name};
    }

    template <class T>
    uint32_t send(const char *name, const T &data) const {
        const auto generation = detail::validate<T>(ptr_.get(), TROBOT_RX, name);
        std::array<uint8_t, wire<T>::size> buf{};
        wire<T>::encode(data, buf);
        uint32_t request;
        detail::check(trobot_send_once(ptr_.get(), name, generation, buf.data(), buf.size(), &request));
        return request;
    }

    template <class T, class F> requires std::invocable<F &, const T &>
    size_t subscribe(const char *name, F callback, size_t depth = 1) {
        return watch<T>(TROBOT_TX, name, std::move(callback), depth);
    }

    template <class T, class F> requires std::invocable<F &, const T &>
    size_t observe(const char *name, F callback, size_t depth = 1) {
        return watch<T>(TROBOT_RX, name, std::move(callback), depth);
    }

    void unsubscribe(size_t id) { callbacks_.erase(id); }
    void on_connect(std::function<void()> fn) { connected_ = std::move(fn); }
    void on_disconnect(std::function<void()> fn) { disconnected_ = std::move(fn); }
    void on_write_failed(std::function<void(uint32_t)> fn) { write_failed_ = std::move(fn); }

    bool spin_once(std::chrono::milliseconds timeout = std::chrono::milliseconds{UINT32_MAX}) {
        size_t id;
        const int status = trobot_wait_ready(ptr_.get(), detail::timeout_ms(timeout), &id);
        if (status == TROBOT_AGAIN) return false;
        detail::check(status);
        if (id) {
            // 回调可以退订自己或关闭 Board。
            auto callback = callbacks_.at(id);
            return callback->dispatch();
        }
        const auto event = poll_event();
        if (!event) return false;
        if (event->kind == TROBOT_WRITE_FAILED) {
            if (!write_failed_) throw std::runtime_error("trobot write " + std::to_string(event->request) + " failed");
            write_failed_(event->request);
        } else {
            auto &fn = event->kind == TROBOT_ONLINE ? connected_ : disconnected_;
            if (fn) fn();
        }
        return true;
    }

    void spin() {
        while (ptr_) spin_once();
    }

    std::optional<trobot_event> poll_event() {
        trobot_event event;
        const int status = trobot_poll_event(ptr_.get(), &event);
        if (status == TROBOT_AGAIN) return std::nullopt;
        detail::check(status);
        return event;
    }

private:
    struct callback {
        virtual ~callback() = default;
        virtual bool dispatch() = 0;
    };

    template <class T, class F>
    size_t watch(int dir, const char *name, F fn, size_t depth) {
        struct listener final : callback {
            subscription<T> reader;
            F fn;

            listener(subscription<T> reader, F fn) : reader(std::move(reader)), fn(std::move(fn)) {}

            bool dispatch() override {
                auto frame = reader.try_sample();
                if (!frame) return false;
                std::invoke(fn, std::as_const(frame->data));
                return true;
            }
        };
        size_t id;
        raw_subscription raw(ptr_.get(), dir, name, wire<T>::size, depth, &id);
        subscription<T> reader(std::move(raw), ptr_, dir, name);
        callbacks_.emplace(id, std::make_shared<listener>(std::move(reader), std::move(fn)));
        return id;
    }

    std::unordered_map<size_t, std::shared_ptr<callback>> callbacks_;
    std::function<void()> connected_, disconnected_;
    std::function<void(uint32_t)> write_failed_;

    board(const char *target, decltype(&trobot_open) open) {
        trobot_board *out;
        detail::check(open(target, &out));
        ptr_.reset(out, trobot_board_close);
    }
    std::shared_ptr<trobot_board> ptr_;
};

}
