# Linux SDK 绑定

在 Linux 启动 [模拟板与 trobotd](../README.md#linux-多进程共享) 后，C、C++ 和 Python 程序可以同时读取轮速。三者共用 Rust SDK 构建的 `libtrobot.so`。绑定时 SDK 检查通道方向、名称和载荷长度。字段的顺序、类型和填充由应用与板端约定。

## Python

在主机仓库根目录运行一次 `./install.sh`，随后可以从任意目录 `import trobot`。[安装与卸载](../README.md#linux-安装与卸载)使用同一个 Python 环境。

启动模拟板与 `trobotd` 后，运行下例打印三帧时间戳和轮速 `(1.0, 2.0, 3.0, 4.0)`。

```sh
python3 - <<'PY'
import struct
import trobot

DRIVE = struct.Struct("<I4f")
with trobot.Board("chassis") as board, board.receiver(trobot.TX, "drive", DRIVE) as drive:
    for _ in range(3):
        frame = drive.sample()
        print(frame.generation, frame.host_mono_ns, frame.data[1:])
PY
```

也可用 `trobot.Board(uid="0034002E3438511535313039")`，传入设备列表显示的完整 UID。[Python 绑定](trobot.py) 接受以 `<` 开头的小端 `struct.Struct`，收发的值是元组。传入字节数时按原始字节收发，读回独立的 `bytes`。只取数据用 `recv()`，需要时间戳等信息用 `sample()`。两者都支持 `wait=False`，暂无数据返回 `None`。示例见 [ROS 2 适配节点](../examples/ros2/bridge.py)。

调试源码时，在仓库根目录构建动态库，临时指定模块和库的搜索路径。

```sh
cargo build --offline --locked --release --manifest-path bindings/Cargo.toml --target-dir target
PYTHONPATH=bindings LD_LIBRARY_PATH=target/release python3 -B -c 'import trobot; print(trobot.__file__)'
```

### 写入和观察

让 Writer 覆盖整个控制周期。以下代码在同一连接观察指令入队，模拟板终端的 `cmd seq=…` 表示板端实际收到。

```python
import struct
import trobot

CMD = struct.Struct("<3f")
with (
    trobot.Board("chassis") as board,
    board.sender("cmd", CMD) as writer,
    board.receiver(trobot.RX, "cmd", CMD) as observed,
    board.receiver(trobot.TX, "drive", struct.Struct("<I4f")) as drive,
):
    for vx in (1.0, 0.5, 0.0):
        request = writer.send((vx, 0.0, -0.5))
        print(request, observed.recv(), drive.sample().host_mono_ns)
```

## C++20

将下例保存为 `drive.cc`。在小端主机上，`trobot::fields` 按列出的顺序连续编解码定宽整数、`float`、`double` 及其 C 数组，跳过主机结构体的填充。模拟板的 `drive` 为 20 字节，`cmd` 为 12 字节。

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

template <>
struct trobot::wire<drive_t> : trobot::fields<drive_t, &drive_t::sample_us, &drive_t::speed> {};

template <>
struct trobot::wire<cmd_t> : trobot::fields<cmd_t, &cmd_t::vx, &cmd_t::vy, &cmd_t::rotate> {};

int main() {
    auto board = trobot::board::open_uid("0034002E3438511535313039");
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

`recv()` 返回业务值，`sample()` 还带有 `generation`、`host_mono_ns` 和 `skipped`。非阻塞的 `try_sample()` 在暂无数据时返回 `std::nullopt`。板端载荷含填充或需要自定义转换时，可直接特化 [`trobot::wire<T>`](trobot.hpp)，提供常量 `size` 和所需的静态函数 `T decode(std::span<const uint8_t, size>)`、`void encode(const T &, std::span<uint8_t, size>)`。编码时写满整个缓冲区。

## 原始字节和句柄

[C 接口](trobot.h) 返回状态码。读写时传入与绑定长度相同的缓冲区，尺寸错误返回 `TROBOT_SIZE`，读队列保留原样本。C++ 通过 `board.receiver(TROBOT_TX, "drive", 20)`、`board.sender("cmd", 12)` 绑定原始字节，读写用 `std::span` 借用缓冲区。析构时释放句柄，主动 `close()` 可检查释放结果。C++ 和 Python 的 `trobot::error`、`trobot.Error` 都通过 `code` 提供 C 状态码。

`send` 返回 `trobotd` 的入队请求号。每个 RX 通道由一个连接独占写入，同一连接的多个 Writer 共享权限。关闭最后一个 Writer 会撤销尚未提交的指令，已进入物理链路的帧会继续发送。需要确认送达时，由应用检查板端反馈。

每个进程分别打开设备，每个句柄须串行使用。Python 在 `fork` 后读写继承的句柄会抛出 `ValueError`。用 `with` 或显式 `close()` 等待释放确认。

默认按队列读取，`LATEST` 只保留最新值。`skipped` 统计该读者本地丢弃或覆盖的样本数，含离线时清空的未读样本。`host_mono_ns` 取自主机 `CLOCK_MONOTONIC`，TX 记收齐时间，RX 记入队时间。

长时间运行时，定期调用 `board.poll_event()` 直到为空。SDK 最多保留 256 条未读事件。可搭配非阻塞读在一个循环中处理数据和事件。写失败用 `generation` 和 `request` 定位。设备离线时阻塞读会等待，原设备恢复后匹配的读通道自动续订，Writer 需重新申请。`trobotd` 断开后重新打开设备和通道。
