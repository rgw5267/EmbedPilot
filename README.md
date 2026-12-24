# EmbedPilot

面向 AI Agent 的嵌入式固件调试 CLI（P0）。当前分支 `rgw/m1-probes` 落地 **M1：本地常驻 daemon + 共享 GDB RSP 底座 + 双后端最小闭环**（FakeBackend 无硬件全链路可用）。

## 1. 架构与 crate 分层

| Crate | 职责 |
|---|---|
| `ep-core` | 稳定契约：`BackendKind`、`ErrorInfo` + 退出码映射、`Evidence`、`TargetInfo`/寄存器/停止代次 `stop_id` |
| `ep-safety` | 安全分级 L0–L4 与动作分类（`Action` / `SafetyClassifier` / `SafetyPolicy`） |
| `ep-target` | GD32F303VE 目标描述与内存映射 |
| `ep-probe` | 探针适配层：`FakeBackend`、`probe-rs 0.32.0`、`JLinkGdbServerBackend`、`OpenOcdBackend`、共享 GDB RSP 客户端与 GDB Server 子进程监督、工具发现与路由 |
| `ep-daemon` | 常驻服务核心：会话/租约/证据/安全门；Windows 命名管道（Unix domain socket 兜底）JSON-RPC 服务端与客户端 |
| `ep-cli` | `embedpilot` CLI：参数/帮助、自动拉起 daemon、通过 IPC 调用 daemon、人类/JSON 输出；**不直接依赖 `ep-probe` 或 USB 库** |

所有命令都经本地 daemon 的 JSON-RPC 执行：
- 端点：Windows `\\.\pipe\embedpilot-<user>-<hash>`，Unix 临时目录本地 socket；`--pipe <NAME>` / `EMBEDPILOT_DAEMON_PIPE` 可指定隔离端点。
- 帧格式：每行一个 JSON，携带 `protocol_version`(1)、`id`、`method`、`params`；响应为 `protocol_version`/`id` + `result` 或结构化 `ErrorInfo`。
- 普通命令在 daemon 未运行且未设置 `--no-auto-daemon` / `EMBEDPILOT_NO_AUTO_DAEMON=1` 时，会自动拉起后台 `embedpilot --pipe <pipe> daemon run` 并等待就绪。Windows 下使用 `win-custody` 的显式句柄列表启动并保留句柄隔离，同时携带 `CREATE_BREAKAWAY_FROM_JOB` 脱离调用方 Job（策略禁止 breakaway 时回退普通后台 flags），避免 Antigravity/沙箱逐命令结束关闭 Job 时回收 daemon。
- 会话（`session_id`）、目标状态、内存/断点与 `stop_id` 跨 CLI 进程持久化；同一探针单拥有者租约（TTL 续期 + `disconnect` 显式释放），冲突返回 `PROBE_BUSY`（exit 2, `retryable=true`）。

## 2. 快速开始

```powershell
# 构建
cargo build --workspace

# 一键只读自检（含环境诊断：probe-rs / JLinkGDBServerCL / JLink.exe / openocd / 驱动策略 / 安全默认值）
cargo run --bin embedpilot -- doctor --json
cargo run --bin embedpilot -- doctor --backend fake --json

# 无硬件双进程演示（daemon 自动拉起）
cargo run --bin embedpilot -- connect --backend fake --session sess-demo --json
cargo run --bin embedpilot -- step --session sess-demo --count 2 --json
cargo run --bin embedpilot -- write-mem --session sess-demo --address 0x20000000 --data deadbeef --confirm --json
cargo run --bin embedpilot -- read-mem --session sess-demo --address 0x20000000 --length 4 --json
cargo run --bin embedpilot -- disconnect --backend fake --session sess-demo --json
cargo run --bin embedpilot -- daemon stop --json
```

daemon 生命周期：`embedpilot daemon start|status|stop|run`（`start` 幂等，`status` 报告活跃会话/租约/安全策略，`stop` 优雅断开并清理子进程）。

### 2.1 Web GUI 使用（M5）

Web GUI 内嵌在 `embedpilot` 二进制中（`web/index.html`、`app.js`、`style.css` 编译期内嵌），由 daemon 在回环地址 `127.0.0.1` 伺服，与 CLI 共享同一 daemon 会话、后端连接与探针租约（不另开 GDB Server、不直连探针）：

```powershell
# 自动拉起 daemon（若未运行）并打印带 #token= 的访问 URL
embedpilot web
embedpilot web --json

# 用默认浏览器直接打开
embedpilot web --open

# 不需要 Web 时可在启动 daemon 时关闭（或设环境变量 EMBEDPILOT_NO_WEB=1）
embedpilot --no-web daemon start
# 随 daemon 一起关闭 Web 监听：
embedpilot daemon stop
```

五个视图：
- **概览与自检**：daemon 状态/运行时长、探针序列号/SWD/VTref、目标 Flash/RAM、Trace 能力徽章、活跃会话与租约表（点击选中会话）、L0–L4 防呆策略说明与 `doctor` 自检。
- **实时曲线**：原生 `<canvas>` 多列曲线（拖拽框选放大、滚轮缩放、十字游标最近点 tooltip、图例显隐与 min/max/last），WS 实时推送 AI 或 GUI 发起的 `sample` 曲线批次，完成后自动加载 min/max 保峰降采样数据。
- **日志台**：实时显示 `rtt stream` 文本分块与串口采集摘要、RTT 溢出/`NO_BLOCK_SKIP` 告警横幅、本地正则过滤与匹配计数、自动滚动与 5000 行上限裁剪。
- **故障现场**：实时刷新 AI 或 GUI 发起的 `diagnose` 报告：故障横幅、寄存器逐位解码与 `valid_flags`、异常栈帧与对齐/RAM 校验、stacked PC/LR 源码行映射、调用栈、最多 3 条排序假设（一键复制命令）、SVD 地址反解与证据 JSON 下载。
- **操作审计时间线**：实时推送每次 RPC / Web 动作的 JSONL 审计摘要（L0–L4 彩色徽章、确认标志、错误码高亮、会话/级别/拒绝过滤、暂停追加合并）。

安全边界：仅监听 `127.0.0.1`；每次 daemon 启动生成新的 32 字节随机十六进制令牌放在 URL fragment `#token=`（不随 HTTP 请求发送）；所有 `/api/*` 与 `/ws` 校验 Bearer token 或 `?token=`；严格校验 `Host`/`Origin` 防 DNS rebinding 与 CSRF；`/api/action` 仅接受白名单动作（只读现场、运行控制、断点、采样/RTT 监听），不开放写内存、烧录、擦除。

## 3. 后端策略（2026-12-23 M1 拍板：免 WinUSB 优先）

| `--backend` | 实现 | 驱动/工具策略 |
|---|---|---|
| `fake` | `FakeBackend`（GD32F303VE 内存/寄存器/断点/模拟 Flash） | 无硬件，完整 L0–L3 回归路径 |
| `probe-rs` | `probe-rs 0.32.0`（`default-features=false`，`features=["builtin-targets","cmsisdap_v1","builtin-formats"]`） | CMSIS-DAP 默认后端：v1 HID 在 Windows 免 WinUSB；同序列号同时存在 v1/v2 时优先 v2 Bulk；枚举含 VID/PID/序列号/接口/传输/家族 |
| `jlink-gdb-server` | 托管官方 `JLinkGDBServerCL.exe` + 共享 GDB RSP | J-Link 默认后端：保留 SEGGER 官方驱动、免 WinUSB；参数 `-device/-if SWD/-speed/-port/-nogui/-silent/-localhostonly/-SelectEmuBySN/-noreset(attach-only)` |
| `openocd` | 托管 `openocd -f <temp cfg>` + 共享 GDB RSP | 通用兜底（ST-Link/未知探针）；临时 cfg 固定 `bindto 127.0.0.1` + 动态 gdb 端口、禁用 telnet/tcl；断开/退出删除临时 cfg |
| `auto` | daemon 按 selector / probe-rs 枚举路由 | CMSIS-DAP → `probe-rs`；J-Link → `jlink-gdb-server`；ST-Link/兜底 → `openocd`；0 个探针返回 `PROBE_NOT_FOUND`（exit 2, retryable） |

**驱动红线**：EmbedPilot 绝不自动切换 WinUSB、绝不执行 Zadig/pnputil。把 J-Link（selector `jlink:<SN>` 或枚举到的 J-Link）传给 `probe-rs` 会返回结构化 `DRIVER_MISMATCH`（exit 2），`next_action` 指向 `--backend jlink-gdb-server`。

### 3.1 J-Link 协调烧录流程

`flash` / `erase` / `erase --all` 在 L3 防呆确认门放行后（全片擦除另需 `--confirm-chip-erase`，且先过 Flash 范围硬校验）：
1. 暂停/断开当前 GDB RSP 会话并停止 `JLinkGDBServerCL.exe`（释放探针）。
2. 调用官方 `JLink.exe -CommanderScript <script> -ExitOnError 1 -AutoConnect 1 -NoGui 1`（有界超时）。
   - 烧录脚本：`device <part>` / `si SWD` / `speed <khz>` / 可选 `SelectEmuBySN` / `loadfile "<file>" 0x<addr>` / `verify "<file>" 0x<addr>`（ELF 不带地址）/ `r` / `g` / `exit`。
   - 擦除脚本：`erase 0x<start> 0x<end>` 或 `erase` 后 `exit`。
3. **严格校验输出**：仅当退出码 0、输出无 error/failed/could not 等错误行、且出现正向成功标记（`O.K.` / `Script processing completed` / `Verify successful` 等）才认为成功；否则返回 `FLASH_VERIFY_FAILED`（exit 2），绝不假装成功。
4. 无论成功或失败（除重启失败外），重新在动态回环端口拉起 `JLinkGDBServerCL.exe` 并 re-attach，`stop_id` 递增；若脚本成功但重启失败返回 `GDB_RSP_ERROR` 并附烧录日志路径。

### 3.2 probe-rs / GD32F303VE Flash 算法

- `probe-rs 0.32.0` 使用 `builtin-targets`、`cmsisdap_v1`、`builtin-formats`（ELF/BIN/HEX）。
- 目标解析优先级：显式 `EMBEDPILOT_PROBE_RS_TARGET_YAML` > 内置带 Flash 算法的目标 > `pack import` 本地缓存（`EMBEDPILOT_TARGET_CACHE_DIR` 或默认 `%LOCALAPPDATA%\EmbedPilot\targets`）。连接后会自动从 `Target.memory_map` 同步真实 Flash/SRAM 大小（如 `N32G451VE` 自动匹配缓存变体 `N32G451VEL7`，`ram_size` 解析为 `0x18000`=96KB，而非默认 GD32 的 64KB）。`connect` / `reset` / `flash` 后 `run` 会执行 DP 重新同步并回读 `DHCSR` 校验 `S_HALT=0`，若仍未运行返回 `RESUME_NOT_RUNNING`（exit 2），不谎报运行。
- 连接包含 SWD 速率设置、目标电压检查（<1500mV 返回 `TARGET_VOLTAGE_LOW`）、halt/复位后 PC 校验（`RESET_PC_INVALID` / 重 halt 自愈），寄存器/内存/断点/故障寄存器/异常帧读取。
- OpenOCD 通用 cfg 不启用 Flash bank，故 `flash_program` 能力位为 `false`，烧录/擦除返回 `UNSUPPORTED_CAPABILITY`；仅在配置 flash bank 且可通过回读校验时启用。

## 4. 安全策略（M4 精简防呆定位：2026-12-24 拍板）

P0 的本地 Agent 本身拥有 shell 权限，因此安全定位是**防手滑误操作、防失控重试风暴、全程留审计证据**，而非参数哈希令牌或签字 TOML 的形式主义授权（后两者后置到 P1）。所有拦截在 daemon 后端调用前强制执行：

| 级别 | 默认行为 | 防呆显式确认开关（非授权令牌） |
|---|---|---|
| L0 只读 | allow（受地址范围合法性约束） | — |
| L1 执行状态改变 | allow（需会话持有租约） | — |
| L2 运行时写入（写 RAM / 受控外设窗口 `0x40000000..0x40100000` / 串口激励） | `CONFIRMATION_REQUIRED`（exit 4） | `--confirm`（写 RAM 单次 <=64KiB，写后回读校验） |
| L3 持久破坏性（`flash` / `erase`） | `SAFETY_DENIED`（exit 4） | `--confirm-flash`；`erase --all` 全片擦除额外必须加 `--confirm-chip-erase`（缺它 exit 4） |
| L4 宿主逃逸 | `SAFETY_DENIED`（exit 4） | 永久禁用，无 CLI 放行开关 |

- **范围硬校验（越界不钳位、不交给官方烧录器兜底）**：`write-mem` 只允许写 SRAM（默认 `0x20000000..0x20010000`）或受控外设窗口 `0x40000000..0x40100000`，越界返回 `MEMORY_OUT_OF_RANGE`（exit 2）；`flash`（bin 起始地址+长度、Intel HEX 数据段、ELF PT_LOAD 段）与 `erase` 范围擦越出 Flash（默认 `0x08000000..0x08080000`）返回 `FLASH_RANGE_INVALID`（exit 2）或空文件/零长度 `INVALID_ARGUMENT`（exit 1）。
- **有界超时恢复纪律**：传输类超时/断连后 daemon 自动执行至多 1 次轻量探测 + 至多 1 次受控重连（幂等读可重试 1 次；`flash`/`erase` 绝不自动重放），仍失败则冻结会话并返回 `RECOVERY_EXHAUSTED`（exit 2，`retryable=false`，后续命令零后端 I/O）。执行 `disconnect` 或新建/重连 `connect` 成功可清除恢复锁。
- **JSONL 审计**：daemon 将每条 RPC（含被安全门拒绝的请求）追加写入 `audit.jsonl`（目录优先级：`--audit-dir` > `EMBEDPILOT_AUDIT_DIR` > 系统本地数据目录 `EmbedPilot/audit`）。查询：`embedpilot audit list [--session <ID>] [--limit N] [--safety-level L0..L4] --json`。
- **Skill 安装**：`skills/embedpilot/`（SKILL.md + references）编译期内嵌进二进制；`embedpilot skill install --dir <SKILLS_ROOT>`（别名 `--dest`）安装到 `<SKILLS_ROOT>/embedpilot/`，纯本地文件操作、不走 daemon、可在任意目录离线执行。

## 5. 环境变量

| 变量 | 作用 |
|---|---|
| `EMBEDPILOT_SESSION` | 默认会话 ID（等价 `--session`） |
| `EMBEDPILOT_DAEMON_PIPE` | daemon 管道/套接字名（等价 `--pipe`） |
| `EMBEDPILOT_NO_AUTO_DAEMON=1` | 禁止 CLI 自动拉起 daemon（测试/编排用） |
| `EMBEDPILOT_JLINK_GDB_SERVER` | 覆盖 `JLinkGDBServerCL.exe` 路径 |
| `EMBEDPILOT_JLINK_EXE` | 覆盖 `JLink.exe` 路径 |
| `EMBEDPILOT_OPENOCD` | 覆盖 `openocd` 路径 |
| `EMBEDPILOT_PROBE_RS_TARGET_YAML` | 指定 probe-rs 目标 YAML（GD32F303VE 含 `GD32F30x_512.FLM`） |
| `EMBEDPILOT_SKIP_USB_ENUM=1` | 测试隔离：跳过真实 USB 枚举，返回 0 探针 + 告警 |
| `EMBEDPILOT_AUDIT_DIR` | 覆盖审计日志目录（等价全局 `--audit-dir`；默认 `%LOCALAPPDATA%\EmbedPilot\audit`） |

## 6. 测试与质量门

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

测试不需要真实探针或已安装 SEGGER/OpenOCD，也不会打开真实 USB 设备：
- `ep-probe`：`tests/gdbrsp_mock.rs`（真实 TCP 模拟 GDB Server）、`tests/gdb_backends_mock.rs`（J-Link/OpenOCD 完整后端 + 协调烧录脚本/失败恢复）、`tests/fake_backend.rs`、GDB Server 子进程监督单元测试。
- `ep-daemon`：`tests/daemon_contract.rs`（会话/租约/安全门/路由/confirm 标记）、`ipc.rs` 单测（协议版本/ID/错误信封）。
- `ep-cli`：`tests/cli.rs`（帮助、退出码、持久化假后端全流程、真实 detach daemon 自动拉起/停止）、`tests/ipc_integration.rs`（跨 CLI 进程会话/租约/内存持久化）。

M1 报告与真机 HIL 清单见 [`docs/12_M1_开发报告与HIL清单.md`](docs/12_M1_开发报告与HIL清单.md)。

## 7. M3：RTT、UART 串口、实时变量采样与 SWO 门控

M3 所有串口打开与后台采集任务都由 daemon 拥有与调度（`ep-cli` 只通过 JSON-RPC 调用，不直接打开 COM 口或探针）；所有自动化测试使用 `FakeBackend` + `MockSerialTransport` 离线运行，绝不打开 COM3/COM6。

### 7.1 测试固件 `scripts/m3-fixture/`

- 构建：`pwsh scripts/m3-fixture/build.ps1`（Keil AC6 `armclang`/`armlink`/`fromelf` + GD32F30x V3.0.4 SPL），生成 `m3_fixture.axf`（`-g -O0` DWARF）与 `m3_fixture.bin`，并复制到 `crates/ep-target/tests/fixtures/`。
- **晶振关键**：使用 owner 工程 24 MHz HXTAL 版 `system_gd32f30x.c`（`HXTAL/2 × 10 = 120 MHz`）并带 `-DHXTAL_VALUE=24000000`；**不要**用 SDK 原版按 8 MHz ×30 跑。详见 [scripts/m3-fixture/README.md](scripts/m3-fixture/README.md)。
- 接口：USART0（PA9 TX / PA10 RX，115200 8N1，接 CH340 `COM6`；注意 `COM3` 是 J-Link 自身 VCOM）+ 兼容 SEGGER 布局的 `g_rtt_cb` 控制块。每 100 ms 两路同步输出 `TICK seq=<n> wave=<w>\n`；支持 `PING`/`BURST`/回显命令。

### 7.2 主机侧 RTT（`rtt read` / `rtt stream` / `rtt stop`）

- **定位与校验**：默认在 `ram_base..ram_end` 以 2 KiB 分块（重叠 64 字节覆盖跨块头+描述符窗口）扫描 `"SEGGER RTT"` 控制块，校验 `MaxNumUpBuffers`（1..=32）、`SizeOfBuffer`（16..=1MiB）及 `pBuffer` 落在 RAM 内；支持 `--cb-address <ADDR>` 跳过扫描；同会话缓存 CB，读取校验失效时自动清缓存重扫一次；找不到返回 `RTT_CONTROL_BLOCK_NOT_FOUND`（exit 2）。
- **环形读取与 RdOff 消费副作用**：按 `+4 pBuffer / +8 SizeOfBuffer / +12 WrOff / +16 RdOff / +20 Flags` 读取描述符，环形回绕自动分两段读取；读完后**写回新 `RdOff` 推进消费游标**（这是 RTT 消费语义固有部分，daemon 在持有探针租约且同会话同通道串行锁保护下内部执行，**无需 `--confirm`**，但其他 RTT 读者不会再读到已消费字节）。目标 running 或 halted 均可读，不主动 halt。
- **丢包与溢出诚实告警**：始终返回 `rtt_mode`；`NO_BLOCK_SKIP` 模式在 `warnings` 中明确提示目标缓冲满会静默丢弃新写入、**主机无法精确统计目标侧丢弃字节数**。当可读字节接近 `size-1`（疑似积压/回绕覆盖）、或 `RdOff` 相对上次回写游标发生外部跳变时置 `overflow_suspected: true`（外部跳变给出 `dropped_bytes_estimate` 估计值并注明为估计值）。
- **参数与返回**：`--regex`（Rust `regex` 线性时间语法，非法正则 exit 1）、`rtt read --format text|hex`、`rtt stream --interval-ms <MS> --max-bytes <总量上限>`（在 daemon 后台线程采集，不阻塞 `daemon status` 等其它 RPC；产物文件持续写原始读到的字节，`matched_count` 统计正则命中行数；支持 `rtt stop` 或 `disconnect` 取消收尾）。

### 7.3 UART 串口（`serial list` / `serial capture` / `serial write` / `serial stop`）

- **单拥有者租约**：按规范化端口名（Windows 去空格忽略大小写，`com6` == `COM6`）维护租约；冲突返回 `SERIAL_PORT_BUSY`（exit 2，`category="probe"`，`retryable=true`，附持有会话/任务信息）。任务完成/取消/`serial stop`/`disconnect` 自动关闭句柄并释放租约。
- `serial list`：返回 `{ ports: [{ name, usb_vid?, usb_pid?, product?, manufacturer?, description? }], count }`，提示区分 CH340 等 USB 转串口与 J-Link VCOM。
- `serial capture`（**L0**，纯宿主监听，**不要求目标 halt**、不占探针租约）：`--port`、`--baud`（默认 115200）、`--duration`（默认 5s，1..=300s）、`--until <REGEX>`（尾部 64KiB 滚动窗口匹配早停）、`--max-bytes`（默认 8MiB）。完整原始字节落盘，返回 `head_preview`/`tail_preview`（各 ≤8KiB）与 `stop_reason`（`regex_match` / `duration` / `max_bytes` / `cancelled`）。
- `serial write`（**L2 外部激励注入**）：`--data` 文本或配合 `--hex` 发送十六进制字节串；`--capture-ms <MS>` 可选写后监听回包并落盘。默认必须加 `--confirm`（未加返回 exit 4 `CONFIRMATION_REQUIRED`）；`--dry-run` 返回计划不打开串口。

### 7.4 实时变量采样（`sample` / `sample stop`）

- **解析与安全**：`--symbols`（1..=32 个，支持 `g_wave` 及 `g_boot_config.timeout_ms` 点号结构体字段路径）、`--elf`（全局参数；省略时用会话 `elf_path`，都没有 exit 1）、`--duration`（1..=300s）、`--period-ms`（1..=60000 且 ≤ duration×1000）、`--output <CSV>`、`--max-samples`（默认 200000）。不存在返回 `SYMBOL_NOT_FOUND`（exit 2）；非 SRAM 地址拒绝以防 MMIO 副作用。
- **后台执行**：daemon 后台线程按单调时钟 `next_deadline += period` 周期触发，通过 `read_memory` **在目标运行时非停机读取**（若后端拒绝运行时读内存则明确报错停止，绝不静默 halt）。CSV 表头 `seq,t_ms,<col1>,...`；单次某列读失败记 `ERR` 并累计 `read_error_count`，绝不写 0 冒充。
- **摘要与诚实语义**：返回样本数、实际平均/最大周期、估计丢点 `missed_period_estimate`、`stats`（各列 `count/min/max/mean/first/last`）与 CSV 路径（不把原始数组塞进 stdout）。`warnings` 明确说明样本来自不同时刻（非同一 `stop_id` 快照）、`evidence` 标注 `mode=live_memory_read`。`--events ndjson` 输出逐行可解析的 `progress` 事件与最后一行结果 JSON。

### 7.5 SWO 能力门控

当前 J-Link GDB Server（`jlink-gdb-server`）后端 `trace.swo_itm = false`（无物理 SWO/ITM 接线），本机不启用 SWO 数据面。`SwoSource` trait 默认实现与 daemon `swo_read` 门控在 `swo_itm == false` 时统一返回结构化 `UNSUPPORTED_CAPABILITY`（exit 2），提示改用 `rtt` 或 `serial capture`，绝不静默返回空成功。
