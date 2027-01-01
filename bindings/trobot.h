#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct trobot_board trobot_board;
typedef struct trobot_receiver trobot_receiver;
typedef struct trobot_sender trobot_sender;

enum {
    TROBOT_OK = 0,
    TROBOT_INVALID = 1, TROBOT_NOT_FOUND = 2, TROBOT_AMBIGUOUS = 3, TROBOT_BUSY = 4,
    TROBOT_OFFLINE = 5, TROBOT_SIZE = 6, TROBOT_STALE = 7, TROBOT_NO_SCHEMA = 8,
    TROBOT_LIMIT = 9, TROBOT_IO = 10,
    TROBOT_AGAIN = -1, TROBOT_INVALIDATED = -2, TROBOT_DISCONNECTED = -3,
    TROBOT_PROTOCOL = -4, TROBOT_INTERNAL = -5
};

enum { TROBOT_TX = 0, TROBOT_RX = 1 };
enum { TROBOT_QUEUE = 0, TROBOT_LATEST = 1 };
enum { TROBOT_WENT_OFFLINE = 0, TROBOT_ONLINE = 1, TROBOT_WRITE_FAILED = 2 };

typedef struct {
    uint32_t generation;
    uint64_t host_mono_ns;
    uint64_t skipped;  // 本读者累计丢弃或覆盖的样本数。
} trobot_sample_info;

typedef struct {
    uint32_t kind, generation;
    uint32_t request, handle;  // 仅 TROBOT_WRITE_FAILED 使用。
} trobot_event;

// 返回 TROBOT_OK 时输出参数有效。错误字符串由库持有。
const char *trobot_error_string(int status);
// 回调在调用线程同步执行，字符串只在回调期间有效。旧版 daemon 的 transport 为空串。
typedef void (*trobot_device_fn)(void *ctx, const char *name, const char *uid, int online, const char *transport);
int trobot_devices(trobot_device_fn visit, void *ctx);
int trobot_open_single(trobot_board **out);
int trobot_open(const char *name, trobot_board **out);
int trobot_open_uid(const char *hex24, trobot_board **out);
// 本地查询。服务断开返回 TROBOT_DISCONNECTED，板子离线返回 TROBOT_OFFLINE。
int trobot_generation(const trobot_board *board, uint32_t *generation);

typedef void (*trobot_channel_fn)(void *ctx, int direction, const char *name, uint16_t size);
int trobot_channels(const trobot_board *board, trobot_channel_fn visit, void *ctx);

enum {
    TROBOT_U8 = 1, TROBOT_I8, TROBOT_U16, TROBOT_I16, TROBOT_U32, TROBOT_I32,
    TROBOT_U64, TROBOT_I64, TROBOT_F32, TROBOT_F64
};
// 仅在字段表完整通过校验后回调。无字段表时仍返回通道长度和会话编号。
typedef void (*trobot_field_fn)(void *ctx, const char *name, int type, uint16_t offset, uint16_t count);
int trobot_schema(const trobot_board *board, int direction, const char *name, trobot_field_fn visit,
                  void *ctx, uint16_t *size, uint32_t *generation);

typedef struct {
    uint32_t tx_accepted, tx_bytes, tx_rejected, tx_overwritten;
    uint32_t rx_accepted, rx_bytes, rx_invalid, sessions;
    uint64_t queue_drop, latest_overwrite, write_failed;
} trobot_stats;
int trobot_get_stats(const trobot_board *board, trobot_stats *out);

// 取出一条事件，暂无事件返回 TROBOT_AGAIN。
int trobot_poll_event(trobot_board *board, trobot_event *out);

// 方向从板端看。TX 订阅板端发布，RX 观察已入队的指令。size 为精确字节数。
int trobot_receiver_open(const trobot_board *board, int direction, const char *name,
                         size_t size, int mode, trobot_receiver **out);
// wait=1 等待数据，wait=0 暂无数据时返回 TROBOT_AGAIN。尺寸错误不消费样本。
int trobot_sample(trobot_receiver *receiver, uint8_t *data, size_t size,
                  trobot_sample_info *info, int wait);
// 最多等待 timeout_ms 毫秒。超时返回 TROBOT_AGAIN，0 表示立即检查。
int trobot_sample_for(trobot_receiver *receiver, uint8_t *data, size_t size,
                      trobot_sample_info *info, uint32_t timeout_ms);

int trobot_sender_open(const trobot_board *board, const char *name, size_t size, trobot_sender **out);
// 成功表示已在 trobotd 入队。最后一个 Writer 关闭时撤销尚未提交的指令。
int trobot_send(trobot_sender *sender, const uint8_t *data, size_t size, uint32_t *request);
// 使用 trobot_schema 返回的会话编号。等指令离开设备队列再释放临时 Writer。
int trobot_send_once(const trobot_board *board, const char *name, uint32_t generation,
                     const uint8_t *data, size_t size, uint32_t *request);

// 每个句柄串行操作。close 接受 NULL，返回后即使报错句柄也已释放。
int trobot_receiver_close(trobot_receiver *receiver);
int trobot_sender_close(trobot_sender *sender);
int trobot_board_close(trobot_board *board);

#ifdef __cplusplus
}
#endif
