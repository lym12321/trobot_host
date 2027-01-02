# TRobot Bridge 主机与 Linux trobotd

## 进程模型

Linux 上一个用户会话启动一个 Rust daemon，可同时接入多个 USB Bulk、CDC 和显式指定的串口。多进程模式下只有 daemon 打开设备。同一轮 `poll` 处理所有端口和客户端，每个端口独立维护通道映射、订阅、Writer 和写队列。客户端独立排队，录制程序在自己的进程内写文件。Windows 和 Linux 的直连调试命令由一个进程独占设备。

| 组件 | 职责与边界 |
|---|---|
| device 模块 | USB 描述符匹配、串口配置、传输恢复、通道发现与直连调试 |
| daemon | 设备别名与 UID 解析、订阅合并、Writer 排他、观察分发、计数 |
| ipc | Linux 本地帧编解码与错误码，禁止直接发送 Rust 内存布局 |
| trobot | Rust SDK，连接、句柄生命周期、原始字节和类型化访问 |
| cli、recorder | 正常客户端。Recorder 进程退出不影响设备和控制程序 |

Linux [自动挂载](../src/bin/trobotd/mount.rs) 启动时先订阅 udev 的 USB 和 tty 事件，再扫描 sysfs。主循环将同批添加、移除和变更事件合并成一次检查。打开、握手或通信失败后，daemon 等一秒重试。显式串口路径缺失时只重查配置的路径。udev 监听不可用时会记录原因，恢复每秒检查 USB 接口。

自动识别要求 VID/PID 为 `0304:2333` 或旧固件的 `0483:5741`，且接口名为 `trobot bridge`。Bulk 用总线号、设备地址和接口号定位，libusb 再核对设备、接口类型和端点。CDC 只解析已识别的 ACM 控制接口下的 tty，打开前和配置前都核对设备号与接口标识。串口配置见[连接方式](../README.md#连接方式)。

Linux 和 Windows 共用 [USB 直连](../src/device/usb.rs)。Linux 用 `--usb` 直连，Windows 启用 `usb` 特性后默认直连 USB Bulk。直连时扫描上述两种 VID/PID 的活动配置，匹配类、子类、协议为 `ff/00/00`、备用设置 0、恰有一对 Bulk IN/OUT 的接口。只独占唯一匹配项。一个 CDC 加 WinUSB 的默认组合对应接口 2、OUT 05、IN 84。

首次打开、重连或失步后，等旧的 Bulk 请求全部完成或取消，清空本地接收缓存。按设备协议 v1 重置该接口，每一步都要检查结果。

1. 发送 EP0 vendor OUT 请求，`bmRequestType=0x41`、`bRequest=0x52`、`wValue=0`、`wIndex=接口号`、`wLength=0`。
2. 依次对 Bulk OUT、Bulk IN 调用 `libusb_clear_halt()`，同步两端的数据切换位。
3. 使用新 nonce 发送 HELLO。重置或握手失败时保持离线，下一次从流重置开始。

`trobotd` 为每个 Bulk 接口打开一个 libusb 句柄。[收发线程](../src/bin/trobotd/usb.rs)分别处理 IN 和 OUT，主循环通过 `poll` 接收完成事件。管理请求的发送完成事件排在对应回复之前。

直连和 `trobotd` 每次读取最多 2048 B。读满后预挂 4 个 IN 请求，短包后按提交顺序排空预读，忽略零长度包。`trobotd` 收到数据就转发，空闲时每 50 ms 检查一次退出条件，保留在途请求。完成队列最多 16 项，满时暂停提交。长度超限或已知 ID 长度错误会终止会话。

设备写队列按 64 KiB 编码上限容纳 32 条 USB 或 128 条串口命令。USB 同时只向工作线程交出一帧。关闭句柄或断开连接时撤销尚未取走的命令。已取走的 OUT 等传输完成，失败时设备离线并向仍连接的写入方报告 `WRITE_FAILED`。重连使用新的工作线程和解码器。

普通串口只打开指定端口，独占后配置 8N1，关闭软硬件流控。直连的 `Port::open` 先用 2 Mbaud，驱动拒绝该速率或 HELLO 超时后以 115200 重新打开。每次打开都清空输入，先发一个 `00` 结束对端残帧，再发送带新 nonce 的 HELLO。握手成功后，目录查询失败会直接报错。`--baud` 和 `Port::open_at` 固定使用指定速率。`trobotd` 默认使用 115200，连接 2 Mbaud 的 UART 时指定 `--baud 2000000`。

Windows 串口直连用 Win32 COM 口，读写超时 500 ms。Linux 设 raw 模式和 `CLOCAL | CREAD`，直连阻塞读使用 `VMIN=0`、`VTIME=5`。daemon 用 `poll` 等待非阻塞串口就绪，管理请求超时 500 ms。直连 `echo` 等待首帧或低频样本时允许连续空闲。

## 上位机组件如何协作

Linux 上每个需要访问板子的进程通过 SDK 打开设备。同一进程内复用一个 `Board`，按 UID 绑定，使用通道名、方向和载荷长度查找句柄。Rust 直接使用 SDK，C、C++ 和 Python 通过 `libtrobot.so` 使用同一套 IPC。仅运行在上位机的业务数据由相关组件直接交换，目前 daemon 只路由设备通道。

以底盘、导航和视觉为例，建议按下面的路径接入。表中业务字段由应用约定。

| 数据 | 生产者和消费者 | 交付方式 |
|---|---|---|
| 轮速、姿态 | MCU → trobotd → 控制、界面、Recorder | 控制和界面取最新样本并检查年龄。需要逐帧处理的估计器和 Recorder 独立连接，用 queue 并检查丢弃计数 |
| 目标、路径、识别结果 | 导航、视觉 → 控制 | 同进程直接传类型化状态。独立进程可用本机 Unix 域 socket 传带序号和采样时间的结果，由控制端缓存最新值，过期即失效。原始图像留在视觉链路 |
| 速度指令 | 控制 → trobotd → MCU | 由一个控制模块持有 Writer，在应用内完成来源选择、限幅和失效处理。同一 Board 上重复申请会共享写权，模块之间需明确唯一调用方 |
| 诊断和追踪 | trobotd → 调试工具、Recorder | OBSERVE 看到主机入队，录制模式另收传输失败。要确认实际采用的指令，由 MCU 在反馈中回显业务序号和状态 |

### 控制指令的有效期

设备的写队列按 FIFO 提交。写入成功后，指令还可能在 daemon、内核或适配器中等待。读端 `Latest` 只合并未读反馈。单靠 MCU 收包时间只能看出最后一次收到指令距今多久。

闭环应用可以让 MCU 在反馈中携带采样时刻，主机将据此计算的命令连同原采样时刻和命令序号发回。MCU 在应用任务中用同一时钟做无符号时间差，检查来源会话、年龄、顺序和物理范围，采用后再回显序号。主机的 `host_mono_ns` 适合统计本机排队和处理时间。两个时钟需要分别计算时间差。

控制端按反馈节奏发送，限制未确认的目标数。积压时只保留尚未提交的最新目标，超时走应用的失效策略。设备掉线或 daemon 重启时清待发目标，等原板恢复并收到新反馈后再发布。SDK 在这次发布时重新申请写权限。

### ROS 2 模拟底盘

在 Linux 上进入 TRobot 根目录，编译并启动模拟底盘。

```sh
mkdir -p tmp
g++ -std=c++23 -Os -Icomponents/bridge/include -Icomponents/bridge/internal \
    -Ibsp/include -Icomponents/utils/include components/bridge/sim/chassis.cc \
    components/bridge/src/bridge.cc components/bridge/src/wire.cc components/utils/src/crc.cc \
    -lutil -o tmp/trobot-chassis
./tmp/trobot-chassis
```

若已启用用户服务，先用 `systemctl --user stop trobotd` 暂停服务。在另一终端运行 `trobotd /dev/pts/2`，将路径换成模拟底盘打印的虚拟串口。看到 `chassis online` 后即可运行 [SDK 示例](../bindings/README.md#持续收发)。

使用 ROS 2 Jazzy 时，在两个终端中分别执行 `source /opt/ros/jazzy/setup.bash`，进入 `trobot_host`。先启动适配节点，看到 `chassis ready` 后在另一终端运行控制节点。

| 命令 | 作用 |
| --- | --- |
| `python3 examples/ros2/bridge.py` | 将 `drive` 轮速发布到 `/trobot_demo/joint_states`，将 `/trobot_demo/cmd_vel` 的速度指令写入 `cmd` |
| `python3 examples/ros2/control.py` | 收到四轮速度后发出一条指令，模拟底盘会打印 `vx=1 vy=0 rotate=-0.5` |

若之前暂停了用户服务，退出前台 `trobotd` 后运行 `systemctl --user start trobotd` 恢复服务。

## 客户端规则

- 默认路径 `$XDG_RUNTIME_DIR/trobot/trobotd.sock`，父目录 0700，socket 0600。只接受同一用户。一个 socket 绑定一个设备，每个进程可开多个连接。绑定前可以 LIST。进程内 SDK 复用连接并按句柄计数。
- 连接完成 HELLO 和目录读取后才可见。设备按 12 B UID 绑定，自动发现的板可换 USB 口。显式串口锁定配置或首次连接的 UID。重复 UID 保留当前连接，拒绝后到者。名称只用于初始解析，多块在线板重名时返回 AMBIGUOUS。CLI 省略板名时查询列表，按唯一在线板的 UID 打开。
- 板端可在运行中追加 TX 通道。`trobot channels`、`board.channels()` 枚举到缓存末尾时，或按名称查询、订阅未命中时，`trobotd` 按 ID 补读新增的通道。已有订阅继续收帧。若通道尚未创建，本次查询返回 NOT_FOUND。
- 同一 TX 通道每个连接持有一个订阅位。并发订阅用 desired 集合、confirmed 位、单个在途请求合并，首个订阅者等 MCU ACK 才成功。ACK 到达后重新比较 desired。订阅者在等待中退出时，仍需在 ACK 后补退订。最后一个退出才向 MCU 退订。
- 单个 RX 通道由至多一个 socket 持有 Writer。先到先得，无强占。非持有者的 WRITE 在 daemon 拒绝。断开、CLOSE、板端离线时释放，取消未下发写入。清除旧写入后再接受下一 Writer，已在物理链路上的命令无法撤回。设备重连不自动恢复 Writer。
- RX 的 OBSERVE 可多开，记录 daemon 已接受的写入，不触发物理订阅，不获得写入权。发送失败另记状态。TX 的 SUBSCRIBE 获取板端实际发布；观察者和普通订阅者不互相影响。
- 重连先提升本地 generation，清掉旧在途请求和解码缓存，通知客户端离线。按 UID 重新握手。仅名称、方向、长度仍一致的读订阅和观察可以自动恢复。重新加载 Schema，变更时让动态解析器重建。同长度语义变化无法可靠检测。重连完成之前拒绝 WRITE。
- 恢复期间，已确认订阅的样本按原队列策略暂存，占用同一发送预算。恢复完成后依次通知失效句柄、发送上线状态、交付暂存样本。若中途再次掉线，丢弃本次暂存样本，下一次握手重新匹配原句柄。
- 每个客户端的读句柄共享 256 KiB 发送预算。每个句柄可选 queue 或 latest，独立于 MCU 策略。latest 替换尚未开始写入 socket 的样本，queue 满时丢新并计数。每轮对每个可写客户端执行一次非阻塞写，合并多帧，短写从断点继续。回复与状态留独立空间，耗尽时断开慢客户端并释放资源。

## 本地 IPC 草案

选 AF_UNIX + SOCK_STREAM，所有整数 LE。一次 recv 可含半帧或多帧。帧头按序为 body_len:u32、version:u8=1、op:u8、status:u16、request:u32，共 12 B。body_len 只计随后的字节，最大 65536。头不合法关闭连接。普通请求 request 非零，响应 op|0x80、回显 request，非零 status 时无 body。异步通知 request=0。str 沿用设备协议。bytes 为该帧剩余字节。

| op | 请求体 | 成功响应 |
|---|---|---|
| 01 LIST | 空或 01 | count:u16，重复 uid:12B + name:str + flags:u8 |
| 02 OPEN | kind:u8，0 后跟 name:str，1 后跟 uid:12B | uid:12B, generation:u32 |
| 03 CHANNEL | dir:u8, name:str | generation:u32, id:u16, size:u16 |
| 04 SUBSCRIBE | name:str, mode:u8，0 queue，1 latest，或空请求体订阅原始字节 | handle:u32, size:u16 |
| 05 OBSERVE | name:str, mode:u8，0 queue，1 latest，2 录制入队与写失败 | 同 SUBSCRIBE |
| 06 ACQUIRE | name:str，或空请求体申请原始字节写权限 | handle:u32, size:u16 |
| 07 CLOSE | handle:u32 | 空，按句柄释放订阅、观察或 Writer |
| 08 WRITE | generation:u32, handle:u32, bytes | 空，已进入 daemon 设备队列 |
| 09 SCHEMA | dir:u8, name:str, index:u16 | 原始 SCHEMA 成功响应体 |
| 0a STATS | 空或 queued_ns:u64，指定时等到该时刻及之前的指令离开设备写队列 | 设备 STATS 后附本连接 queue_drop、latest_overwrite、write_failed 三个 u64 |
| 0b CATALOG | dir:u8, id:u16 | 设备 CHANNELS 成功响应体，越界返回 NOT_FOUND |

原始字节句柄的 size 是本次会话的消息上限。每条 WRITE 或 DATA 携带一条非空消息，订阅按 queue 交付。初次订阅和申请写权限分别等待设备 RAW 确认。旧服务或不支持 RAW 的设备返回 INVALID，板端缺少接收回调时 ACQUIRE 返回 NOT_FOUND。

操作码按十六进制。除 LIST、OPEN 外先绑定。单连接的同名同类句柄只创建一次，SDK 负责进程内复用。句柄在连接内不复用，代数在 daemon 生命周期内递增。目录从 1 枚举到 NOT_FOUND。状态码依次为 0 OK、1 INVALID、2 NOT_FOUND、3 AMBIGUOUS、4 BUSY、5 OFFLINE、6 SIZE、7 STALE、8 NO_SCHEMA、9 LIMIT、10 IO。状态与数据按连接内传输顺序生效。

| 通知 op | body |
|---|---|
| 40 DATA | generation:u32, handle:u32, host_mono_ns:u64, bytes |
| 41 STATE | generation:u32, online:u8。离线时释放 Writer，清空普通读队列，保留录制的 RX 样本 |
| 42 INVALIDATED | handle:u32，恢复失败的句柄失效 |
| 43 WRITE_FAILED | generation:u32, 原 request:u32, 原 handle:u32。发给写入连接，status=10 |
| 44 RX_FAILED | generation:u32, 录制 handle:u32, queued_ns:u64, failed_ns:u64, 原 request:u32, 原 Writer handle:u32。发给录制连接，status=10 |

设备掉线时，daemon 为写队列中每条未完成指令发送失败通知，再通知离线。录制句柄只接收绑定后该通道的入队样本和失败通知。Writer 退出后，已经开始传输的指令仍可能失败。队满时拒绝的请求和关闭 Writer 时主动撤销的写入不计为传输失败。

带时间的 STATS 最多等待请求到达时已经入队的指令，后续写入可继续排队。等待期间设备断开时，失败通知先于 STATS 的 OFFLINE 回复到达。普通 STATS 直接查询计数。

LIST 空请求的 flags 只含 bit 0 的在线状态。请求体为 01 时，flags 的 bit 1–2 另给出传输方式，0 未知、1 Bulk、2 CDC、3 显式串口。旧 daemon 返回 INVALID 时 SDK 用空请求重试。离线板仅在仍有客户端绑定时保留 UID、名称和上一次的传输方式。最后一个客户端退出后释放该会话，显式串口配置中的 UID 绑定独立保留。

OPEN 优先匹配在线板。仅匹配到离线板或当前没有在线板时返回 OFFLINE。有在线板且目标不存在时返回 NOT_FOUND。每条连接只能成功 OPEN 一次，绑定后仍可 LIST 全部设备。CHANNEL 和 CATALOG 读取所选设备的当前会话目录，按名称查询和按 ID 枚举均需指定方向。

SCHEMA 按字段查询。每个连接最多有一个待回复的 SCHEMA 请求，重复发起返回 BUSY。多个连接同时查询同一方向、通道和字段索引时共用一条设备请求。设备离线时，待处理的查询收到 OFFLINE。客户端按索引收齐字段，检查总数、重名与重叠后再使用整张表。

Host 时间统一取 CLOCK_MONOTONIC。TX 记录 daemon 收到完整消息的时间，RX 观察记录入队时刻。SDK 在后台持续消费 socket，用户等待反馈不可阻塞接收循环。socket EOF 时旧连接上的 IPC 句柄失效，SDK 自动建立新连接并按原 UID 重新 OPEN。建议进程间控制先测 Socket，再决定是否需要优化。

## SDK

`trobot_protocol::trobot` 是 Linux 异步客户端。调用 `list()` 可取得名称、UID、在线状态和可选的传输方式。`open_single()` 按唯一在线板的 UID 打开设备。没有在线板时返回 `Error::Offline`，多板在线时返回 `AMBIGUOUS`。用 `open(name)` 或 `open_uid(&uid)` 指定目标。每次打开建立一条连接，返回的 `Board` 和它创建的所有句柄共用连接。

[Wire](../src/trobot.rs) 支持定宽整数、`f32`、`f64` 和定长数值数组。用 [`trobot::wire!`](../examples/common/peer.rs) 声明结构体，字段按声明顺序紧密排列，多字节值用小端序。Rust 绑定检查方向、名称和 `Wire::SIZE`，应用负责对齐板端字段类型与顺序。自定义布局可实现 `Wire`，`encode` 应写满复用的发送区。原始字节用 `[u8; N]`。

```rust
use trobot_protocol::trobot;

trobot::wire! {
    struct Drive {
        sample_us: u32,
        speed: [f32; 4],
    }
}

fn main() -> trobot::Result<()> {
    trobot::block_on(async {
        let board = trobot::open_single().await?;
        let mut drive = board.subscribe::<Drive>("drive").await?;
        if let Some(state) = drive.recv().await? {
            println!("{} us  {:?}", state.sample_us, state.speed);
        }
        drive.close().await
    })
}
```

[peer](../examples/peer.rs) 展示 `Drive`、`Command` 和同时等待轮速、指令、设备状态的写法。[discover](../examples/discover.rs) 用 `channels(dir)` 枚举目录，用 `schema(dir, &channel)` 读取完整字段表。按名称查询单个通道用 `channel(dir, name)`。设备换代后应重新取得目录和字段表。

| 操作 | 行为 |
|---|---|
| `subscribe::<T>(name)` | 订阅板端 TX，默认只保留最新一帧。用 `subscribe_with_depth::<T>(name, depth)` 保留最近多帧 |
| `observe::<T>(name, depth)` | 观察 RX 已入队的指令 |
| `record_rx(name, size)` | 按队列录制 RX。离线后用 `take_recorded(generation)` 取完旧会话样本，再用 `board.take_rx_failures(generation)` 取出截至该会话的失败记录 |
| `stats_after(queued_ns)` | 等到指定时刻及之前的指令离开设备写队列，再向板端查询统计。传 `u64::MAX` 等到 daemon 收到本请求时已入队的全部指令离队 |
| `recv()`、`sample()` | 前者返回业务值，后者还带 `generation` 和 `host_mono_ns`。普通读者离线时清空旧样本，等待恢复。读句柄失效返回 `None` |
| `RawReceiver::is_invalidated()` | 刷新目录时检查旧句柄。返回 `true` 时，即使同名同长度通道再次出现，也要重新绑定 |
| `board.wait_channel(dir, name).await` | 等待原板和指定通道，返回当前目录项。可用 `block_on_until` 限时等待，取消等待不会建立订阅或消费事件 |
| `board.follow(dir, name).await` | 按名称收原始帧，长度跟随每次订阅确认。调用方按会话刷新字段表，解码前核对帧长 |
| `publisher::<T>(name)`、`publish(&value)` | 申请 RX 写权限，发布时返回入队请求号。重连后的首次发布重新申请写权限，其他连接占用时返回 `BUSY` |
| `send_once(name, data, generation)` | 按编码时的会话编号发送一次，等待指令离开设备队列再释放临时 Writer。Python 的 `board.send` 自动传入字段表所属的会话编号 |
| `state()`、`event()` | `state` 读取当前状态，`event` 按到达顺序取出状态变化和写失败通知。`WriteFailed` 含原会话、请求号和写句柄 |
| `subscription.watch()`、`board.ready().await` | 一个分发者等待多个订阅。返回 0 时取事件，返回某个订阅的标识时取一帧。等待本身不消费数据 |
| `generation()` | 从本地读取在线会话编号。服务断开返回 `Disconnected`，服务可达但板子离线返回 `Offline` |
| `device().await` | 通过已有连接查询当前板的 UID、名称和传输方式 |
| `close().await` | 释放本地引用。最后一位使用者等待 daemon 确认。直接丢弃句柄时尽力排队释放 |

同一连接内，同名同方向的订阅共用一次申请。每个订阅独立保留最近 `depth` 帧，满时丢最旧的一帧，按到达顺序读取。深度至少为 1，每个订阅按样本元数据和载荷长度计算容量，上限 256 KiB。`skipped()` 统计本地丢弃的未读样本，含离线时清空的样本。每条连接用两个后台线程分别收发，读者等待数据时仍能处理其他请求。

首次打开失败直接返回错误。成功打开后，若 `trobotd` 断开，查询和写入返回 `Disconnected`。服务恢复后，SDK 在同一条连接上按原 UID 重试 OPEN，等待目标板期间查询和写入返回 `Offline`。

板子或 `trobotd` 重启后，SDK 自动恢复已有订阅、观察和录制。通道暂缺时，发送线程每 200 ms 按方向和名称重试，其他通道继续收帧。原板离线时等待上线事件，最后一名读者退出后停止重试。定长订阅遇到长度变化会失效。每个 `Board` 的 `generation` 跨 daemon 重启连续递增。换代前的写请求不会重发。

`board.stats().await` 返回设备与 daemon 的统计。每条连接最多有 256 个在途请求和 256 条未读事件。请求满时返回 `Error::Limit`，事件溢出或关闭请求无法排队时断开连接。

收到订阅确认后，若 daemon 发来的 DATA 长度与句柄不符，SDK 终止连接，读操作返回 `Error::Protocol`。即使确认和错误帧紧邻到达，已确认的订阅也会先返回句柄。

变长消息用 `board.write(b"hello").await?` 和 `board.read().await?`。首次读写会订阅板端消息，直到 Board 释放。每次读取一条 `Arc<[u8]>`，由一个读者按顺序消费。写入先接通返回路径，再申请临时写权限，等消息离开设备队列后返回请求号。

运行时才知道通道尺寸的客户端用 `raw_subscription(dir, name, size, depth)` 和 `raw_publisher(name, size)`。用 `publish(data, generation)` 传入编码前的会话编号。读回的 `RawSample` 持有共享字节，写入时校验整帧长度。

用 `raw_receiver(dir, name, size, mode)` 选择 IPC 模式。`Queue` 满时丢新，`Latest` 覆盖未读值。同一连接的同一通道须使用相同 IPC 模式和长度策略，按深度订阅及 `follow` 使用 `Queue`。`read_schema` 的回调接收单个字段的原始响应体，整张表校验成功后才可用于解释样本。同步调用可用 `block_on`。Linux 的 [C ABI、C++20 和 Python 绑定](../bindings/README.md) 共用同一个 SDK。

## Recorder

`trobot record chassis --all` 订阅本次枚举到的全部 TX 并观察全部 RX，会增加物理流量。录制期间首次出现的新通道在下次上线或重新开始录制时加入。可用 `trobot record chassis tx:drive rx:cmd` 限定通道。每次上线都按同一 UID 重新读目录和 Schema。已录制的通道暂缺时继续录制其余通道，恢复后在首帧前补记目录和字段表。

`.trlog` v1 的文件头为 `54 52 4f 42 4f 54 01 0a`。各条记录依次为正文长度 `u16 LE`、正文、CRC-16/MCRF4XX `u16 LE`。校验覆盖长度和正文。正文由空格分隔的 ASCII 元数据、一个零字节和可选原始字节组成。

| 元数据 | 含义 |
|---|---|
| `session generation uid name mono_ns unix_ns` | 新会话的设备身份、单调时钟与墙钟锚点 |
| `channel dir id name size selected` | 当前会话的目录项，方向为 `Tx` 或 `Rx`，末项标明是否录制 |
| `schema` | 上一目录项的一个原始 SCHEMA 成功响应体。无描述时省略，字段校验失败时写 `schema_error dir name` 并保留原始样本 |
| `TX received generation mono_ns name` | daemon 收齐的板端消息，附完整载荷 |
| `RX queued generation mono_ns name` | daemon 已接受的指令，附完整载荷。送达情况由板端反馈确认 |
| `event failed_ns write_failed generation request writer name queued_ns` | 物理提交失败。request 和 writer 是写入进程的请求号和句柄，queued_ns 对应原指令的 mono_ns |
| `event mono_ns rx_failures_unavailable` | 旧 daemon 拒绝录制模式，本文件只观察 RX 入队 |
| `stats mono_ns key=value ...` | 起止及在线期间约每秒一次的设备累计计数、录制连接的 daemon 计数和各读者本地 `skipped` 之和 |
| `event mono_ns state generation online` | 设备离线和恢复。切换期间丢弃的跨代样本记为 `event mono_ns dropped generation name` |
| `end count` | 正常关闭时的样本总数 |

同一设备和会话内，RX 入队时间严格递增。不同 Writer 的请求号和句柄可能相同，回放时按设备 UID、会话、通道和入队时间匹配指令。录制器按通道保存 RX 顺序，离线前先写出旧会话的待读指令，再记失败和离线。达到 `--count` 或按 Ctrl+C 后，录制器等待最后一条已记录的 RX 离开写队列，失败事件不占样本数。

慢读者可能丢失原始载荷，可查看 `queue_drop` 和 `skipped`。失败通知单独排队，SDK 每条连接最多保留 256 条未取出的 RX 失败通知，超过限额断开连接。`stats` 的 `write_failed` 只统计本连接作为 Writer 的失败次数。独立录制时看 `event … write_failed`。

离线运行 `trobot replay FILE` 查看元数据和十六进制载荷。加 `--schema` 按录制时的字段表显示数值，重连后按新会话的字段表解析。缺少字段表或载荷长度不匹配时显示十六进制。遇到坏记录、缺少结束记录或总数不符时返回失败并报告字节偏移。

板载 Flash 继续独立用于 WARNING、ERROR、复位信息和可选短窗口。上位机断电、daemon 被杀或 USB 脱落时，不能承诺保留未落盘的尾部。要复现控制故障，记录传感器采样时间、控制器状态初值、执行顺序与实际使用的命令，单凭物理报文难以复刻整个闭环。
