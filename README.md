# TRobot Host

用命令行或 Python 收发开发板数据。Linux 下由 `trobotd` 管理 USB 和串口设备，多个程序可以共享同一块板。

## 快速开始

### Linux 安装

安装需要 Cargo、Python 3、libusb 和 libudev。使用 Python 虚拟环境时，先激活环境。

```sh
git clone https://github.com/lym12321/trobot_host.git
cd trobot_host
./install.sh
```

脚本安装命令行工具和 Python SDK，启动 `trobotd` 用户服务并设为登录时自动启动。配置 USB 权限时会按需调用 `sudo`。若提示已加入 `plugdev` 组，重新登录后再连接开发板。

命令默认安装到 `~/.local/bin`，请将该目录加入 `PATH`。

### 连接开发板

用 USB 连接启用了 [Bridge](https://github.com/lym12321/tr_comp_bridge) 的开发板。

```sh
trobot list
trobot channels --schema
```

板名后显示 `online` 即已连接。通道由板端应用定义，只启用 Bridge 时通道列表为空。

## 收发数据

直接收发字节时，在一个终端运行 `trobot recv`，另一个终端运行 `trobot send 0100ff`。每行是一条十六进制消息。板端用 `bridge::on_receive` 接收，用 `bridge::send` 发送。

USB 直连时，`trobot --usb send 0100ff` 会同时打印板端在退订前发出的消息。

以底盘为例，板端通过 `drive`（TX）发布轮速，通过 `cmd`（RX）接收速度指令。使用时按通道列表替换名称和字段。

| 用途 | 命令 |
| --- | --- |
| 读取三帧轮速 | `trobot recv drive --count 3` |
| 发送零速度指令 | `trobot send cmd vx=0 vy=0 rotate=0` |
| 查看其他程序发出的指令 | `trobot observe cmd` |
| 测量轮速通道的接收速率 | `trobot bench drive` |
| 录制全部通道，按 Ctrl+C 结束 | `trobot record --all --output run.trlog` |
| 按字段查看录制内容 | `trobot replay run.trlog --schema` |

多板时，直接收发用 `trobot recv --board chassis` 和 `trobot send --board chassis 0100ff`。具名通道用 `板名/通道名`，如 `trobot recv chassis/drive`。板名相同时可换成 `trobot list` 列出的 UID。

通过 `trobotd` 运行 `recv`、`observe` 或 `record` 时，断线后会等待原板恢复。具名通道还会等待同名通道重新出现，录制时其他通道继续收帧。

## 应用开发

Python 的 `trobot.Board()` 自动选择唯一在线的开发板，也可用 `trobot.Board("chassis")` 指定板名。

```python
import trobot

with trobot.Board() as board:
    state = board.recv("drive")
    print(state.speed)
    board.send("cmd", vx=0, vy=0, rotate=0)
```

`board.recv("drive")` 首次读取时订阅，之后每次取最新的未读帧。用 `board.unsubscribe("drive")` 停止接收。

省略通道名即可直接收发字节。用 `board.send(b"hello")` 发送，`board.recv(timeout=1)` 按到达顺序取一条 `bytes`，超时返回 `None`。

板子上线后才创建通道时，先用 `board.wait_channel("drive", timeout=5)` 等待，超时返回 `False`。

用回调持续打印轮速。

```python
import trobot

with trobot.Board() as board:
    board.subscribe("drive", lambda state: print(state.speed))
    board.spin()
```

[Python 和 C/C++ SDK](bindings/README.md) · [Rust SDK](docs/host.md#sdk) · [ROS 2 示例](docs/host.md#ros-2-模拟底盘)

## 连接方式

`trobotd` 自动识别 TRobot 的 USB Bulk 和 CDC 接口。普通串口需在 `~/.config/trobot/devices.conf` 中指定，每行填写 `设备路径 波特率 [UID]`，如 `/dev/ttyUSB0 2000000`。修改后运行 `systemctl --user restart trobotd`。

测量 USB Bulk 双向带宽时，只连接一块板，并暂停 `trobotd`。

```sh
systemctl --user stop trobotd
trobot --usb bench
systemctl --user start trobotd
```

Windows 下用 `cargo run --features usb -- channels --schema` 直连 USB Bulk，需要 WinUSB 和 `libusb-1.0.dll`。串口用 `cargo run -- COM10`。

## 更新与卸载

在仓库目录中使用安装时的 Python 环境。

- `./install.sh --update` 快进拉取当前分支，重新安装并重启服务。安装本地源码直接运行 `./install.sh`。
- `./uninstall.sh` 停止并移除用户服务，卸载命令行工具和 Python SDK，保留串口配置和系统 USB 权限规则。
