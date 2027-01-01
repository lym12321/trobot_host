# TRobot Host

Linux 和 Windows 可直连 TRobot Bridge。Linux 上还可通过 `trobotd` 让 Rust、C、C++ 和 Python 程序共享设备。[主机协议](docs/host.md) · [C、C++ 和 Python 示例](bindings/README.md) · [ROS 2 示例](#ros-2-模拟底盘)

## Linux 上查看已连接的板

使用 TRobot 示例固件时，先在固件仓库[添加可选的 Bridge 组件](https://github.com/lym12321/trobot/blob/dev/readme.md#可选组件)，重新构建并烧录。首次连接先[配置 USB 权限](#linux-usb-权限)。启动 [`trobotd` 用户服务](#安装用户服务) 后，插入板子查看通道和三帧 `test` 数据。

```sh
trobot list
trobot channels --schema
trobot echo test --count 3
```

只有一块板在线时，`channels`、`stats`、`echo`、`observe`、`send`、`record` 和通道测速都可以省略板名。多板时指定目标，例如 `trobot stats board` 或 `trobot echo board/test`。两块在线板重名时用[完整 UID](#多板并接)。

运行一次 [`./install.sh`](#linux-安装与卸载) 后，Python 可以直接按板端字段名收发。

```python
import trobot

with trobot.Board() as board:
    data = board.recv("test")
    print(data.a, data.b, data.c)
    board.send("rx_test", ctrl=123)
```

持续收发时，用 `board.subscribe("test")` 和 `board.sender("rx_test")` 各绑定一次，循环内调用 `recv()` 和 `send(ctrl=...)`。[多板选择、订阅和写入示例](bindings/README.md#python)

## 调试当前固件

示例固件默认通过 USB Bulk 发布 `test`。Linux 上首次连接先检查 [USB 权限](#linux-usb-权限)，常驻运行见[安装用户服务](#安装用户服务)。直接调试时先停掉占用接口的服务，只连接一块目标板。Linux 默认编入 USB 支持，Windows 用 `--features usb`，运行环境见[实板直连](#实板直连)。

```sh
cargo run --features usb -- --usb
cargo run --features usb -- --usb echo test
cargo run --features usb -- --usb send rx_test ctrl=123
```

第一条命令显示板名、UID 和通道，列出 `test` 的三个 `f32` 字段和 `rx_test` 的 `i32` 字段 `ctrl`。第二条在 IMU 校准完成后持续打印 `a`、`b`、`c`。加 `--count 3` 只看三帧，加 `--raw` 查看十六进制载荷。按 Ctrl+C 退订并释放设备，再运行第三条命令发送一次指令。

直连的 `send` 在写入前后查询统计。同一会话的接收计数恰好增加 1 时，打印 `rx_test  4 B  rx_accepted=…`。若提示 `unconfirmed`，指令可能已到板，先查看板端反馈。CLI 只重试统计查询，每条业务指令只发一次。

直连时可以省略板名。需要核对设备时，写 `echo board/test`，也可以把 `board` 换成 24 位十六进制 UID。构建后可直接运行 CLI。

```sh
./target/debug/trobot --usb echo test --count 3
./target/debug/trobot --usb stats
```

固件端口由 CMake 的 `TROBOT_BRIDGE_PORT` 选择。已有构建目录会保留上一次的值，切回 Bulk 用 `-DTROBOT_BRIDGE_PORT=USB`。选 `CDC` 时使用 CDC 0，选 `UART7` 时将 USB 转串口适配器的 TX、RX 交叉连接并共地，波特率为 2000000。直连 CLI 把 `--usb` 换成实际路径，如 `COM10` 或 `/dev/ttyUSB0`。

串口直连先用 2 Mbaud 握手，驱动拒绝该速率或握手超时时再试 115200。需要固定波特率时用 `cargo run -- COM10 --baud 2000000 echo test`。也可用 `--serial COM10` 指定端口。CDC 选对应的虚拟串口。

## 测链路带宽

普通应用启动后，直连执行 `trobot --usb bench`。默认先测板到主机的 `stream`，再测主机到板的 `sink`，每个方向 5 秒。看两行 `payload_Mbps` 获取有效吞吐，用 `sequence_missing` 和 `unaccepted` 核对缺帧和未确认的写入。

```sh
cargo run --release -- COM10 bench
cargo run --release --features usb -- --usb bench
```

第一条命令适用 UART 和 CDC，第二条适用 Bulk。

- 加 `--seconds N` 指定每个方向的秒数，Ctrl+C 提前结束。单测板到主机用 `bench stream`，单测主机到板用 `bench --upload`。
- 测实际 TX 通道用 `trobot COM10 bench test`。若应用注册了 `stream`，`bench stream` 也优先测该通道。Linux 上端口由 `trobotd` 持有时，用 `trobot bench board/test` 测经 daemon 到 SDK 读者的速率。
- 主动压测由直连 CLI 发起。Bridge 收到 `BENCH` 后用空闲发送块分批发包，每批最多 32 帧。载荷取握手上限，当前 UART 和 CDC 为 480 B，Bulk 为 2044 B。测速用临时 ID，目录和 `record --all` 只包含业务通道。
- 旧版普通固件会拒绝请求。CLI 仍支持板名为 `bench`、仅有等长 `stream` 和 `sink` 的旧专用固件。

| 输出 | 计量范围 |
|---|---|
| `frames`、`fps`、`payload_Bps`、`payload_Mbps` | 完整帧数、帧率、每秒有效字节和十进制 Mbit/s。接收时最多等 10 秒，以首帧为预热，从下一帧开始计数，按主机单调时钟计时 |
| `stream_Bps` | 直连时从预热帧末尾到窗口内最后一条有效帧末尾，解码器消耗的全部字节除以窗口时长。串口含 COBS、CRC 和分隔符，Bulk 含 4 B 头。计入中间的 BENCH 回复和损坏段，物理总线开销另计 |
| `sequence_missing`、`duplicate_or_late` | 测速帧的前 4 B 为小端序号。分别统计相邻样本间的缺号和重复或迟到帧，无法发现尾部静默丢失 |
| `device_tx_*` | 从启动接收前到停止后两次 STATS 的整板增量，含预热、排空和其他通道。`rejected` 表示发送块放不下，`overwritten` 表示 latest 覆盖 |
| `queue_drop`、`sdk_skipped` | 共享模式中该连接在 daemon 丢弃的样本和该 SDK 读者丢弃的样本。序号缺口可能已包含这些丢弃 |
| `sent`、`unaccepted`、`device_rx_invalid` | 下行每批合并写入 16 帧，串口每次写入最多 4 KiB。每批后查 STATS，速率按 MCU 实收有效载荷计算，耗时含查询和末批排空。分别列出主机发送数、发送数与实收数之差、整板无效帧增量 |

2 Mbaud、8N1 理论单向上限为 200000 B/s。压测串口帧为 488 B，连续发送时有效载荷上限约 196721 B/s，批次间的管理往返会降低实测速率。CDC 的波特率设置不能用来推导 USB 带宽。仿真可核对字节、序号和计数，实板连续吞吐需用实际适配器测量。

## 实板直连

按固件传给 `bridge::init` 的传输方式选入口。`discover` 打印设备名、UID、载荷上限和通道，`--schema` 追加字段。`exchange` 需要板端持续发布 `drive`（20 B），它会向 `cmd`（12 B）发送一次 `(1, 0, -0.5)`，收到三帧轮速后退订并打印统计。

**USB Bulk**　Windows 需要 WinUSB 驱动，将与程序架构一致的 `libusb-1.0.dll` 放在可执行文件旁或系统可搜索的路径中。Linux 需要 `libusb-1.0.so.0` 和接口访问权限。

```sh
cargo run --offline --locked --features usb --example discover -- --usb --schema
cargo run --offline --locked --features usb --example exchange -- --usb
```

内部开发固件的 USB 标识为 `0304:2333`，厂商名为 `RoboMaster 304`，产品名为 `trobot`。上位机兼容旧固件 `0483:5741`。升级时先更新上位机和 Linux 权限规则，再烧录固件。

`--usb` 从这两种设备的活动配置中选择唯一的 vendor 接口和双向 Bulk 端点。匹配到多个设备或接口时会报错。每次打开都重置该接口的流，直连调试时由一个进程独占。

**UART 或 CDC**　两个示例和 CLI 使用相同的握手流程。需要固定速率时在端口后加 `--baud 2000000` 或 `--baud 115200`。

```powershell
cargo run --example discover -- COM10 --schema
cargo run --example exchange -- COM10
```

## 查看模拟板的通道

先按 TRobot 的 `components/bridge/README.md` 启动 Linux 模拟板。在本仓库根目录运行下面的命令，把路径换成模拟板打印的虚拟串口。

```sh
cargo run --offline --locked --example discover -- /dev/pts/2
```

```text
chassis  0034002E3438511535313039  480 B
TX 1  drive  20 B
RX 1  cmd  12 B
```

方向从板端看。板端发布 `drive`，接收 `cmd`。两个方向独立编号，每次握手重新查询。

要查看字段，在命令末尾加 `--schema`。

```sh
cargo run --offline --locked --example discover -- /dev/pts/2 --schema
```

```text
chassis  0034002E3438511535313039  480 B
TX 1  drive  20 B
  +0  sample_us  u32
  +4  speed  f32[4]
RX 1  cmd  12 B
  +0  vx  f32
  +4  vy  f32
  +8  rotate  f32
```

`+4` 表示从载荷起点偏移 4 字节。旧模拟板的 `cmd` 若显示 `NO_SCHEMA`，重新编译新版模拟板即可按字段名发送。

## 双向收发

按字段发送时，列出全部字段，每个字段写一次，数组用逗号分隔，例如 `xy=-2,4660`。CLI 按字段偏移和类型编码，检查整数范围、浮点数是否有限以及数组长度。字段表省略了成员或填充字节时，用 `--raw` 给出整个载荷的十六进制字节串。

下列两条命令任选一条。模拟板终端会打印 `vx=1 vy=0 rotate=-0.5`。

```sh
cargo run -- /dev/pts/2 send cmd vx=1 vy=0 rotate=-0.5
cargo run -- /dev/pts/2 send cmd --raw 0000803f00000000000000bf
```

用模拟板打印的 PTY 运行 [exchange](examples/exchange.rs)。示例按方向、名称和长度绑定通道，订阅 `drive`，收到确认后向 `cmd` 发送一次 `(1, 0, -0.5)`。收到三帧轮速后退订并查询 `STATS`。

```sh
cargo run --offline --locked --example exchange -- /dev/pts/2
```

主机显示采样时间、四个固定轮速和模拟板启动以来的累计统计。可在模拟板终端核对收到的指令。

```text
cmd seq=1 ms=6 vx=1 vy=0 rotate=-0.5
```

每次握手后首条指令的序号为 1。`ms` 和 `sample_us` 都从模拟板启动时算起，单位分别为毫秒和微秒。

## Linux USB 权限

首次使用 USB Bulk 或遇到 `libusb open: -3` 时，用运行 `trobotd` 或直连工具的账号，在仓库根目录执行一次。

```sh
sudo ./udev/install.sh
```

[安装脚本](udev/install.sh)会安装并重载[权限规则](udev/99-trobot.rules)，对已连接的新旧 TRobot 板立即应用。可以在接板前安装，也可以重复运行。

脚本按需创建 `plugdev` 组，并将调用 `sudo` 的账号加入该组。首次加入后按提示重新登录。启用 linger 的用户服务可通过重启主机获得新组权限。

用普通账号运行 `trobot --usb list`，由 `trobotd` 管理时运行 `trobot list`。看到板名和 UID 即可。

## Linux 安装与卸载

在上位机仓库根目录用普通账号运行 [install.sh](install.sh)。需要 Cargo 和 Python 3。安装后可以在任意目录使用 `trobot`、`trobotd` 和 [Python SDK](bindings/README.md#python)。

```sh
./install.sh
python3 -c 'import trobot; print(trobot.__file__)'
```

脚本通过 Cargo 将两个程序安装到 `~/.local/bin`。若设置了 `CARGO_INSTALL_ROOT`，则使用 `$CARGO_INSTALL_ROOT/bin`。请将对应目录加入 `PATH`。下方的 systemd 单元使用默认路径。

Python 模块和 `libtrobot.so` 一起装到当前 `python3` 的用户包目录。若已激活虚拟环境，SDK 装入该环境。

若曾按旧版说明手动复制程序到 `~/.local/bin`，首次安装可能提示 `binary ... already exists`。确认同名文件都是旧版 TRobot 程序后，先运行一次 `cargo install --locked --path . --root ~/.local --force`，再运行脚本。

更新时重新运行 `./install.sh`。已启动的用户服务用 `systemctl --user restart trobotd` 切换到新版本。

卸载前若启用了下方的用户服务，先执行 `systemctl --user disable --now trobotd`，删除 `~/.config/systemd/user/trobotd.service`，再执行 `systemctl --user daemon-reload`。在安装时的环境里运行 [uninstall.sh](uninstall.sh) 卸载两个程序和 Python SDK。

```sh
./uninstall.sh
```

## 安装用户服务

[安装上位机](#linux-安装与卸载)后，用同一用户运行 `trobotd` 和客户端。`trobotd` 依赖 `libusb-1.0.so.0` 和 `libudev.so.1`。服务和前台调试共用一个可执行文件，同一个运行目录只允许一个实例。服务用户需要对[目标 USB 设备](#linux-usb-权限)和串口有读写权限。在仓库根目录安装 [systemd 用户单元](systemd/trobotd.service)。

```sh
install -Dm644 systemd/trobotd.service ~/.config/systemd/user/trobotd.service
systemctl --user daemon-reload
systemctl --user enable --now trobotd
~/.local/bin/trobot list
```

需要无人登录时随系统启动，可为服务用户执行 `loginctl enable-linger "$USER"`。查看日志用 `journalctl --user -u trobotd -f`。前台调试或直连压测前执行 `systemctl --user stop trobotd`，调试结束运行 `systemctl --user start trobotd`。

### 自动发现和串口配置

无参数启动时，`trobotd` 先检查已连接的板，之后由 udev 热插拔事件触发发现。按[支持的 VID/PID](#实板直连)、接口名 `trobot bridge` 和接口类型自动接入多块 Bulk 和 CDC 板。普通串口只打开显式指定的路径。缺少接口名的旧 CDC 固件按串口路径配置。

可选配置文件为 `$XDG_CONFIG_HOME/trobot/devices.conf`，默认 `~/.config/trobot/devices.conf`。每行依次填写设备绝对路径、波特率和可选的 24 位十六进制 UID。用 `trobot list` 读取实际 UID。建议使用稳定的设备链接。

```text
# 路径                                波特率    UID
/dev/serial/by-id/usb-chassis-if00    2000000  123456789ABCDEF013579BDF
/dev/serial/by-id/usb-gimbal-if00     115200
```

显式配置的路径优先。指定 UID 时只接受该板，省略时在本次进程内锁定首次成功连接的 UID。修改配置后运行 `systemctl --user restart trobotd`。前台运行 `trobotd --config FILE` 可指定配置文件，保留 USB 自动发现。

## Linux 多进程共享

在同一 Linux 用户会话中打开三个终端，分别进入本仓库根目录。第一个终端用模拟板打印的 PTY 或实板串口启动 [trobotd](src/bin/trobotd/server.rs)。

```sh
cargo run --offline --locked --bin trobotd -- /dev/pts/2
```

连接自动识别的 USB 板时，前台启动只需运行下列命令。

```sh
cargo run --offline --locked --bin trobotd
```

下面的示例使用模拟板。看到 `chassis online` 后，在第二个终端启动[观察端](examples/peer.rs)。

```sh
cargo run --offline --locked --example peer -- watch
```

等 `drive` 开始刷新，在第三个终端启动控制端。

```sh
cargo run --offline --locked --example peer -- control
```

两个进程共享一次 `drive` 订阅。控制端独占 `cmd`，发送一次指令，收到三帧轮速后退出。观察端继续显示轮速。观察端的 `cmd` 表示指令已在主机入队，模拟板终端的 `cmd seq=…` 表示板端已收到。

观察端运行期间，可以在第三个终端通过 `trobotd` 查看设备、通道和字段。

```sh
cargo run --offline --locked --example discover -- --daemon --schema
```

去掉 `--schema` 只读本次握手的目录。首行的 `generation` 是当前会话编号。设备离线时显示 `offline`。

控制端退出后，也可以在第三个终端发送一条指令。下面两行分别对应当前示例固件和模拟板，按实际设备选一行。

```sh
cargo run -- send board/rx_test ctrl=123
cargo run -- send chassis/cmd vx=1 vy=0 rotate=-0.5
```

共享模式的 `send` 临时申请该 RX 通道的写权限，已有写入者时提示 `writer busy`。看到 `submitted request=…` 表示 daemon 已将指令提交给传输层。执行结果需查看板端反馈。用 Ctrl+C 依次停止观察端和 `trobotd`。设备释放后可再次运行直连示例。

## ROS 2 模拟底盘

在 ROS 2 Jazzy 上运行两个 Python 节点。控制节点收到四轮速度 `[1, 2, 3, 4]` 后发一条速度指令，模拟板终端会打印 `vx=1 vy=0 rotate=-0.5`。

先为 ROS 2 使用的 Python [安装 SDK](#linux-安装与卸载)，再按 [Linux 多进程共享](#linux-多进程共享) 启动 PTY 模拟板和 `trobotd`。用 `trobot channels chassis --schema` 确认 `cmd` 列出了 `vx`、`vy`、`rotate`。在上位机仓库根目录打开一个终端，启动[适配节点](examples/ros2/bridge.py)。

```sh
source /opt/ros/jazzy/setup.bash
python3 examples/ros2/bridge.py
```

看到 `chassis ready` 后，在另一个终端运行[控制节点](examples/ros2/control.py)。

```sh
source /opt/ros/jazzy/setup.bash
python3 examples/ros2/control.py
```

适配节点绑定模拟板的 UID，把 `drive` 的轮速发布到 `/trobot_demo/joint_states`，将 `/trobot_demo/cmd_vel` 的 `Twist` 写入 `cmd`。模拟板掉线或 `trobotd` 重启后，节点等到原板的新轮速再申请写权限，等待期间丢弃收到的指令。按 Ctrl+C 停止适配节点。

## 多板并接

手动传入端口或 `--usb` 时仅使用命令行指定的连接。`--usb` 选择所有匹配的 Bulk 接口，兼容旧固件。`--baud` 只作用于前一个串口，省略时为 115200。下例同时接入指定 CDC、2 Mbaud 的 UART 和多块 Bulk 板。

```sh
cargo run --offline --locked --bin trobotd -- /dev/ttyACM0 /dev/ttyUSB0 --baud 2000000 --usb
```

`trobot list` 列出在线设备和仍有客户端等待重连的离线设备。最后一个客户端退出后，离线记录随即释放。显式指定路径的连接显示为 `serial`。每块板独立管理订阅和写权限，两块板上的 `cmd` 可以分别由不同进程控制。仅在线设备参与重名判断。在线板重名时，用目标板的完整 UID 替换示例值。

```sh
./target/debug/trobot list
./target/debug/trobot echo 0034002E3438511535313039/drive --count 3
```

自动发现的 USB 板换口后按 UID 恢复读订阅和观察。断开时撤销写权限和待发指令，控制端需重新申请 Writer。两个连接报告相同 UID 时保留先上线的连接。手动指定的串口换板后需重启 `trobotd`，配置中写有 UID 时需一并更新。

## Linux 观察与录制

用 `cargo build --bins` 构建 CLI 和 daemon。启动用户服务或在一个终端运行 `./target/debug/trobotd`，等 `board online` 后，在另一个终端录制。按 Ctrl+C 结束后，运行第二条命令回放。通过同一个 daemon 发往 `rx_test` 的指令会和 `test` 一起保存。

```sh
./target/debug/trobot record board tx:test rx:rx_test --output board.trlog
./target/debug/trobot replay board.trlog
```

模拟板用 `./target/debug/trobotd /dev/pts/2` 启动，换成实际设备路径。以下命令使用模拟板的 `chassis`、`drive` 和 `cmd`。

```sh
./target/debug/trobot list
./target/debug/trobot channels chassis --schema
./target/debug/trobot echo chassis/drive --count 3
./target/debug/trobot stats chassis
./target/debug/trobot observe chassis/cmd --raw
```

`observe` 等待其他进程写入。可在另一个终端运行 `cargo run --offline --locked --example peer -- control`。每行依次为通道名、主机单调时钟纳秒数、字段或原始字节。TX 的时间取自收齐消息时，RX 的时间取自指令进入 daemon 队列时。指令是否到达设备需看板端反馈。

```sh
./target/debug/trobot record chassis tx:drive rx:cmd --output run.trlog --count 100
./target/debug/trobot replay run.trlog
./target/debug/trobot record chassis --all
```

`--all` 订阅全部 TX 并观察全部 RX。省略 `--output` 时文件名为 `设备-时间戳.trlog`，遇到同名文件会报错。`--count` 只计所选通道的样本。达到上限或按 Ctrl+C 时，录制器会等已记录的指令离开设备写队列，写完相关失败事件再关闭文件。

Linux 和 Windows 都可用 `replay` 离线查看目录、原始样本、事件与统计。例如，另一个进程向 `cmd` 发送指令，USB 写入中途掉线，回放会显示以下记录。

```text
RX queued 1 301556718654 cmd 0b0000000000000007000000
event 301571948730 write_failed 1 3 1 cmd 301556718654
event 301572535908 state 2 false
end 1
```

`write_failed` 最后一项是原指令的入队时间。用会话 `1`、通道 `cmd` 和时间 `301556718654` 找到对应的载荷。旧版 `trobotd` 只支持观察入队，录制时会提示并写入 `rx_failures_unavailable`。文件损坏时先输出完整记录，再报告出错位置。[文件格式和统计范围](docs/host.md#recorder)

## Rust SDK

[peer](examples/peer.rs) 用 `trobot::wire!` 按声明顺序编解码多字段载荷。定宽整数、浮点数和定长数值数组可以直接作为通道类型。

```rust
use trobot_protocol::trobot;

trobot::wire! {
    struct Drive {
        sample_us: u32,
        speed: [f32; 4],
    }
}

let board = trobot::open_single().await?;
let mut drive = board.receiver::<Drive>("drive").await?;
if let Some(state) = drive.recv().await? {
    println!("{} us  {:?}", state.sample_us, state.speed);
}
drive.close().await?;
```

同一个 `Board` 上的读写和查询共用一条连接。设备掉线或 `trobotd` 重启后，SDK 按原 UID 自动恢复连接和匹配的读通道。写权限需要重新申请。队列策略、状态通知和关闭时序见 [SDK 说明](docs/host.md#sdk)。

## 协议库

`trobot-protocol` 使用 Rust 2024 和标准库。

- [device](src/device.rs) 编解码 USB 设备消息、串口帧和管理消息头。串口使用 COBS 和 CRC-16/MCRF4XX。
- [discovery](src/device/discovery.rs) 校验握手回复并查询通道目录。取得目录后，`Discovery::schema` 按需查询字段，`subscription` 开关订阅，`stats` 读取统计。字段全部通过校验后才返回，查询失败时仍可使用原始通道。
- [ipc](src/ipc.rs) 支持设备列表、按名称或 UID 打开设备、通道和字段查询、订阅、观察、申请写权限、写入、释放句柄和读取统计。客户端通过 `$XDG_RUNTIME_DIR/trobot/trobotd.sock` 连接。

`peer` 和 `discover --daemon` 都通过 [SDK](src/trobot.rs) 访问 `trobotd`。[Linux 串口](src/device/serial.rs) 和 [Windows 串口](src/device/windows.rs) 使用 8N1、无流控。USB Bulk 通过系统 libusb 收发数据。

```sh
cargo build --offline --locked
```

设备协议 v1 和固定向量由 `tr_comp_bridge` 维护。在 TRobot 的 `components/bridge` 目录核对向量版本。

```sh
git hash-object docs/vectors.json
# dc495d530b7a694bc915740d6e0d0ad45cc1cff8
```
