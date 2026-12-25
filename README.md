# EmbedPilot

面向 AI Agent 的嵌入式固件调试 CLI（`embedpilot`）。覆盖从烧录、运行控制、日志/串口观测到 HardFault 精确定位与修复复验的完整闭环，支持 **J-Link（SEGGER 官方 GDB Server，免 WinUSB）** 与 **CMSIS-DAP（probe-rs，v1 HID 免 WinUSB）** 双路线、CMSIS-Pack 算法导入、五种 RTOS 任务感知、内嵌 Web GUI、AI Agent Skill 与精简防呆审计。

> **重要约定**
> - **不做 SVD 自动绑定**：SVD 需通过全局 `--svd <芯片.SVD>`（或 `svd list/get --file`）显式传入。`pack import` 会解压 SVD 到本地缓存并在返回中给出 `svd_path`，由你显式传给 `--svd`。
> - **绝不自动切换 WinUSB 驱动**：不执行 Zadig / pnputil。把官方驱动下的 J-Link 传给 `probe-rs` 会返回 `DRIVER_MISMATCH` 并提示改用 `jlink-gdb-server`。
> - **许可证**：项目根目录 `LICENSE` 由项目 owner 在正式发布前选定；打包脚本兼容有无 `LICENSE`/`LICENSE.md` 两种情况并明确提示。第三方组件许可汇总见打包产物中的 `THIRD_PARTY_LICENSES.md`。

## 文档导航

- **用户实操教程（推荐先读）**：[docs/用户指南与实战教程.md](docs/用户指南与实战教程.md) — 15 分钟上手、DWARF 编译要求、HardFault/GDB core 定位、RTT/UART 双向命令、曲线采样、五种 RTOS 实战、AI Agent SOP、Web GUI 与故障排查速查表。
- **AI Agent Skill（SOP 速查）**：[skills/embedpilot/SKILL.md](skills/embedpilot/SKILL.md)（编译期内嵌于二进制，`skill install` 即可安装到客户端目录）。
- **P0 验收报告（实机 HIL 与盲测证据）**：[docs/13_P0验收报告.md](docs/13_P0验收报告.md)
- **P1 规划与边界说明**：[docs/14_P1规划.md](docs/14_P1规划.md)
- 其它内部设计与验收文档：`docs/07_EmbedPilot_产品定义与落地规划.md`、`docs/08_多探针兼容设计.md`、`docs/09_可扩展调试器接入设计.md`、`docs/11_P0开发计划.md`、`docs/12_M1_开发报告与HIL清单.md`。

---

## 1. 功能特性总览

- **多探针与双路线调试**：
  - J-Link：托管 SEGGER 官方 `JLinkGDBServerCL.exe` 提供 GDB RSP 调试，烧录/擦除协调官方 `JLink.exe`（J-Link Commander），保留官方驱动免 WinUSB；长线/信号差时支持 SWD 有界自动降速。
  - CMSIS-DAP / probe-rs 0.32.0：v1 HID 在 Windows 免 WinUSB（同序列号同时存在 v1/v2 时优先 v2 Bulk）；`pack import` 将厂商 CMSIS-Pack（`.pack` 或解压目录）的 PDSC + `.FLM` 转换为 probe-rs target YAML 缓存，免手配 YAML。
  - OpenOCD 通用兜底：托管 `openocd` + GDB RSP；支持 `monitor program` 烧录代码路径（Flash bank 未配置时能力位如实关闭，详见矩阵）。
  - `auto` 按 selector/枚举自动路由（CMSIS-DAP → `probe-rs`，J-Link → `jlink-gdb-server`）；无硬件时可用内置 `fake`（FakeBackend）模拟器跑通全流程。
- **L0–L3 调试与 HardFault 精确定位**：运行/停机/单步/复位、硬件断点（含 ELF/Flash 一致性预检）、内存读写；`diagnose` 逐位解码 CFSR/HFSR 等寄存器、严格 EXC_RETURN 与 `psp_handler_scan` 异常帧定位、stacked PC/LR 映射源码行与函数、SVD 外设/BFAR 反解、最多 3 条按证据排序的根因假设。
- **RTT 双向与流式采集、UART、变量曲线采样**：主机侧读写 SRAM 中 SEGGER RTT 控制块（`rtt read`/`rtt stream`/`rtt write` 双向闭环、`NO_BLOCK_SKIP` 丢包诚实告警、`overflow_suspected`）；UART 枚举/正则早停采集/激励写入（端口独占租约、`--ignore-first-ms` 毛刺过滤）；运行中非停机定时采样变量/结构体字段落盘 CSV 并给统计摘要。
- **五种 RTOS 任务感知**：FreeRTOS、CMSIS-RTOS RTX5、ThreadX、RT-Thread、Zephyr（按 DWARF 解析 TCB/链表偏移），输出任务状态、原始优先级与诚实的栈水位/估算；HardFault 自动关联故障任务；`core dump` 导出 GDB ELF32 ARM `ET_CORE` 与 `.json` manifest。
- **内嵌 Web GUI 五视图**：`embedpilot web --open` 一键打开浏览器，与 CLI 共享同一 daemon 会话和探针租约，不互抢探针；仅监听 `127.0.0.1` + 随机 `#token=` 鉴权，写操作受白名单约束。
- **安全防呆、恢复纪律与审计**：L0–L4 分类、范围硬校验（越界拒绝不钳位）、L2 `--confirm` / L3 `--confirm-flash` / 全片擦除额外 `--confirm-chip-erase`；有界超时恢复（1 次探测 + 1 次受控重连，烧录绝不自动重烧，失败冻结返回 `RECOVERY_EXHAUSTED`）；JSONL 审计 `audit list`。
- **AI Skill 与一键初始化**：Skill 编译期内嵌，`skill install` 干净替换安装（只动 `<目标>/embedpilot/` 不动兄弟 skill）；`setup` 提供默认 dry-run 的本机初始化预览与 `--apply` 应用（用户级 PATH + 默认客户端 Skill 安装）。

---

## 2. 架构与 crate 分层

| Crate | 职责 |
|---|---|
| `ep-core` | 稳定契约：`BackendKind`、`ErrorInfo` + 退出码映射、`Evidence`、`TargetInfo`/寄存器/停止代次 `stop_id` |
| `ep-safety` | 安全分级 L0–L4 与动作分类（`Action` / `SafetyClassifier` / `SafetyPolicy`） |
| `ep-target` | ELF/DWARF（gimli）符号/行号/变量求值/CFI 回溯、SVD/PDSC 解析解码、Cortex-M 故障诊断、五种 RTOS provider |
| `ep-probe` | 探针适配层：`FakeBackend`、`probe-rs 0.32.0`、`JLinkGdbServerBackend`、`OpenOcdBackend`、GDB RSP 客户端与 GDB Server 子进程监督、CMSIS-Pack/FLM 转换与缓存、工具发现与路由 |
| `ep-daemon` | 常驻服务核心：会话/租约/证据/安全门/恢复纪律/审计；RTT/串口/采样后台任务；内嵌 Web GUI 伺服；Windows 命名管道（非 Windows 用 Unix domain socket）JSON-RPC 服务与客户端 |
| `ep-cli` | `embedpilot` CLI：clap 参数与中文帮助、daemon 自动拉起与 JSON-RPC 调用、人类/JSON 渲染；本地纯文件命令（`pack`、`skill install`、`setup` 等）与只读工具路径查找直接本地执行，不打开 USB 或 COM 口 |

目标调试命令都经本地 daemon 的 JSON-RPC 执行：
- 端点：Windows `\\.\pipe\embedpilot-<user>-<hash>`，非 Windows 本地 socket；`--pipe <NAME>` / `EMBEDPILOT_DAEMON_PIPE` 可指定隔离端点。
- 普通目标命令在 daemon 未运行且未设置 `--no-auto-daemon`（或 `EMBEDPILOT_NO_AUTO_DAEMON=1`）时，自动拉起后台 `embedpilot --pipe <pipe> daemon run`。Windows 下用显式句柄列表隔离 + `CREATE_BREAKAWAY_FROM_JOB`（策略禁止时回退普通后台 flags）避免被 Agent 调用方 Job 回收。
- 会话（`session_id`）、目标状态与 `stop_id` 跨 CLI 进程持久保持；同一探针单拥有者租约（TTL 续期，`disconnect` 显式释放），冲突返回 `PROBE_BUSY`（exit 2，`retryable=true`）。

---

## 3. 支持/实测矩阵（诚实区分已实机验证与仅离线测试）

### 3.1 已实机验证（HIL 通过）

| 探针 / 后端组合 | 目标芯片 | 已实机验证的能力 |
|---|---|---|
| **J-Link V9.3 Plus**（SEGGER 官方驱动 + `jlink-gdb-server`） | **GD32F303VE** | 烧录/校验、运行控制（run/halt/step/reset）、UDF 与除零（`DIV_0_TRP`）HardFault 定位到源码行、RTT 读取与 `rtt write` 双向激励回包、运行中采样、CH340 UART（COM6）心跳与 `SELFTEST` 闭环、精简 M4 防呆确认、五视图 Web GUI、四类零人工闭环（编译烧录/运行观察/故障定位/改码修复复验）与 AI Agent 盲测 |
| **CMSIS-DAP v1 HID**（`CMSIS-DAP-JYD`，`probe-rs`） | **N32G451VE** | `pack import` 导入 DFP 免手配 YAML、烧录与校验、修复后的 `run`（DP 重新同步 + DHCSR 运行真实性校验，防假运行）、`rtt read`（自动扫描 CB 与 RdOff 消费游标回写）与 `rtt write`、COM7（CMSIS-DAP VCOM）串口收发、变量采样、HardFault `diagnose` 与 `core dump` |
| **五种 RTOS 任务感知 HIL** | FreeRTOS / RTX5 / ThreadX / RT-Thread 在 **N32G451VE + CMSIS-DAP**；Zephyr 在 **GD32F303VE + J-Link** | `rtos tasks` 五种内核任务枚举与优先级、栈水位（按各内核能力门控）、`CRASH`/`LOWSTACK` 故障任务归因、连续多轮烧录/停机/运行会话稳定性 |

### 3.2 未实机验证 / 仅离线或能力门控测试

- **ST-Link / OpenOCD**：实物 ST-Link 未接入，开发机未安装 OpenOCD；OpenOCD Flash 烧录（`monitor program`）与 GDB RSP 交互仅通过离线 Mock 测试，未做实机验收。
- **CMSIS-DAP 接 GD32F303VE**：未单独跑过该组合（CMSIS-DAP 实测用的是 N32G451VE）。
- **SWO / ITM**：开发板无 SWO 物理接口，`jlink-gdb-server` 下 `trace.swo_itm=false`；只验证了能力门控与 `UNSUPPORTED_CAPABILITY` 降级提示。
- **J-Trace / ETM 指令流跟踪**：未支持。
- **多线程多 `NT_PRSTATUS` core**：暂未实现，当前 `core dump` 只含停机瞬间的 1 个 CPU `NT_PRSTATUS`。

### 3.3 已知稳定性经验

- **J-Link USB 偶发接触不良/假死**（枚举序列号变成 `0` 或 `PROBE_CONNECT_TIMEOUT`）：建议换可靠的 USB 口与短数据线；假死时拔下 USB 等 5–10 秒（必要时断目标板供电一起放电）再插回。
- **J-Link 上用 RTT 命令建议传 `--cb-address`**：先用离线 `embedpilot symbol --elf <固件.axf> --name g_rtt_cb --json` 查出控制块地址，RTT 命令带上 `--cb-address 0x...` 跳过目标运行中的大块 SRAM 扫描。
- **CMSIS-DAP + N32G451VE** 实测连接与运行非常稳定。

---

## 4. 快速开始

### 路径 A：绿色 zip 解压即用（推荐，不需要 Rust）

1. 用 `python scripts/package_release.py` 生成（或从发布渠道获取）`EmbedPilot-<version>-windows-x86_64.zip`，解压到任意目录。
2. 进入解压目录（里面已有 `embedpilot.exe`、`README.md`、教程与 Skill 副本）。Windows 下建议直接在该目录打开 PowerShell：

```powershell
# 查看版本与主机自检（默认 doctor 不打开 USB、不启动 GDB Server）
.\embedpilot.exe --version
.\embedpilot.exe doctor --json

# 可选：初始化 PATH 与 AI Skill（默认 dry-run 只读预览，不修改注册表或磁盘）
.\embedpilot.exe setup --json

# 确认计划后加 --apply 真正执行（仅改用户级 HKCU PATH + 安装到已存在的客户端 skills 目录）
.\embedpilot.exe setup --apply --add-to-path --install-skill --json
# 注意：已打开的终端不会自动继承新 PATH，请新开终端后直接使用 `embedpilot` 命令
```

J-Link 用户请先在本机安装 SEGGER 官方 J-Link Software Pack（保留官方驱动）；CMSIS-DAP v1 用户免装 WinUSB。

### 路径 B：从源码构建

```powershell
cargo build --release --bin embedpilot
$ep = ".\target\release\embedpilot.exe"

& $ep doctor --json
& $ep doctor --backend fake --json   # 无硬件模拟器自检
```

### 常用命令快速示例

以下命令均真实存在（所有 flag 可用 `embedpilot <cmd> --help` 核对）。示例中的 `path/to/...`、`<SN>` 请替换为实际值：

```powershell
# 1) CMSIS-Pack Flash 算法导入本地缓存（纯本地，不走 daemon、不碰硬件）
embedpilot pack import path/to/GD32F30x_DFP-2.2.1.pack --target GD32F303VE --json
embedpilot pack list --json

# 2) 建立调试会话（--svd 显式传入，不做自动绑定；也可传 --probe <SN> 指定多探针中的某一个）
embedpilot connect --backend probe-rs --probe cmsisdap:<SN> --target N32G451VE --session bench1 --elf path/to/app.axf --svd path/to/chip.svd --json
# J-Link 对应：--backend jlink-gdb-server --probe jlink:<SN>

# 3) 烧录并运行（L3 需 --confirm-flash）
embedpilot flash --file path/to/app.bin --confirm-flash --session bench1 --json
embedpilot run --session bench1 --json

# 4) RTT 日志与双向命令（J-Link 运行中可加 --cb-address 跳过 RAM 扫描）
embedpilot rtt read --session bench1 --channel 0 --max-bytes 4096 --json
embedpilot rtt write --session bench1 --channel 0 --data "PING\n" --confirm --read-ms 600 --json

# 5) RTOS 任务列表与 HardFault 定位 / core 导出
embedpilot rtos tasks --session bench1 --elf path/to/app.axf --rtos auto --halt --json
embedpilot halt --session bench1 --json
embedpilot diagnose --session bench1 --elf path/to/app.axf --svd path/to/chip.svd --json
embedpilot core dump --session bench1 --elf path/to/app.axf --out crash.core --json

# 6) 运行中变量采样（落盘 CSV）
embedpilot sample --session bench1 --elf path/to/app.axf --symbols g_tick,g_wave --duration 5 --period-ms 100 --json

# 7) Web GUI（打印带 #token= 的 URL 并用默认浏览器打开）
embedpilot web --open

# 8) AI Skill 安装与本机 setup（纯本地，不走 daemon）
embedpilot skill install --dir ./.claude/skills --json
embedpilot setup --json

# 9) 审计回看与资源释放
embedpilot audit list --session bench1 --limit 20 --json
embedpilot disconnect --session bench1 --json
embedpilot daemon stop --json
```

---

## 5. 后端与驱动策略（免 WinUSB 优先）

| `--backend` | 实现 | 驱动/工具策略 |
|---|---|---|
| `jlink-gdb-server` | 托管官方 `JLinkGDBServerCL.exe` + 共享 GDB RSP | J-Link 默认：保留 SEGGER 官方驱动、免 WinUSB；参数 `-device/-if SWD/-speed/-port/-nogui/-silent/-localhostonly/-USB <SN>` 与 `--attach-only` 时的 `-noreset` |
| `probe-rs` | `probe-rs 0.32.0`（`builtin-targets`, `cmsisdap_v1`, `builtin-formats`） | CMSIS-DAP 默认：v1 HID 原生免 WinUSB；同序列号优先 v2 Bulk；支持 `pack import` 本地 target YAML 缓存自动加载 |
| `openocd` | 托管 `openocd -f <temp cfg>` + GDB RSP | 通用兜底：临时 cfg 绑定 `127.0.0.1` + 动态端口；通用 cfg 未配 flash bank 时 `flash_program=false`，支持 flash bank 时走 `monitor program` |
| `fake` | 内置 `FakeBackend`（GD32F303VE 模拟） | 无硬件，完整 L0–L3 与故障注入回归 |
| `auto` | daemon 按 selector/枚举路由 | CMSIS-DAP → `probe-rs`；J-Link → `jlink-gdb-server`；ST-Link/其它 → `openocd` |

### 5.1 J-Link 协调烧录流程

`flash` / `erase` 通过 L3 确认门与 Flash 范围硬校验后：
1. 暂停 GDB RSP 会话并停止 `JLinkGDBServerCL.exe` 释放探针。
2. 调用官方 `JLink.exe -CommanderScript <script> -ExitOnError 1 -AutoConnect 1 -NoGui 1`（有界超时）执行 `loadfile`/`verify` 或 `erase`。
3. 严格校验退出码与输出正向标记，失败返回 `FLASH_VERIFY_FAILED`（exit 2），绝不假报成功。
4. 结束后重新拉起 GDB Server 并恢复会话（`stop_id` 递增）。

### 5.2 probe-rs 目标解析与 `run` 真实性

- 目标解析优先级：显式 `EMBEDPILOT_PROBE_RS_TARGET_YAML` > 内置带 Flash 算法的目标 > `pack import` 本地缓存（`--dir` 或 `EMBEDPILOT_TARGET_CACHE_DIR` 或 `%LOCALAPPDATA%\EmbedPilot\targets`）。
- `TargetInfo` 的 RAM/Flash 大小从 `Target.memory_map` 同步（如 N32G451VE 自动为 96KB `0x18000`）。
- `connect`/`reset`/`flash` 后的 `run` 做 DP 重新同步并回读 `DHCSR` 验证确实恢复运行，未运行返回 `RESUME_NOT_RUNNING`（exit 2），不谎报。

---

## 6. 安全策略（防手滑、防重试风暴、留审计）

安全定位是保护正常开发/AI 操作不误伤板子与主机，而不是阻挡本机已有 shell 权限的恶意进程（不用重型参数哈希令牌或签名 TOML）。所有拦截在 daemon 调后端前执行：

| 级别 | 默认行为 | 防呆显式确认开关（非授权令牌） |
|---|---|---|
| L0 只读 | allow（受地址范围合法性约束） | — |
| L1 执行状态改变（run/halt/step/reset/断点） | allow（需会话持有探针租约） | — |
| L2 运行时写入（`write-mem` 写 RAM/受控外设窗口、`serial write`、`rtt write`） | `CONFIRMATION_REQUIRED`（exit 4） | `--confirm`（`write-mem` 单次 ≤64KiB） |
| L3 Flash 烧录 / 范围擦除（`flash` / `erase`） | `SAFETY_DENIED`（exit 4） | `--confirm-flash`；`erase --all` 另需 `--confirm-chip-erase` |
| L4 宿主逃逸 | `SAFETY_DENIED`（exit 4） | 永久禁用，无 CLI 放行开关 |

- **范围硬校验（越界不钳位、不交给官方烧录器兜底）**：`write-mem` 仅允许会话 `TargetInfo` 的 SRAM 区间与受控外设窗口（如 `0x40000000..0x40100000`），越界返回 `MEMORY_OUT_OF_RANGE`（exit 2）；`flash` 与 `erase` 越出 Flash 区间返回 `FLASH_RANGE_INVALID`（exit 2）。
- **有界恢复纪律**：传输超时/断连后 daemon 自动执行至多 1 次轻量状态探测 + 至多 1 次受控重连（`flash`/`erase` 失败绝不自动重放）；再失败即冻结会话并返回 `RECOVERY_EXHAUSTED`（exit 2，`retryable=false`，零后端 I/O），直到显式 `disconnect` 或重新 `connect`。此时应请人检查/拔插 USB，切勿写循环重试。
- **JSONL 审计**：所有 RPC（含被拒绝请求）写入审计日志，用 `embedpilot audit list [--session <ID>] [--limit N] [--safety-level L0..L4] --json` 查询。

---

## 7. RTT、UART、采样与 Web GUI 要点

- **RTT**（`rtt read` / `rtt stream` / `rtt write` / `rtt stop`）：主机侧扫描或按 `--cb-address` 定位 `"SEGGER RTT"` 控制块；`rtt read` 消费并回写 `RdOff`（固有消费语义，无需 `--confirm`）；`NO_BLOCK_SKIP` 缓冲满丢数据在 `warnings` 中明确提示，`overflow_suspected` 标识疑似溢出。`rtt write` 写 Down 推进 `WrOff`（满缓冲报 `RTT_DOWN_FULL`），`--read-ms` 收 Up 回包。
- **UART**（`serial list` / `capture` / `write` / `stop`）：按端口名维护单拥有者租约，冲突返回 `SERIAL_PORT_BUSY`；`serial list` 区分 USB 转串口（CH340 等）与调试器 VCOM。`capture` 为 L0 不占探针租约，支持 `--until <REGEX>` 早停和 `--ignore-first-ms` 丢弃开头毛刺；`write` 为 L2 需 `--confirm`，支持 `--capture-ms` 收回包。
- **变量采样**（`sample` / `sample stop`）：`--symbols`（支持点号结构体字段路径）+ `--duration` + `--period-ms`，运行中只读内存并落盘 CSV（表头 `seq,t_ms,...`），返回每列 `count/min/max/mean/first/last` 与 `missed_period_estimate`；非 SRAM 地址拒绝以防 MMIO 副作用。Web GUI 实时曲线 Tab 同步显示。
- **Web GUI 五视图**：**概览与自检**、**实时曲线**、**日志台**、**故障现场**、**操作审计时间线**。仅监听 `127.0.0.1`，URL fragment `#token=` 携带随机 32 字节令牌（前端经 `Authorization: Bearer` 发送），`/api/action` 仅放行只读现场、运行控制、断点与采样/RTT 监听白名单动作，不开放烧录/写内存。

---

## 8. 本机初始化 `setup` 与绿色发布打包

### 8.1 `embedpilot setup`

纯本地命令（不走 daemon、不启动 GDB Server、不打开 USB 或串口）：

- **默认 dry-run**：`embedpilot setup [--json]` 只读输出计划与状态：`current_exe`、`exe_dir`、`path_already_configured`、`actions[]`、`skill_targets`、`environment_tools`（仅检查 `JLinkGDBServerCL.exe`/`JLink.exe`/`openocd` 文件是否存在）、`svd_hint` 与 `warnings`。
- **参数**：
  - `--apply`：真正执行选中的动作（`dry_run=false, applied=true`）。
  - `--add-to-path`：把 exe 所在目录追加到用户级 `HKCU\Environment\Path`（不改 HKLM、保留原 `%VAR%` 字面量、写为 `REG_EXPAND_SZ`、大小写不敏感去重），写后广播 `WM_SETTINGCHANGE`；已打开终端需重开才继承新 PATH。
  - `--remove-from-path`：从用户 PATH 移除该目录（与 `--add-to-path` 互斥）。非 Windows 不修改 dotfile，返回 `status="unsupported"` 和 `export PATH=...` 提示（exit 0）。
  - `--install-skill`：安装内嵌 Skill 到已存在的 `~/.claude/skills`（当 `~/.claude` 存在时）以及已存在的 `~/.gemini/skills`、`~/.codex/skills`、`~/.cursor/skills`；无默认目标时不乱建目录并提示用 `--skill-dir`。
  - `--skill-dir <DIR>`：只安装到 `<DIR>/embedpilot/`（单独指定 `--skill-dir` 即视为请求安装 Skill）。

### 8.2 绿色发布包打包

跨平台 Python 标准库脚本：

```powershell
# 完整 release 构建并打包（默认输出 target/release-packages）
python scripts/package_release.py

# 跳过构建、使用已编译好的 debug 二进制打包冒烟
python scripts/package_release.py --skip-build --profile debug --out-dir target/pkg-smoke
```

生成 `EmbedPilot-<version>-windows-x86_64/` 目录、同名 `.zip` 与 `.zip.sha256`（stdout 最后一行为结果 JSON）。zip 内含 `embedpilot.exe`、`README.md`、`docs/用户指南与实战教程.md`、`examples-rtos-README.md`、`skills/embedpilot/`、`THIRD_PARTY_LICENSES.md` 与根 `LICENSE`（若仓库根目录存在；缺失时 stderr 醒目警告且 JSON 中 `project_license_present=false`，绝不伪造）。打包前强制自检并拒绝 `JLink*.dll`/`JLinkARM.dll`/`JLinkGDBServer*`、`.pack`、`.flm`、`.git`/`target` 目录等禁入内容。

---

## 9. 环境变量

| 变量 | 作用 |
|---|---|
| `EMBEDPILOT_SESSION` | 默认会话 ID（等价 `--session`） |
| `EMBEDPILOT_DAEMON_PIPE` | daemon 管道/套接字名（等价 `--pipe`） |
| `EMBEDPILOT_NO_AUTO_DAEMON=1` | 禁止 CLI 自动拉起 daemon |
| `EMBEDPILOT_NO_WEB=1` | 启动 daemon 时不启用内嵌 Web GUI（可用 `web --start` 动态开启） |
| `EMBEDPILOT_SVD` | 默认 SVD 文件路径（仍建议显式 `--svd`） |
| `EMBEDPILOT_CMSIS_PACK_DIR` | CMSIS-Pack 解压目录（配合 PDSC 解析 SVD） |
| `EMBEDPILOT_TARGET_CACHE_DIR` | `pack import/list` 与 probe-rs 自动加载的 target YAML 缓存根目录 |
| `EMBEDPILOT_PROBE_RS_TARGET_YAML` | 显式指定 probe-rs 目标 YAML 路径 |
| `EMBEDPILOT_JLINK_GDB_SERVER` | 覆盖 `JLinkGDBServerCL.exe` 完整路径 |
| `EMBEDPILOT_JLINK_EXE` | 覆盖 `JLink.exe` 完整路径 |
| `EMBEDPILOT_OPENOCD` | 覆盖 `openocd` 可执行文件路径 |
| `EMBEDPILOT_OPENOCD_TARGET_CFG` | OpenOCD 目标配置脚本（等价 `--openocd-target-cfg`） |
| `EMBEDPILOT_SKIP_USB_ENUM=1` | 测试隔离：跳过真实 USB 枚举，返回 0 探针 + 告警 |
| `EMBEDPILOT_AUDIT_DIR` | 覆盖审计日志目录（等价 `--audit-dir`） |

示例固件构建脚本额外支持的环境变量（不再回退到个人本机路径）：`N32_SDK_DIR` / `SDK_DIR` / `GD32_SDK_DIR`（SDK 根目录）、`FREERTOS_KERNEL_DIR`（FreeRTOS 源码）、`KEIL_ROOT`（AC6 ARMCLANG 目录）、`ARM_TOOLCHAIN_DIR`、`CMSIS_ROOT`（CMSIS 6 根目录，供 RTX5 用）、`GNUARMEMB_TOOLCHAIN_PATH`（Zephyr xPack GNU Arm 工具链）、`PYTHON_EXE`（Zephyr 创建 venv 的解释器）。详见教程七。

---

## 10. 测试、CI 与质量门禁

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
python -m unittest
# 等价显式运行两个 Python 测试模块：
# python -m unittest scripts/m6-acceptance/test_run_hil_offline.py scripts/test_package_release.py
```

- **零硬件依赖**：所有 Rust 测试使用 `FakeBackend`、Mock GDB Server、仓库内 DWARF/SVD fixture 与运行时临时生成的合成 FLM/Pack，不打开真实探针或 COM 口，也不依赖本机 `D:`/`C:\Users\...` 下的外部文件。
- **J-Link 单元测试说明**：`ep-probe` 的 J-Link 失败/超时测试使用临时目录里的假 GDB Server 脚本（`.cmd`/`.sh`）模拟日志，绝不调用真实 `JLinkGDBServerCL.exe`。
- **Windows Job Object 测试**：`crates/ep-cli/tests/job_breakaway.rs` 带 `#![cfg(windows)]` 门控。
- **GitHub Actions**：`.github/workflows/ci.yml` 主门禁运行在 `windows-latest`（项目 100% 实测平台），依次执行 fmt、clippy、`cargo test --workspace`、`cargo build --bin embedpilot`、`python -m unittest` 与 release zip 打包冒烟（`--skip-build --profile debug`）。
