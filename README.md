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
- 普通命令在 daemon 未运行且未设置 `--no-auto-daemon` / `EMBEDPILOT_NO_AUTO_DAEMON=1` 时，会自动拉起后台 `embedpilot --pipe <pipe> daemon run` 并等待就绪。Windows 下使用 `win-custody` 的显式句柄列表启动，避免 detached daemon 继承调用方 stdout/stderr 管道。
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

`flash` / `erase` / `erase --all` 在 L3 安全门（`--confirm-flash`）放行后：
1. 暂停/断开当前 GDB RSP 会话并停止 `JLinkGDBServerCL.exe`（释放探针）。
2. 调用官方 `JLink.exe -CommanderScript <script> -ExitOnError 1 -AutoConnect 1 -NoGui 1`（有界超时）。
   - 烧录脚本：`device <part>` / `si SWD` / `speed <khz>` / 可选 `SelectEmuBySN` / `loadfile "<file>" 0x<addr>` / `verify "<file>" 0x<addr>`（ELF 不带地址）/ `r` / `g` / `exit`。
   - 擦除脚本：`erase 0x<start> 0x<end>` 或 `erase` 后 `exit`。
3. **严格校验输出**：仅当退出码 0、输出无 error/failed/could not 等错误行、且出现正向成功标记（`O.K.` / `Script processing completed` / `Verify successful` 等）才认为成功；否则返回 `FLASH_VERIFY_FAILED`（exit 2），绝不假装成功。
4. 无论成功或失败（除重启失败外），重新在动态回环端口拉起 `JLinkGDBServerCL.exe` 并 re-attach，`stop_id` 递增；若脚本成功但重启失败返回 `GDB_RSP_ERROR` 并附烧录日志路径。

### 3.2 probe-rs / GD32F303VE Flash 算法

- `probe-rs 0.32.0` 使用 `builtin-targets`、`cmsisdap_v1`、`builtin-formats`（ELF/BIN/HEX）。
- 优先使用 probe-rs 内置 `GD32F303VE` 目标。若内置目标或 Flash 算法缺失，可通过环境变量 `EMBEDPILOT_PROBE_RS_TARGET_YAML` 指定由 `GD32F30x_DFP` 导出的 probe-rs target YAML（含 `GD32F30x_512.FLM`）。找不到 Flash 算法时返回结构化错误，不会假装烧录成功。
- 连接包含 SWD 速率设置、目标电压检查（<1500mV 返回 `TARGET_VOLTAGE_LOW`）、halt/复位后 PC 校验（`RESET_PC_INVALID` / 重 halt 自愈），寄存器/内存/断点/故障寄存器/异常帧读取。
- OpenOCD 通用 cfg 不启用 Flash bank，故 `flash_program` 能力位为 `false`，烧录/擦除返回 `UNSUPPORTED_CAPABILITY`；仅在配置 flash bank 且可通过回读校验时启用。

## 4. 安全策略（M1 过渡语义）

所有安全拦截在 daemon 调用路径执行（不依赖 prompt 劝告）：

| 级别 | 默认行为 | M1 显式开关 |
|---|---|---|
| L0 只读 | allow | — |
| L1 执行状态改变 | allow（需会话持有租约） | — |
| L2 运行时写入（写 RAM） | `CONFIRMATION_REQUIRED`（exit 4） | `--confirm` 放行并回读校验 |
| L3 持久破坏性（Flash 烧录/擦除、写 Flash） | `SAFETY_DENIED`（exit 4） | `--confirm-flash` 高风险显式确认放行（仅测试/HIL 路径） |
| L4 宿主逃逸 | `SAFETY_DENIED`（exit 4） | M1 无放行开关 |

M4 将把 L2/L3 升级为限位文件 + 绑定操作参数哈希的确认令牌。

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
