---
name: embedpilot
description: Embedded firmware debugging, flash programming, run control, HardFault diagnosis, RTT/UART logging, serial stimulus and live variable sampling via the EmbedPilot CLI (`embedpilot`). Use when working on Cortex-M / GD32 boards, J-Link or CMSIS-DAP probes, SWD debug, flashing .bin/.elf/.hex, RTT/serial logs, HardFault root-cause, or variable curves. 嵌入式调试、烧录、RTT/串口观测、HardFault 定位与变量采样。
---

# EmbedPilot 嵌入式闭环调试 SOP

## 1. 适用场景与客户端中立前提

当用户要求编译、烧录、连接调试器、读取运行日志、注入串口命令、抓取 HardFault、查看外设寄存器或采样变量曲线时使用本 Skill。

- **环境前提**：你运行在带 shell 的 Agent 客户端（Claude Code / Antigravity / Codex / Cursor 等），本机连接了调试探针（J-Link / CMSIS-DAP / ST-Link）与目标串口。
- **入口**：`embedpilot` CLI。所有目标命令通过本地常驻 daemon 执行，探针单拥有者租约保护。
- **输出与状态约定**：
  - 默认带 `--json`，stdout 输出单个 JSON 对象；错误也是合法 JSON（`code`、`category`、`message`、`retryable`、`next_action`、`requires_confirmation`）。
  - 跨命令保持同一调试会话：在 `connect` 时指定 `--session <ID>`，后续每条命令带 `--session <ID>`（或设置环境变量 `EMBEDPILOT_SESSION`）。
  - 多探针/并行台架隔离：使用 `--pipe <NAME>`（或 `EMBEDPILOT_DAEMON_PIPE`）连接隔离 daemon 端点，用完执行 `daemon stop --pipe <NAME>` 清理。
  - `--help` 是权威手册。未在下面速查表列出的参数先跑 `embedpilot <cmd> --help`（如 `embedpilot flash --help`） 确认，绝不猜测参数名。EmbedPilot 没有内置编译命令，编译直接用你的 shell 跑工程构建命令。

## 2. 标准闭环 SOP（严格按顺序推进，每步核对判据）

### Step 0：安装本 Skill（首次或更新时）
```bash
embedpilot skill install --dir ./.claude/skills --json
```
也可省略 `--dir` 按自动检测优先级安装（详见 `--help`）。
新机器还可用 `embedpilot setup` 做初始化预览（默认 dry-run，零写入）：`embedpilot setup --json`；确认计划后执行 `embedpilot setup --apply --add-to-path --install-skill`（把 exe 目录加入用户级 HKCU PATH 并安装 Skill 到已存在的客户端目录，需新开终端生效 PATH）。

### Step 1：环境自检 `doctor`
```bash
embedpilot doctor --json
embedpilot doctor --backend jlink-gdb-server --probe-open --json
```
检查项：
- `environment.probe_rs.probes`：探针枚举列表、`family`（`jlink` / `cmsis_dap` / `stlink`）、`recommended_backend`、序列号。
- `environment.jlink_gdb_server.found` 与 `jlink_exe.found`：SEGGER 官方 `JLinkGDBServerCL.exe` / `JLink.exe` 是否找到。
- `environment.driver_guidance`：J-Link 官方驱动说明（绝不自动切 WinUSB）。
- 默认 `doctor` 不打开 USB；`--probe-open` 才做有硬超时的 GDB Server 启动探测。

### Step 2：连接探针 `connect`（后端路由要选对）
- **J-Link（默认）**：用 `--backend jlink-gdb-server`（官方 GDB Server，保留 SEGGER 驱动、免 WinUSB）或 `--backend auto`。
- **CMSIS-DAP**：用 `--backend probe-rs`（v1 HID 在 Windows 原生免 WinUSB）。
- **指定探针**：多探针同接时用 `--probe <serial>`（或 `jlink:<SN>` / `cmsisdap:<SN>`）。
- **保现场连接**：调试正在跑死的固件、不想复位目标时用 `--attach-only`（不擦 Flash、不复位，停机在当前 PC；普通 `connect` 默认复位并停机在复位向量）。

```bash
embedpilot connect --backend jlink-gdb-server --probe <SN> --session bench1 --json
# 或保现场附着：
embedpilot connect --backend jlink-gdb-server --attach-only --session bench1 --json
```
核对返回：`session_id`、`stop_id`、`target.part`（必须是预期芯片，如 `GD32F303VE`）、`capabilities.trace.swo_itm`、`lease.lease_id`。

### Step 3：编译固件（用工程自己的构建系统，经 shell 执行）
EmbedPilot 不内置 build 子命令。直接在 shell 运行工程构建命令，例如：
- `cmake --build build --target app`
- `ninja -C build`
- Keil 命令行或工程 Makefile 构建命令
产物确认存在：`.bin`（烧录用）与 `.elf` / `.axf`（符号、源码行、变量采样、故障定位用；建议调试构建 `-O0 -g`）。

### Step 4：烧录 Flash `flash`
常规开发任务中用户已要求烧录时，直接带 `--confirm-flash` 完成闭环，**不要每一步都停下来问人**。
`--confirm-flash` 是防呆显式确认开关（非授权令牌）；`--dry-run` 可先预览计划与范围。
- `.bin` 默认起始地址 `0x08000000`（可用 `--address` 指定）；`.hex` / `.elf` 按文件内地址段烧录。
- OpenOCD 烧录走现有会话 `monitor program`；非确认映射芯片必须显式给 `--openocd-target-cfg <cfg>`（勿盲猜 GD32F30x 的 cfg）。J-Link 长线/干扰连接目标失败时自动降速（也可显式 `--speed <khz>`）。
- daemon 在调用烧录器前做 Flash 区间硬校验（越界返回 `FLASH_RANGE_INVALID` exit 2，绝不传给官方烧录器）。

```bash
embedpilot flash --file build/app.bin --confirm-flash --session bench1 --json
embedpilot flash --file build/app.bin --dry-run --session bench1 --json
```
检查：`bytes_written`、`verified == true`、`stop_id` 变化。烧录失败后 daemon 绝不自动重烧，先看错误码处理（勿写循环重烧）。

### Step 5：运行与确认“真的在跑” `run` / `halt` / `state`
`flash` 后目标通常停在复位态。执行 `run` 让固件跑起来，再用两次间隔观测确认计数器/系统节拍增长，而不是只看单次快照：

```bash
embedpilot run --session bench1 --json
# 通过 RTT 日志序列号递增或两次 read-mem 读取 RAM 计数器确认增长
embedpilot rtt read --session bench1 --channel 0 --max-bytes 4096 --json
embedpilot halt --session bench1 --json
embedpilot state --session bench1 --elf build/app.elf --json
```
检查 `state`：`run_state`、寄存器 `registers.pc`、`fault_summary.active_fault`、`warnings` 与 `elf_check.elf_matches_target`。只读 `state`/`halt` 不改变固件逻辑（halt 会停核，观测运行期计数请用 `read-mem` 或 `rtt read` 在运行中读）。

### Step 6：运行期观测（RTT / UART 串口 / 变量采样）

**RTT（首选无额外串口线日志，前提固件集成 SEGGER RTT）**：
```bash
embedpilot rtt read --session bench1 --channel 0 --max-bytes 4096 --regex "TICK|ERROR" --json
embedpilot rtt stream --session bench1 --channel 0 --duration 5 --interval-ms 50 --events ndjson
# 主机向 RTT Down 0 写激励（L2 需 --confirm；--read-ms 会读 Up 0 推进其 RdOff 并收回包）：
embedpilot rtt write --session bench1 --channel 0 --data "PING\n" --confirm --read-ms 600 --json
```
- `rtt read` / `rtt stream` 读取 Up 通道并回写 `RdOff`（无需 `--confirm`）；默认 `NO_BLOCK_SKIP` 缓冲满丢数据，注意看 `overflow_suspected` 与 `warnings`。
- `rtt write` 写 Down 环形缓冲并推进 `WrOff`（L2，必须 `--confirm`；`--dry-run` 无需确认且不写内存；`--data` 与 `--hex` 二选一，单次 ≤16 KiB）。满缓冲报 `RTT_DOWN_FULL`（exit 2，可重试，绝不覆盖未读字节）。`--read-ms` 读 Up 回包时**会像 `rtt read` 一样消费并推进 Up 的 `RdOff`**。

**UART 串口（先 `serial list` 区分 CH340 目标串口与 J-Link VCOM，防串台）**：
```bash
embedpilot serial list --json
embedpilot serial capture --port COM6 --baud 115200 --duration 5 --until "READY|PASS" --session bench1 --json
embedpilot serial write --port COM6 --data "PING\n" --confirm --capture-ms 500 --json
```
- `serial write` 是 L2 外部激励注入，必须带 `--confirm`；会驱动外部电路的命令（电机、继电器、电源）先评估风险，危险动作先问人。

**实时变量采样（不改固件、不停机，后台落盘 CSV）**：
```bash
embedpilot sample --session bench1 --elf build/app.elf --symbols g_tick,g_state --duration 5 --period-ms 100 --json
```
返回统计摘要（每列 `count/min/max/mean/first/last`、`missed_period_estimate`）与 `file`（CSV 路径）。不要把 CSV 全文读进对话，按需读摘要或分析文件。

### Step 7：异常定位 `diagnose` 与 HardFault 证据链
当目标停住、进入 HardFault 或行为异常时：
```bash
embedpilot halt --session bench1 --json
embedpilot diagnose --session bench1 --elf build/app.elf --svd GD32F30x_HD.svd --json
embedpilot periph --session bench1 --peripheral GPIOD --register CTL0 --json
```
- 必须先 `halt`（`diagnose` 在目标 running 时返回 `TARGET_RUNNING` exit 2）。
- 读 `diagnosis.fault_location`（stacked PC→函数与源码行）、`diagnosis.hypotheses`（按证据排序，CFSR 寄存器位假设在前，每条含 `summary`、`confidence` 与建议的下一步命令）与 `fault_registers`（CFSR/HFSR/BFAR/MMFAR）。
- **RTOS 故障任务关联（五种内核）**：若 ELF 检测到支持的 RTOS（`freertos`/`rtx5`/`threadx`/`rtthread`/`zephyr`）且 `active_fault=true`，`diagnose` 会自动在 `diagnosis.rtos` 输出 `rtos_kind`、`fault_task`（匹配方法 `psp_in_task_stack` / `exception_frame_sp_in_task_stack` / `current_tcb_fallback` 与置信度）；有可靠栈水位且余量低时追加 `RTOS_STACK_LOW` 假设（排在 CFSR 位假设之后），普通 HardFault 定位与 `hypotheses` 字段保持向后兼容。
- **任务水位与 ELF core 导出**（HardFault 定位与栈溢出排查利器）：
  ```bash
  embedpilot rtos tasks --session bench1 --elf build/app.elf --json
  embedpilot rtos tasks --session bench1 --elf build/app.elf --rtos auto --halt --json
  embedpilot core dump --session bench1 --elf build/app.elf --out crash.core --json
  embedpilot core dump --session bench1 --elf build/app.elf --halt --out crash.core --json
  ```
  - `rtos tasks`：支持 FreeRTOS、RTX5（`osRtxInfo`）、ThreadX（`_tx_thread_created_ptr`）、RT-Thread（`_object_container`）与 Zephyr（`_kernel.threads`），按 DWARF 动态偏移解析，返回顶层 `rtos_kind` 与 `tasks[]`（`name/state/priority/stack_base/stack_size/stack_free_bytes`；另含 `state_raw`）。默认 `--rtos auto`（FreeRTOS→RTX5→ThreadX→RT-Thread→Zephyr），也可显式 `--rtos freertos|rtx5|threadx|rtthread|zephyr`（不匹配时 `detected=false` + warning）。目标 running 未加 `--halt` 返回 `TARGET_RUNNING` exit 2（`--halt` 为短暂停机 L1）。
  - 优先级方向：FreeRTOS 数字越大优先级越高；**RT-Thread、Zephyr、RTX5 数字越小优先级越高**（字段照实输出原始数值，不颠倒）。
  - 栈水位诚实性：FreeRTOS 扫 `0xA5` 历史峰值余量；RTX5 在 `OS_STACK_WATERMARK` 开启时扫 `0xCC` 填充（跳过栈底 `0xE25A2EA5` 魔术字），未开启时为 `null`；**ThreadX 无保证默认填充水位，`stack_free_bytes` 恒为 `null`**（附 `stack_free_note`/warnings 说明），`stack_used_current_estimate_bytes` 仅为当前 SP 瞬时估算；RT-Thread 扫内核 `'#'`（`0x23`）填充；Zephyr 需 `CONFIG_THREAD_MONITOR=y`（否则 `detected=false` 并在 warning 提示）与 `CONFIG_INIT_STACKS=y`+`CONFIG_THREAD_STACK_INFO=y`（未开时水位 `null`，扫描开启时按 `0xAA` 填充）。
  - `core dump`：导出 GDB ELF32 ARM `ET_CORE`（含 `PT_NOTE` 的 `NT_PRSTATUS` 寄存器与 SRAM `PT_LOAD`）并写同名 `.json` manifest（寄存器快照 + `rtos_kind` + RTOS 任务摘要 `rtos`）。默认采整个目标 SRAM；单次自定义 `--address --length` 上限 16MiB，`--include-flash` 可加 Flash 段。同样遵循 running 无 `--halt` 拒绝与单 `stop_id` 纪律。
- 所有证据以同一 `stop_id` 为准；若返回 `MIXED_STOP_STATE`（抓取期间目标状态变化），重新 `halt` 后再读。
- 结合源码仓库阅读对应函数，做**最小范围**修复，不要顺手大改无关代码。

### Step 8：修复复验与释放资源
1. 最小改码 → 重新执行 Step 3 编译命令。
2. `embedpilot flash --file build/app.bin --confirm-flash --session bench1 --json`。
3. `run` + RTT/串口/采样复跑原来的失败断言，确认故障消失且指标正常。
4. 任务结束释放探针与串口租约：
   ```bash
   embedpilot disconnect --session bench1 --json
   ```
   若忘记 `disconnect`，探针租约有 TTL（默认 300 秒）会在超时后自动释放；但任务收尾应显式 `disconnect` 方便下一位使用者。

## 3. 极简命令速查表（全部真实存在；详细参数以 `--help` 为准）

| 子命令 | 意图与最常用参数 | 安全级别 / 确认标志 | 关键 JSON 输出字段 |
|---|---|---|---|
| `doctor` | 自检探针/工具/驱动说明；`--probe-open` 启动探测 | L0（只读） | `checks`, `environment`, `capabilities`, `target` |
| `connect` | 建会话与租约；`--backend`、`--probe`、`--attach-only` | L1 | `session_id`, `stop_id`, `lease`, `target` |
| `disconnect` | 断开并释放租约与串口占用（坏状态也可执行清理） | L1 | `session_id`, `disconnected` |
| `daemon start/status/stop` | 后台 daemon 生命周期；隔离端点配 `--pipe` | 本地进程管理 | `running`, `pid`, `active_sessions`, `active_leases` |
| `run` / `halt` | 恢复运行 / 停止目标（halt 返回新 `stop_id`） | L1 | `state`, `stop_id`, `pc`, `stop_reason` |
| `step` | 单步；`--count <N>`（1..=100000） | L1 | `pc`, `stop_id` |
| `reset` | 复位停机在复位向量 | L1 | `pc`, `stop_id` |
| `state` | 同一 `stop_id` 现场摘要；配 `--elf`/`--svd`/`--depth` | L0（只读） | `registers`, `stack_trace`, `locals`, `elf_check`, `warnings` |
| `diagnose` | HardFault 定位与排序假设；支持 FreeRTOS/RTX5/ThreadX/RT-Thread/Zephyr 下附 `diagnosis.rtos` 故障任务；配 `--elf`/`--svd` | L0（需 halted） | `diagnosis.hypotheses`, `diagnosis.rtos`, `exception_frame` |
| `rtos tasks` | 列 FreeRTOS/RTX5/ThreadX/RT-Thread/Zephyr 任务与栈水位；`--elf`、`--rtos auto`（可选值 `auto`/`freertos`/`rtx5`/`threadx`/`rtthread`/`zephyr`）、`--halt` | L0（`--halt` 为 L1） | `rtos_kind`, `tasks`, `task_count`, `detected`, `stop_id` |
| `core dump` | 导出 ELF32 ARM core 与 `.json` manifest；`--out`、`--address`/`--length`、`--include-flash`、`--halt` | L0（`--halt` 为 L1） | `file`, `manifest_file`, `size_bytes`, `segments` |
| `symbol` | 符号/地址反查源码行；`--elf` + `--name` 或 `--address`（二选一）；`--name` 命中时顶层 `address` 与 `symbol.address` 一致 | L0 | `address`, `symbol`, `location`, `function`, `elf_check` |
| `svd list` / `svd get` | 离线查 SVD 外设/寄存器/位域；`--file`、`--peripheral`、`--register` | L0（离线） | `peripherals`, `registers`, `decoded` |
| `periph` | 在线按 SVD 解码读外设；`--peripheral`、`--register`（或 `--raw-value` 离线解码） | L0（需 halted） | `registers[].raw_hex`, `registers[].decoded` |
| `flash` | 烧录 `.bin/.hex/.elf`；`--file`、`--address`（bin 默认 `0x08000000`） | L3 需 `--confirm-flash` | `bytes_written`, `verified`, `stop_id` |
| `erase` | 范围擦 `--address --length`；全片擦 `--all` | L3 需 `--confirm-flash`；`--all` 另需 `--confirm-chip-erase` | `chip_erase`, `verified`, `address`, `length` |
| `read-mem` | 读内存；`--address --length`（>256B 落盘产物） | L0 | `data_hex` 或 `artifact` |
| `write-mem` | 写 SRAM / 受控外设窗口；`--address --data`（<=64KiB） | L2 需 `--confirm` | `bytes_written`, `verified` |
| `break set/clear/list` | 硬件断点；`set` 用 `--address` 并返回 `precheck` | L1（list 为 L0） | `breakpoints`, `precheck.warnings`, `precheck.elf_matches_target` |
| `rtt read` / `rtt write` / `rtt stream` / `rtt stop` | RTT 读取（消费 RdOff）/ Down 写入（推进 WrOff）/ 后台流；`--channel`、`--data`/`--hex`、`--read-ms` | read/stream L0；`write` L2 需 `--confirm` | `bytes_read`, `bytes_written`, `reply_preview`, `overflow_suspected` |
| `serial list/capture/write/stop` | 串口枚举/采集（`--until` 早停）/激励（`--data`） | list/capture L0；write L2 需 `--confirm` | `ports`, `head_preview`, `tail_preview`, `matched` |
| `sample` / `sample stop` | 实时变量采样到 CSV；`--symbols`、`--duration`、`--period-ms`、`--elf` | L0（运行期只读） | `stats`, `samples`, `file`, `missed_period_estimate` |
| `audit list` | 查操作审计；`--session`、`--limit`（默认 50 最大 1000）、`--safety-level` | L0（只读日志） | `entries[]`（`ts`, `method`, `safety_level`, `outcome`, `exit_code`, `args_summary`） |
| `web` | 获取内嵌 Web GUI 回环 URL（含 `#token=`）；`--open` 打开浏览器 | L0（本地回环+令牌） | `running`, `url`, `listen`, `port` |
| `skill install` | 安装内嵌 Skill；`--dir`（别名 `--dest`）指定 skills 根目录 | 纯本地文件写入（不走 daemon） | `installed`, `target_dir`, `files`, `file_count` |
| `setup` | 本机初始化预览/应用：`--apply`、`--add-to-path`、`--remove-from-path`、`--install-skill`、`--skill-dir` | 默认 dry-run 零写入（纯本地，不走 daemon） | `dry_run`, `applied`, `actions`, `path_already_configured` |
| `pack import` / `pack list` | 导入 CMSIS-Pack Flash 算法缓存供 probe-rs 免手配 YAML；`--target` 指定芯片、`--dir` 缓存根目录 | L0 纯本地（不走 daemon） | `imported`, `yaml_path`, `svd_path`, `families` |

常用补充示例（单步、复位、断点预检、内存读写、符号与 SVD 速查）：
- 单步与复位：`embedpilot step --session bench1 --count 1 --json`、`embedpilot reset --session bench1 --json`
- 断点设置与清理：`embedpilot break set --session bench1 --address 0x08000410 --elf build/app.elf --json`、断点列表用 `embedpilot break list --session bench1 --json`（`break clear` 清除指定地址）。
- 内存直读直写（仅调试用）：`embedpilot read-mem --session bench1 --address 0x20000000 --length 16 --json`、`embedpilot write-mem --session bench1 --address 0x20000000 --data deadbeef --confirm --json`（严禁写 Flash 或超界地址）。
- 范围擦除（日常优先让 `flash` 处理，慎用全片擦）：`embedpilot erase --session bench1 --address 0x08000000 --length 0x1000 --confirm-flash --json`；全片擦除必须用户明确要求才执行 `embedpilot erase --all --confirm-flash --confirm-chip-erase --session bench1 --json`。
- Pack 算法导入与串口首字节杂波：缺 Flash 算法时用 `embedpilot pack import <DFP.pack> --target GD32F303VE --json`；CH340 首字节毛刺用 `--ignore-first-ms <MS>`（如 `embedpilot serial capture --port COM6 --ignore-first-ms 20 --json`）。
- 符号、SVD 与审计核查：`embedpilot symbol --elf build/app.elf --name main --json`、`embedpilot svd list --file GD32F30x_HD.svd --filter GPIO --json`、`embedpilot audit list --session bench1 --limit 20 --json`。

## 4. 确认开关、防呆边界与“必须停下来问人”的红线

P0 安全模型定位是**防手滑误操作、防失控重试风暴、全程留审计证据**，不是防本机有 shell 的模型恶意绕过（没有参数哈希令牌或签字 TOML）。

- `--confirm`（L2）：`write-mem`（写 RAM `0x20000000..0x20010000` 或受控外设窗口 `0x40000000..0x40100000`，单次 ≤64KiB）、`serial write` 与 `rtt write`（写 RTT Down 环形缓冲）需带。
- `--confirm-flash`（L3）：`flash` 与 `erase` 范围擦除需带。用户任务包含正常开发烧录时直接带上完成闭环。
- `--confirm-chip-erase`（全片擦除额外双确认）：`erase --all` 必须同时加 `--confirm-flash --confirm-chip-erase`。它会抹掉整片 Flash（含 Bootloader、用户参数区、校准数据）。

**遇到以下情况必须停下来问用户（人类决策），绝不自行强推：**
1. **目标型号与预期不符**：`connect` 返回的 `target.part` 或探针连接的实际板子不是预期目标。
2. **涉及敏感区域擦写**：要擦除或覆盖 Bootloader 区、出厂校准区、用户参数/配置持久化区，或用户未明确要求的 `erase --all` 全片擦除。
3. **同一目标反复恢复失败**：遇到 `RECOVERY_EXHAUSTED` 后，按纪律只允许一次 `disconnect` → 重新 `connect`；再失败必须请用户检查供电/SWD 或物理拔插 J-Link USB，**禁止写 shell 循环重试**。
4. **高风险串口激励**：向控制运动机械、电机/执行机构、高压/供电切换外设的串口注入命令前，先确认安全状态并征得用户同意。

进阶排障与安全细节按需阅读：
- `references/troubleshooting.md`：RTT 丢包、SWO 不支持、J-Link USB 假死、驱动冲突、串口串台、`MIXED_STOP_STATE`、断点不命中与 `--attach-only`。
- `references/safety.md`：五级分类、范围硬校验与退出码表、有界恢复状态机规则、审计 JSONL 字段与查询。
