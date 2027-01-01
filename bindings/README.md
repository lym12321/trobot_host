# Linux SDK 绑定

Python、C++20 和 C 通过同一个 `libtrobot.so` 连接 [`trobotd`](../README.md#linux-多进程共享)。用 `trobot channels --schema` 查看板端发布的 TX 通道、接收指令的 RX 通道及各自的字段。

## Python

在主机仓库根目录运行一次 [`./install.sh`](../README.md#linux-安装与卸载)，随后可以从任意目录 `import trobot`。启动 `trobotd`，接入一块运行示例固件的板。

```python
import trobot

with trobot.Board() as board:
    data = board.recv("test")
    print(data.a, data.b, data.c)
    board.send("rx_test", ctrl=123)
```

`Board()` 自动打开唯一在线的板。用 `trobot.devices()` 查看名称、UID、在线状态和连接方式。多板时用 `trobot.Board("chassis")` 指定名称，同名时用 `trobot.Board(uid="0034002E3438511535313039")` 指定 UID。打开后用 `board.channels()` 列出通道、方向和字节数，用 `board.stats()` 查看统计。

`board.recv(name)` 临时订阅并等待一帧。`board.recv(name, timeout=0.1)` 的超时只计算订阅成功后等待样本的时间。`board.send(name, **fields)` 申请写权限，等待指令离开设备队列再释放，适合发完即退出的脚本。需要确认执行结果时查看板端反馈。

### 等待反馈和排查断线

用[模拟底盘](../README.md#查看模拟板的通道)读取轮速时，可以用 `timeout` 指定等待样本的秒数。下例等待 100 毫秒，超时后查看当前连接状态。

```python
import trobot

with trobot.Board() as board:
    drive = board.receiver("drive", mode=trobot.LATEST)
    frame = drive.recv(timeout=0.1)
    if frame is None:
        print(board.status)
    else:
        print(frame.speed)
```

`board.status` 读取本地连接状态。在线时也可能暂时没有新样本。

| 状态 | 含义 | 查询或申请通道时的错误 |
| --- | --- | --- |
| `online` | 已连接目标板 | |
| `offline` | `trobotd` 可达，目标板离线 | `trobot.OFFLINE`（5） |
| `disconnected` | 无法连接 `trobotd` | `trobot.DISCONNECTED`（-3） |

首次打开时服务未启动，`Board()` 会直接抛出 `trobot.Error`，可用 `systemctl --user status trobotd` 查看服务状态。服务中断时，已打开的 `Board` 会自动重连。

### 持续收发

持续读取模拟底盘时，复用同一个读者。`receiver("drive")` 从板端目录取得长度，按字段表解码轮速。`sender` 持有写权限，`observe` 观察已入队的指令。`Board` 退出时自动关闭这些按字段绑定的通道。

```python
import trobot

with trobot.Board("chassis") as board:
    drive = board.receiver("drive")
    cmd = board.sender("cmd")
    observed = board.observe("cmd")

    for vx in (1.0, 0.5, 0.0):
        state = drive.recv()
        print(state.sample_us, state.speed)
        cmd.send(vx=vx, vy=0.0, rotate=-0.5)
        print(observed.recv().vx)
```

`board.receiver("drive")` 等同于 `board.receiver(trobot.TX, "drive")` 或 `board.subscribe("drive")`。默认按队列读取。只取最新一帧可用 `board.receiver("drive", mode=trobot.LATEST)` 或 `board.subscribe("drive", latest=True)`。观察指令也可以写成 `board.receiver(trobot.RX, "cmd")`。

`drive.recv()` 返回业务数据，数组字段为元组。`drive.sample()` 额外提供 `generation`、`host_mono_ns` 和 `skipped`，业务数据在 `sample.data` 中。两者默认等待新样本，支持 `timeout`。用 `wait=False` 或 `timeout=0` 立即检查，暂无样本时返回 `None`。[ROS 2 示例](../examples/ros2/bridge.py)

SDK 按会话缓存板端字段表。重连后，读者用新表解析首帧及后续样本。按名称发送时需给出全部字段，顺序任意。数组按长度传入序列，整数须在类型范围内，浮点数须为有限值。

### 手动指定布局

板端省略整张字段表时，`recv()` 返回 `bytes`。字段表不完整时可以读出列出的字段。以上两种情况都可以用 `board.send("cmd", payload)` 传入完整载荷。已知布局时，显式传入小端 `struct.Struct` 按元组收发，或传入字节数按原始字节收发。显式绑定的通道独立关闭。

```python
import struct
import trobot

with trobot.Board("chassis") as board:
    with board.receiver(trobot.TX, "drive", struct.Struct("<I4f")) as drive:
        print(drive.recv())
    board.send("cmd", struct.pack("<3f", 1.0, 0.0, -0.5))
```

调试源码时，在仓库根目录构建动态库，临时指定模块和库的搜索路径。

```sh
cargo build --offline --locked --release --manifest-path bindings/Cargo.toml --target-dir target
PYTHONPATH=bindings LD_LIBRARY_PATH=target/release python3 -B -c 'import trobot; print(trobot.__file__)'
```

## C++20

在小端主机上，可以直接绑定由定宽整数、`float`、`double` 和定长数值数组组成的无填充聚合结构体。SDK 在绑定和读通道重连时核对板端字段表的长度、标量类型和偏移。同类型字段的顺序由双方约定。将下例保存为 `drive.cc`。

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
    auto drive = board.receiver<drive_t>("drive", TROBOT_LATEST);
    auto cmd = board.sender<cmd_t>("cmd");
    auto observed = board.observer<cmd_t>("cmd");
    cmd.send({1.0f, 0.0f, -0.5f});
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

## 原始字节和句柄

[C 接口](trobot.h) 返回状态码。读写时传入与绑定长度相同的缓冲区，尺寸错误返回 `TROBOT_SIZE`，读队列保留原样本。C++ 通过 `board.receiver(TROBOT_TX, "drive", 20)`、`board.sender("cmd", 12)` 绑定原始字节，读写用 `std::span` 借用缓冲区。析构时释放句柄，主动 `close()` 可检查释放结果。C++ 和 Python 的 `trobot::error`、`trobot.Error` 都通过 `code` 提供 C 状态码。

持续写入时，`sender.send` 返回 `trobotd` 的入队请求号。每个 RX 通道由一个连接独占写入，同一连接的多个 Writer 共享权限。关闭最后一个 Writer 会撤销尚未提交的指令，已进入物理链路的帧会继续发送。需要确认送达时，由应用检查板端反馈。

每个进程分别打开设备，每个句柄须串行使用。Python 在 `fork` 后读写继承的句柄会抛出 `ValueError`。用 `with` 或显式 `close()` 等待释放确认。

默认按队列读取，`LATEST` 只保留最新值。`skipped` 统计该读者本地丢弃或覆盖的样本数，含离线时清空的未读样本。`host_mono_ns` 取自主机 `CLOCK_MONOTONIC`，TX 记收齐时间，RX 记入队时间。

设备掉线或 `trobotd` 重启后，继续使用原来的 `Board` 和读者。SDK 按首次打开的 UID 重连，自动续订名称、方向、长度一致的通道。阻塞读等待新样本，Python 的 `recv(wait=False)` 暂时返回 `None`。通道消失或长度改变时，原读者失效。

离线时原 Writer 失效。收到新反馈后用 `board.sender("cmd")` 重新申请写权限，只发送新指令。长时间运行时，定期调用 `board.poll_event()` 直到为空。SDK 最多保留 256 条未读事件。写失败用 `generation` 和 `request` 定位。
