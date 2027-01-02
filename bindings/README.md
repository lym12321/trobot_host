# Linux SDK

[安装并启动 trobotd](../README.md#快速开始) 后，用 `trobot channels --schema` 查看通道和字段。下例使用[模拟底盘](../docs/host.md#ros-2-模拟底盘)的轮速 `drive` 和速度指令 `cmd`。

## Python

```python
import trobot

with trobot.Board() as board:
    state = board.recv("drive", timeout=0.1)
    if state is not None:
        print(state.speed)
    board.send("cmd", vx=0, vy=0, rotate=0)
```

`Board()` 选择唯一在线的板。多板时用 `trobot.devices()` 查看设备，按名称 `Board("chassis")` 或 UID `Board(uid="0034002E3438511535313039")` 打开。

用 `board.channels()` 查通道，`board.stats()` 查统计。`board.schema("drive")` 返回 `{"sample_us": "u32", "speed": "f32[4]"}`。收发通道同名时指定 `direction="tx"` 或 `direction="rx"`。通道没有字段表时返回 `{}`。

第一次 `recv("drive")` 建立订阅，后续调用取最新的未读帧。超时返回 `None`，订阅继续生效。`timeout` 以秒计，从订阅建立后开始等数据。省略时一直等，传 0 立即检查。`board.unsubscribe("drive")` 关闭这个 Board 对 `drive` 的所有 TX 订阅。

`board.send()` 适合发完就退出的脚本。它等指令离开 `trobotd` 的设备队列再释放临时写权限。

### 持续收发

```python
import trobot

with trobot.Board("chassis") as board:
    drive = board.subscribe("drive", depth=8)
    cmd = board.publisher("cmd")
    observed = board.observe("cmd")

    for vx in (1.0, 0.5, 0.0):
        print(drive.recv().speed)
        cmd.publish(vx=vx, vy=0.0, rotate=-0.5)
        print(observed.recv().vx)
```

- `subscribe()` 接收板端数据，`observe()` 查看已入队的指令。每个订阅独立保留最近 `depth` 帧，默认 1，满时丢最旧的一帧。按到达顺序读取，也可以用 `for state in drive`。
- `drive.sample()` 返回 `data`、会话编号 `generation`、主机单调时钟时间戳 `host_mono_ns` 和累计丢帧数 `skipped`。和 `drive.recv()` 一样支持 `timeout`。
- `publisher()` 持有写权限，`publish()` 返回入队请求号。每个 RX 通道由一个连接独占，其他连接申请时收到 `trobot.BUSY`。板端是否执行，以板端反馈为准。
- 用 `drive.close()` 单独退订。退出 `with` 时 Board 释放全部句柄。最后一个发布者关闭时会撤销仍在设备队列里的指令。

### 回调

```python
import trobot

with trobot.Board() as board:
    board.subscribe("drive", lambda state: print(state.speed))
    board.on_disconnect(lambda: print(board.status))
    board.on_connect(lambda: print("连接已恢复"))
    board.on_write_failed(lambda request: print("发送失败", request))
    board.spin()
```

回调在调用 `spin()` 的线程依次执行。每个 Board 由一个线程分发，调用 `board.close()` 可退出。已有主循环时用 `board.spin_once(timeout=0.1)` 处理一条通知，超时返回 `False`。未注册写失败回调时，分发到写失败通知会抛出 `RuntimeError`。直接读取事件可用 `board.poll_event()`。[ROS 2 示例](../examples/ros2/bridge.py)

### 变长消息

板端用 `bridge::on_receive` 接收，用 `bridge::send` 发送。Python 直接传字节，首参为字符串时按通道名处理。

```python
with trobot.Board() as board:
    board.send(b"hello\x00")
    print(board.recv(timeout=1))
```

首次收发自动订阅，发送前就能接收回包。`board.recv()` 按到达顺序取一条 `bytes`，超时返回 `None`。同一块板的所有读者共享板端发出的消息。队列满时丢新消息，断线时清掉未读消息，重连后恢复订阅。

每条消息至少 1 B，USB Bulk 最多 2044 B，CDC 和 UART 最多 480 B。板端缺少接收回调时写入报 `NO_RECEIVER`。遇到 `RAW_UNSUPPORTED` 时更新 Bridge 固件和 `trobotd`。

### 具名通道的字段和字节

SDK 默认按板端字段表解码，数组返回元组。按字段名发送时要给出全部字段。板端省略字段表时读取结果为 `bytes`，只描述部分字段时可读出这些字段。两种情况下都可以用 `board.send("cmd", payload)` 发送完整字节串。

`subscribe()`、`observe()` 和 `publisher()` 可用 `size` 指定原始字节数或小端 `struct.Struct`。

```python
import struct
import trobot

with trobot.Board() as board:
    drive = board.subscribe("drive", size=struct.Struct("<I4f"))
    print(drive.recv())
    board.send("cmd", struct.pack("<3f", 0.0, 0.0, 0.0))
```

### 断线和恢复

应用和驱动一起启动时，用 `trobot.Board("chassis", timeout=5)` 等待服务和板子就绪。默认只尝试一次，`timeout=None` 持续等待。匹配到多块在线板时立即报错。首次连接失败或等待超时会抛出 `trobot.Error`，通过 `error.code` 查看原因。

`board.status` 返回 `online`、`offline`（板子离线）或 `disconnected`（无法连接 `trobotd`）。

板子上线后才创建通道时，可以在首次订阅前等它就绪。

```python
with trobot.Board("chassis", timeout=5) as board:
    if board.wait_channel("drive", timeout=5):
        print(board.recv("drive"))
```

`wait_channel` 默认等 TX，指定 `direction="rx"` 可等 RX。省略超时会持续等待，传 0 只查一次。通道就绪返回 `True`，超时返回 `False`。

断线后，已有订阅和回调自动等待原 UID、方向和名称对应的通道，其他通道继续收帧。按字段名读取时自动刷新字段表。长度改变会报 `trobot.INVALIDATED` 并关闭旧订阅。下次 `board.recv(name)` 重新查找通道，显式订阅需重新创建。

恢复后可继续用原来的发布者。收到新反馈后再调用 `publish()`，这时才重新申请写权限。旧指令不会重发。

## C++20

在小端主机上，可以直接绑定由定宽整数、`float`、`double` 和定长数值数组组成的无填充聚合结构体。SDK 在绑定和重连时核对板端字段表的长度、标量类型和偏移。同类型字段的顺序由双方约定。将下例保存为 `drive.cc`。

```cpp
#include "trobot.hpp"
#include <iostream>

struct drive_t {
    uint32_t sample_us;
    float speed[4];
};

struct cmd_t {
    float vx, vy, rotate;
};

int main() {
    trobot::board board;
    auto drive = board.subscribe<drive_t>("drive");
    auto cmd = board.publisher<cmd_t>("cmd");
    auto observed = board.observe<cmd_t>("cmd");
    cmd.publish({1.0f, 0.0f, -0.5f});
    std::cout << "vx=" << observed.recv().vx << '\n';
    for (int i = 0; i < 3; ++i) {
        auto frame = drive.sample();
        std::cout << frame.host_mono_ns << ' ' << frame.data.sample_us;
        for (float speed : frame.data.speed) std::cout << ' ' << speed;
        std::cout << '\n';
    }
}
```

```sh
cargo build --offline --locked --release --manifest-path bindings/Cargo.toml --target-dir target
g++ -std=c++20 -Ibindings drive.cc -Ltarget/release -ltrobot -o drive
LD_LIBRARY_PATH=target/release ./drive
```

`trobot::board board;` 选择唯一在线的板。多板时用 `trobot::board board("chassis");` 或 `trobot::board::open_uid("0034002E3438511535313039")`。`recv()` 返回业务值，`sample()` 还带有 `generation`、`host_mono_ns` 和 `skipped`。非阻塞的 `try_sample()` 在暂无数据时返回 `std::nullopt`。

旧固件缺少字段表，或需要跳过主机结构体中的填充时，可显式指定按小端连续排列的成员。将下列特化放在 `main` 前。

```cpp
template <>
struct trobot::wire<cmd_t> : trobot::fields<cmd_t, &cmd_t::vx, &cmd_t::vy, &cmd_t::rotate> {};
```

板端载荷含填充或需要自定义转换时，可直接特化 [`trobot::wire<T>`](trobot.hpp)，提供常量 `size` 和所需的静态函数 `T decode(std::span<const uint8_t, size>)`、`void encode(const T &, std::span<uint8_t, size>)`。编码时写满整个缓冲区。

用 `drive.try_sample_for(std::chrono::milliseconds{100})` 等待新样本，超时返回 `std::nullopt`。`board.status()` 返回 `trobot::connection` 的 `online`、`offline` 或 `disconnected`。

首次订阅前可调用 `board.wait_channel("drive", std::chrono::seconds{5})`，超时返回 `false`。等待 RX 时，第三个参数传 `TROBOT_RX`。

C++ 也支持回调。用 `auto id = board.subscribe<drive_t>("drive", on_drive)` 注册，调用 `board.spin()` 分发，`board.unsubscribe(id)` 退订。同步订阅用 `drive.close()` 关闭。句柄析构时自动释放。

## C 接口和原始字节

变长消息用 `board.write(bytes)` 和 `board.read()`。`board.read(100ms)` 超时返回 `std::nullopt`。C 接口用 `trobot_write` 和 `trobot_read`，接收缓冲区至少为 `TROBOT_MAX_PAYLOAD` 字节。

[C 接口](trobot.h) 返回状态码。具名通道的读写缓冲区长度须与通道一致，尺寸错误返回 `TROBOT_SIZE`，原样本保留。C++ 用 `board.subscribe("drive", 20)` 和 `board.publisher("cmd", 12)` 绑定原始字节，读写用 `std::span`。异常 `trobot::error` 的 `code` 对应 C 状态码。

每个进程分别打开设备，每个句柄串行操作。Python 在 `fork` 后读写继承的句柄会抛出 `ValueError`。长期运行的程序用 `spin()` 或 `poll_event()` 处理连接和写失败通知，SDK 最多保留 256 条未读事件。
