# Linux 原始字节绑定

在 Linux 启动 [模拟板与 trobotd](../README.md#linux-多进程共享) 后，C、C++ 和 Python 程序可以同时读取轮速。三者共用 Rust SDK 构建的 `libtrobot.so`。在主机仓库根目录运行下列命令，Python 会打印三帧时间戳和轮速 `(1.0, 2.0, 3.0, 4.0)`。

```sh
cargo build --offline --locked --release --manifest-path bindings/Cargo.toml --target-dir target
PYTHONPATH=bindings LD_LIBRARY_PATH=target/release python3 -B - <<'PY'
import struct
import trobot

with trobot.Board("chassis") as board, board.receiver(trobot.TX, "drive", 20) as drive:
    for _ in range(3):
        frame = drive.sample()
        print(frame.generation, frame.host_mono_ns, struct.unpack_from("<4f", frame.data, 4))
PY
```

也可用 `trobot.Board(uid="0034002E3438511535313039")`，传入设备列表显示的完整 UID。[Python](trobot.py) 返回的 `data` 是独立的 `bytes`。非阻塞读用 `drive.sample(wait=False)`，暂无数据返回 `None`。

## 写入和观察

让 Writer 覆盖整个控制周期。以下代码在同一连接观察指令入队，模拟板终端的 `cmd seq=…` 表示板端实际收到。

```python
import struct
import trobot

with (
    trobot.Board("chassis") as board,
    board.sender("cmd", 12) as writer,
    board.receiver(trobot.RX, "cmd", 12) as observed,
    board.receiver(trobot.TX, "drive", 20) as drive,
):
    for vx in (1.0, 0.5, 0.0):
        request = writer.send(struct.pack("<3f", vx, 0.0, -0.5))
        print(request, observed.sample().data.hex(), drive.sample().host_mono_ns)
```

`send` 返回 `trobotd` 的入队请求号。每个 RX 通道由一个连接独占写入，同一连接的多个 Writer 共享权限。关闭最后一个 Writer 会撤销尚未提交的指令，已进入物理链路的帧会继续发送。需要确认送达时，由应用检查板端反馈。

## C 与 C++

[C 接口](trobot.h) 返回状态码。读写时传入与绑定长度相同的缓冲区，尺寸错误返回 `TROBOT_SIZE`，读队列保留原样本。[C++20](trobot.hpp) 用 `std::span` 借用缓冲区，析构时释放句柄，主动 `close()` 可检查释放结果。C++ 和 Python 的 `trobot::error`、`trobot.Error` 都通过 `code` 提供 C 状态码。

```cpp
#include "trobot.hpp"
#include <array>
#include <iostream>

int main() {
    auto board = trobot::board::open_uid("0034002E3438511535313039");
    auto drive = board.receiver(TROBOT_TX, "drive", 20, TROBOT_LATEST);
    std::array<uint8_t, 20> data;
    for (int i = 0; i < 3; ++i) {
        auto info = drive.sample(data);
        std::cout << info.generation << ' ' << info.host_mono_ns << ' ' << info.skipped << '\n';
    }
}
```

```sh
g++ -std=c++20 -Ibindings drive.cc -Ltarget/release -ltrobot -o drive
LD_LIBRARY_PATH=target/release ./drive
```

每个进程分别打开设备，每个句柄须串行使用。Python 在 `fork` 后读写继承的句柄会抛出 `ValueError`。用 `with` 或显式 `close()` 等待释放确认。

默认按队列读取，`LATEST` 只保留最新值。`skipped` 统计该读者本地丢弃或覆盖的样本数，含离线时清空的未读样本。`host_mono_ns` 取自主机 `CLOCK_MONOTONIC`，TX 记收齐时间，RX 记入队时间。

长时间运行时，定期调用 `board.poll_event()` 直到为空。SDK 最多保留 256 条未读事件。可搭配非阻塞读 `try_sample(data)` 或 `sample(wait=False)` 在一个循环中处理数据和事件。写失败用 `generation` 和 `request` 定位。设备离线时阻塞读会等待，原设备恢复后匹配的读通道自动续订，Writer 需重新申请。`trobotd` 断开后重新打开设备和通道。
