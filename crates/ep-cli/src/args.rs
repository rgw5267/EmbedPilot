//! Clap command definitions and Agent-oriented help texts for `embedpilot`.
//!
//! Every subcommand documents its purpose, argument constraints, safety level /
//! target-state impact, JSON return and exit-code conventions, plus at least one
//! example so an Agent that has never seen the codebase can learn from `--help`.

use clap::{Args, Parser, Subcommand, ValueEnum};

use ep_core::BackendKind;

const TOP_LONG_ABOUT: &str = r#"EmbedPilot — 面向 AI Agent 的嵌入式固件调试 CLI（P0 / M2 符号、SVD 与 HardFault 诊断）。

架构与当前里程碑：
  所有目标侧命令都通过本地常驻 daemon 的 JSON-RPC 执行（Windows 命名管道 `\\.\pipe\embedpilot-<用户名>-<哈希>`，
  跨平台预留 Unix domain socket）。普通命令默认在未找到 daemon 时自动拉起后台常驻 daemon 并等待就绪；
  使用 --pipe <NAME> 或环境变量 EMBEDPILOT_DAEMON_PIPE 可指定隔离端点，--no-auto-daemon（或环境变量
  EMBEDPILOT_NO_AUTO_DAEMON=1）可禁用自动拉起以便测试。会话（session_id）、目标状态与 stop_id 跨不同
  CLI 进程持久保持，需通过 --session / EMBEDPILOT_SESSION 携带；doctor 与纯离线命令（svd list/get、
  symbol 无 --session、periph --raw-value）不经过探针或硬件。

M2 语义能力（ep-target）：
  ELF/DWARF（object + gimli）：符号、源码行（无 .debug_line 时回退符号表并 warning DWARF_LINE_INFO_MISSING）、
  内联帧、DWARF 变量求值（depth 默认 3 / 最大 5）、CFI 调用栈回溯、ELF↔目标 Flash 一致性比对。
  CMSIS-SVD / PDSC：真实 GD32F30x_HD.svd 解析（自动剥离 BOM 与前导空白）、derivedFrom 扁平化、位域与枚举解码、
  BFAR/MMFAR 地址反解；.pdsc 精确型号匹配（不混用其他密度 SVD）。
  Cortex-M HardFault 诊断：CFSR/HFSR/DFSR 逐位解码、严格 EXC_RETURN 异常栈帧、stacked PC/LR 源码映射、
  最多 3 条证据排序假设与下一步 CLI 命令；目标运行中返回 null 寄存器与 warning；中途状态变化返回 MIXED_STOP_STATE。

后端策略（2026-12-23 拍板的 M1 双后端组合，免 WinUSB 优先）：
  --backend fake             内置虚拟 GD32F303VE 模拟器（无需真实探针，支持 SCS/外设内存与故障注入）
  --backend jlink-gdb-server J-Link 默认后端：托管 SEGGER 官方 JLinkGDBServerCL.exe + GDB RSP（保留官方驱动，免 WinUSB）
  --backend probe-rs         CMSIS-DAP 默认后端：probe-rs 0.32.0（v1 HID 在 Windows 免 WinUSB，同序列号优先 v2 Bulk）
  --backend openocd          通用兜底：复用共享 GDB RSP 底座与子进程监督
  --backend auto             按 selector/枚举结果自动路由：CMSIS-DAP -> probe-rs，J-Link -> jlink-gdb-server，ST-Link/兜底 -> openocd
  EmbedPilot 绝不自动切换 WinUSB 驱动，也绝不执行 Zadig/pnputil；把官方驱动 J-Link 传给 probe-rs 会返回结构化
  DRIVER_MISMATCH（exit 2）并建议改用 `--backend jlink-gdb-server`。

全局参数（可放在子命令前或后）：
  --json                   stdout 只输出机器可读 JSON；错误同样是合法 JSON（人类日志走 stderr）。
  --session <ID>           显式会话句柄；也可用环境变量 EMBEDPILOT_SESSION。跨 CLI 进程保持连接/状态/stop_id。
  --timeout <SECONDS>      命令超时秒数，默认 30；设为 0 表示零时间预算（立即返回 TIMEOUT，退出码 3）。
  --dry-run                写操作预演：返回计划动作与安全分类，不访问或修改目标（对只读命令无效果）。
  --backend <BACKEND>      auto | fake | probe-rs | jlink-gdb-server | openocd；默认 auto。
  --probe <SELECTOR>       探针序列号或规范化 selector（如 cmsisdap:<SN> / jlink:<SN> / stlink:<SN>）。
  --target <PART>          覆盖目标器件型号（默认 GD32F303VE）。
  --elf <FILE>             ELF/AXF/OUT 固件路径（.elf/.axf/.out，上限 128MB）；供 state/diagnose/symbol 使用。
  --svd <FILE>             CMSIS-SVD 路径；也可用环境变量 EMBEDPILOT_SVD 或 EMBEDPILOT_CMSIS_PACK_DIR + PDSC。
  --depth <N>              变量递归展开深度（1..=5，默认 3）。
  --attach-only            仅附着目标：不擦 Flash、不自动复位目标（透传至 GDB Server -noreset / 后端 halt）。
  --confirm                防呆显式确认 L2 运行时状态写入（写 RAM / 受控外设窗口、串口注入）；防手滑开关，非安全授权令牌。未加返回 exit 4。
  --confirm-flash          防呆显式确认 L3 Flash 烧录/范围擦除（默认拒绝）；防手滑开关，非安全授权令牌。
  --confirm-chip-erase     全片擦除（erase --all）额外独立防呆确认：必须与 --confirm-flash 同时提供，缺一返回 exit 4。
  --pipe <NAME>            daemon 本地 IPC 管道/套接字名（也可用环境变量 EMBEDPILOT_DAEMON_PIPE）。
  --no-auto-daemon         禁用 CLI 自动拉起 daemon（测试用；也可用环境变量 EMBEDPILOT_NO_AUTO_DAEMON=1）。
  --events <FORMAT>        预留长操作事件流，目前仅接受 ndjson。

退出码约定（固定）：
  0  成功
  1  用法/参数错误（含未知命令、缺失必填参数、非法数值、symbol 查询参数冲突）
  2  探针或目标错误（TOOL_NOT_FOUND / PROBE_BUSY / PROBE_NOT_FOUND / DRIVER_MISMATCH / RECOVERY_EXHAUSTED / 内存或 Flash 范围越界 /
     INVALID_FIRMWARE / DWARF_PARSE_ERROR / SVD_NOT_FOUND / SVD_PARSE_ERROR / MIXED_STOP_STATE；BACKEND_UNIMPLEMENTED）
  3  超时（TIMEOUT / PROBE_CONNECT_TIMEOUT / TARGET_CONNECT_TIMEOUT）
  4  被安全策略拒绝或需要确认（SAFETY_DENIED / CONFIRMATION_REQUIRED）

安全分级（P0 M4 精简防呆定位：防手滑、防重试风暴、留审计证据，不防本机有 shell 的恶意绕过）：
  L0 只读；L1 执行状态改变；L2 运行时写入需 `--confirm`；L3 Flash 烧录/范围擦除需 `--confirm-flash`；全片擦除 `erase --all` 额外需
  `--confirm-chip-erase`；L4 逃逸默认禁用且无 CLI 放行开关。范围硬校验在 daemon 执行后端写之前完成，绝不钳位。
  有界恢复纪律：会话发生传输超时/断连时，daemon 自动执行至多 1 次轻量状态探测 + 至多 1 次受控重连（flash/erase 失败绝不自动重烧）；
  仍失败或紧接再故障则冻结会话，后续目标操作立即返回 RECOVERY_EXHAUSTED（exit 2, retryable=false, 零后端 I/O），直到显式 disconnect 或重新 connect。

输出约定：--json 下成功结果为单个 JSON 对象；错误为
  {"code","category","message","retryable","next_action","requires_confirmation"}。
  证据包（Evidence）携带 evidence_id/session_id/probe_serial/target_part/stop_id/timestamp/
  source/confidence/warnings/data；大结果（>8KiB 内联上限或 >256 字节 read-mem）写入产物文件并以
  {"summary","file","artifact_id"} 引用返回，不把大段数据塞进默认 JSON。

示例：
  embedpilot daemon start --json
  embedpilot daemon status --json
  embedpilot doctor --backend fake --json
  embedpilot svd list --file GD32F30x_HD.svd --json
  embedpilot svd get --file GD32F30x_HD.svd --peripheral GPIOD --register CTL0 --json
  embedpilot symbol --elf build/app.axf --name trigger_hardfault --json
  embedpilot symbol --elf build/app.axf --address 0x080002b5 --json
  embedpilot periph --svd GD32F30x_HD.svd --peripheral GPIOD --register CTL0 --raw-value 0x44444444 --json
  embedpilot connect --backend fake --session sess-demo --elf build/app.axf --svd GD32F30x_HD.svd --json
  embedpilot state --session sess-demo --depth 3 --json
  embedpilot diagnose --session sess-demo --json
  embedpilot audit list --limit 20 --json
  embedpilot skill install --dir ./.claude/skills --json
  embedpilot daemon stop --json
  embedpilot --pipe embedpilot-dev daemon run
"#;

const DOCTOR_LONG: &str = r#"用途：
  一键只读自检：报告当前后端信息、能力位图、目标内存映射与探针租约状态，并始终附带环境诊断（environment）：
  - fake 可用性（--backend fake 模拟器）
  - probe-rs 0.32.0 后端编译状态与探针枚举结果（无探针时正常列出 0 个，不 panic）
  - JLinkGDBServerCL.exe / JLink.exe / openocd 可执行文件查找结果（按 EMBEDPILOT_* / PATH / 常见安装目录）；
    注意：这些 check（jlink_gdb_server_binary / jlink_exe_binary / openocd_binary）仅表示工具二进制可用性，
    不表示 J-Link 探针硬件或目标板已连通（默认 doctor 不打开 USB、不启动真实 GDB Server）
  - J-Link 官方驱动 vs WinUSB 说明（只做检测与提示，绝不自动切换驱动）
  - 安全策略默认值（L2 --confirm、L3 默认拒绝 + --confirm-flash、L4 禁用）

参数约束：
  命令专属参数：
    --probe-open   默认关闭。仅对 --backend jlink-gdb-server（或 --backend auto）生效：以有硬超时（受 --timeout 限制）
                   的独立子进程启动一次 JLinkGDBServerCL.exe 做启动探测，结束时强制清理子进程（绝不泄漏进程），
                   不创建会话/租约、不执行烧录或复位（透传 -noreset）；失败返回结构化 JSON 与退出码
                   （例如 PROBE_CONNECT_TIMEOUT / TARGET_CONNECT_TIMEOUT exit 3、PROBE_NOT_FOUND exit 2）。
                   默认 doctor 不打开 USB、不启动真实 GDB Server。
  全局参数：--backend/--probe/--target/--session/--pipe/--timeout/--json。--timeout 0 返回超时（exit 3）。
  --backend fake：执行 FakeBackend 打开/连接/能力查询（不占租约），checks 全通过；--probe-open 仅给出 Warn 提示。
  --backend auto（或默认）：默认仅做主机环境自检，不要求探针或 SEGGER/OpenOCD 已安装，始终 exit 0。
  --backend probe-rs：报告 probe-rs 编译与枚举结果，无探针时以 Warn 检查项报告 0 个探针，仍 exit 0。
  --backend jlink-gdb-server / --backend openocd：对应可执行文件缺失时返回结构化 TOOL_NOT_FOUND（exit 2）与安装指引。

安全级别 / 目标状态：
  L0（只读），默认不打开 USB、不修改目标或 Fake 内存、不启动真实 GDB Server/OpenOCD，doctor 不占用探针租约；
  仅在显式 --probe-open 时启动受硬超时约束的独立 GDB Server 探测子进程并在返回前强制清理。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, backend, capabilities, target, checks, environment, evidence }。
  工具缺失（显式指定 jlink-gdb-server/openocd 时）返回 TOOL_NOT_FOUND，exit 2；用法错 1；
  超时 3（含 --probe-open 的 PROBE_CONNECT_TIMEOUT / TARGET_CONNECT_TIMEOUT）；--probe-open 快速失败 PROBE_NOT_FOUND exit 2。

示例：
  embedpilot doctor --json
  embedpilot doctor --backend fake --json
  embedpilot doctor --backend jlink-gdb-server --json
  embedpilot doctor --backend jlink-gdb-server --probe-open --timeout 10 --json
"#;

const CONNECT_LONG: &str = r#"用途：
  建立跨 CLI 进程持久保持的调试会话：在常驻 daemon 中打开后端、获取探针单拥有者租约，并将目标停机在复位向量
  （或按 --attach-only 仅停止当前执行点而不复位/不擦 Flash）。

参数约束：
  --backend fake|probe-rs|jlink-gdb-server|openocd|auto；默认 auto 按 selector/枚举结果路由（CMSIS-DAP -> probe-rs，
  J-Link -> jlink-gdb-server，ST-Link/兜底 -> openocd）。
  --probe <SELECTOR> 可指定序列号或规范化 selector（如 cmsisdap:<SN>、jlink:<SN>、stlink:<SN>）。
  --target <PART> 覆盖目标器件型号（默认 GD32F303VE）。
  --attach-only 透传 attach-only 语义（不擦 Flash、不自动复位；J-Link 传 -noreset）。
  `--speed <KHZ>` 指定初始连接请求的 SWD 时钟速度（jlink-gdb-server 在目标侧连接失败/超时时自动按 `[requested, 1000, 400]` 严格降速序列尝试，
  USB 假死/探针未找到/驱动不匹配绝不降速重试；返回 JSON 附 `swd_speed_khz_requested`、`swd_speed_khz_actual`、`swd_speed_attempts`）。
  `--openocd-target-cfg <CFG>` 指定 OpenOCD target cfg 脚本名或路径（也可设 EMBEDPILOT_OPENOCD_TARGET_CFG；缺省仅对已确认映射表/同名 .cfg 自动选，不盲猜芯片 cfg）。
  --session <ID> 可指定会话 ID（省略则生成并在返回中给出 session_id）。同一 daemon 内同一探针被其他会话持有时
  返回 PROBE_BUSY（exit 2, retryable=true）；不同探针序列号可并行会话。--dry-run 只返回计划动作（L1）与安全分类。

安全级别 / 目标状态：
  L1（改变执行状态/会话生命周期）；默认放行并写审计日志（JSONL 审计，可通过 `audit list` 查询）；连接后目标进入 halted。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, backend, capabilities, target, probe_serial, lease, attach_only, evidence }。
  TOOL_NOT_FOUND / PROBE_NOT_FOUND / PROBE_BUSY / DRIVER_MISMATCH 等探针错误 exit 2；超时 exit 3；用法错 exit 1。

示例：
  embedpilot connect --backend fake --session sess-demo --json
  embedpilot connect --backend jlink-gdb-server --probe <serial> --attach-only --session s1 --json
  embedpilot connect --backend fake --dry-run --json
"#;

const DISCONNECT_LONG: &str = r#"用途：
  关闭会话、断开后端并释放 daemon 中由该会话持有的探针租约；释放后其他会话可接管同一探针。

参数约束：
  --session <ID> 指定会话（或 EMBEDPILOT_SESSION）；跨 CLI 进程调用时需携带 connect 返回的 session_id。
  为兼容单次 --backend fake 用法，不存在该会话时会先建立临时会话再断开，保证单次调用幂等成功。

安全级别 / 目标状态：
  L1（会话生命周期/执行状态）；默认放行；释放租约与后端句柄，并清理 J-Link/OpenOCD 子进程。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, disconnected, evidence }。
  SESSION_NOT_FOUND exit 1；超时 exit 3。

示例：
  embedpilot disconnect --backend fake --session sess-demo --json
  embedpilot disconnect --session sess-demo --json
"#;

const FLASH_LONG: &str = r#"用途：
  将固件文件（.bin / .elf / .hex）烧录到目标 Flash。

参数约束：
  --file <FILE> 必填，固件路径；--address <ADDR> 可选，默认 0x08000000（对 bin 生效；hex/elf 使用文件内记录/PT_LOAD 地址）。
  范围硬校验（daemon 在调用 JLink.exe / probe-rs / OpenOCD 或任何后端擦写之前执行）：
  - 文件不能为空；
  - bin 的 [address, address+file_size) 必须完整落在目标 Flash 区间（默认 GD32F303VE 为 0x08000000..0x08080000，512KB）；
  - hex（Intel HEX 数据记录解析）与 elf（PT_LOAD p_paddr/vaddr 加载段）所有数据段必须全部落在目标 Flash 区间内；
  - 任一地址越界或溢出立即返回 FLASH_RANGE_INVALID（exit 2, category=target），绝不钳位、绝不把越界地址交给官方烧录器。
  烧录失败后 daemon 绝不自动重烧；若发生传输断连，按有界恢复纪律处理。
  --confirm-flash 必填（L3 防呆显式确认，防手滑开关，非安全授权令牌）；--dry-run 预览动作与安全分类；--events ndjson 预留。

安全级别 / 目标状态：
  L3（持久破坏性，修改 Flash）：无 --confirm-flash 返回 SAFETY_DENIED（exit 4）；有 --confirm-flash 后先过范围硬校验再执行，写审计日志。

JSON 返回与退出码：
  安全拒绝 exit 4；文件缺失/空文件 exit 1；范围越界 FLASH_RANGE_INVALID / 工具或目标错 / 校验失败 exit 2；超时 exit 3；
  成功 exit 0，--json 返回 { session_id, stop_id, file, address, bytes_written, verified, warnings, evidence }。

示例：
  embedpilot flash --backend fake --file build/app.bin --dry-run --json
  embedpilot flash --backend fake --file build/app.bin --confirm-flash --session s1 --json
OpenOCD 烧录路径说明：
  `--backend openocd` 通过现有 GDB Server 会话执行 `monitor program <file> [addr] verify`（无需停服重启、不占第二个端口），必须收到 Verified OK 才报成功；
  GD32F30x 默认不自动猜测 `stm32f1x.cfg`（STM32F10x 与 GD32F30x Flash 控制器存在差异风险，且 GD32F30x 不等于 GD32F3x0），需显式 `--openocd-target-cfg`。

示例：
  embedpilot flash --backend openocd --openocd-target-cfg stm32f4x.cfg --file build/app.bin --confirm-flash --session s1 --json
  embedpilot flash --backend jlink-gdb-server --file build/app.bin --confirm-flash --session s1 --json
"#;

const ERASE_LONG: &str = r#"用途：
  擦除目标 Flash：支持 --all 全片擦除或 --address + --length 指定范围擦除。

参数约束：
  --all 全片擦除；或同时提供 --address <ADDR> 与 --length <BYTES>。两者不可混用；都不提供为用法错（exit 1）。
  --confirm-flash 必填（L3 防呆显式确认，防手滑开关，非安全授权令牌）。
  全片擦除（--all）除 --confirm-flash 外，还必须显式携带全局参数 --confirm-chip-erase（独立双确认，防止改一个参数误抹整片 Flash
  含 Bootloader、校准数据与用户参数区）；缺 --confirm-chip-erase 即使加了 --confirm-flash 也返回 exit 4。
  范围擦除区间必须完整落在目标 Flash 内（GD32F303VE 为 0x08000000..0x08080000，512KB），且 --length > 0 不溢出；
  越界在任何后端擦除调用前直接拒绝（返回 FLASH_RANGE_INVALID，exit 2），绝不钳位截断。
  --dry-run 预览动作与安全分类（exit 0，不需要确认参数）。

安全级别 / 目标状态：
  L3（持久破坏性）：默认拒绝（exit 4，SAFETY_DENIED / CONFIRMATION_REQUIRED，requires_confirmation=true）；
  范围擦除需 --confirm-flash；全片擦除需同时 --confirm-flash --confirm-chip-erase。擦除后后端校验结果并写审计日志。

JSON 返回与退出码：
  缺确认/双确认不齐 exit 4；用法错（缺参数、混用、length=0）exit 1；范围越界 FLASH_RANGE_INVALID 或探针/校验错误 exit 2；超时 exit 3；
  成功 exit 0，返回 { session_id, stop_id, chip_erase, address, length, verified, evidence }。

示例：
  embedpilot erase --backend fake --all --dry-run --json
  embedpilot erase --backend fake --all --confirm-flash --confirm-chip-erase --session s1 --json
  embedpilot erase --backend fake --address 0x08000000 --length 0x10000 --confirm-flash --session s1 --json
"#;

const RUN_LONG: &str = r#"用途：
  恢复目标运行（resume）。停止态证据在目标运行后失效，后续读取寄存器前需重新 halt。

参数约束：
  无命令专属参数；使用全局 --session/--backend/--timeout/--json/--dry-run。

安全级别 / 目标状态：
  L1（改变执行状态）；默认放行；目标进入 running，stop_id 不递增（只有进入停止态或复位才递增）。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, action:"run", stop_id, state:"running", stop_reason:null,
  pc:null, evidence }。未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot run --backend fake --session sess-demo --json
  embedpilot run --backend fake --dry-run --json
"#;

const HALT_LONG: &str = r#"用途：
  让已连接的目标立即停止运行，并返回停止代次 stop_id 与当前 PC。
  这是 Agent 读取寄存器/内存/故障现场前的标准步骤。

参数约束：
  --session <ID> 指定目标会话（或环境变量 EMBEDPILOT_SESSION）；未指定时若只有一个活跃会话自动使用。
  --timeout <N> 超时秒数，默认 30；0 立即模拟超时（exit 3）。--backend fake 为 M0 可用后端。

安全级别 / 目标状态：
  L1（改变执行状态）；需要会话持有探针租约；默认放行。目标从 running 进入 halted 时 stop_id 递增；
  已 halted 时幂等返回当前 stop_id（不重复递增）。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, action:"halt", stop_id, state:"halted", stop_reason, pc, evidence }。
  用法错 1；探针/目标错 2（含 BACKEND_UNIMPLEMENTED）；超时 3；安全拒绝或需确认 4。

示例：
  embedpilot halt --backend fake --session sess-demo --json
  embedpilot halt --backend fake --json --dry-run
"#;

const STEP_LONG: &str = r#"用途：
  在停止态下执行单步指令（Thumb 指令按 2/4 字节推进 PC），每次步进产生新的 stop_id。

参数约束：
  --count <N> 单步次数，默认 1，范围 1..=100000；命中硬件断点时提前停止。
  目标必须处于 halted，否则返回 TARGET_RUNNING（exit 2）。

安全级别 / 目标状态：
  L1（改变执行状态）；默认放行；目标保持 halted，PC 与 stop_id 更新。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, action:"step", stop_id, state:"halted", stop_reason, pc,
  evidence }。未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot step --backend fake --session sess-demo --count 2 --json
  embedpilot step --backend fake --dry-run --json
"#;

const RESET_LONG: &str = r#"用途：
  复位目标并从 Flash 向量表加载初始 MSP 与复位向量，停机在复位向量（Thumb 位清零）。
  同时清除故障寄存器与异常栈帧，stop_id 递增。

参数约束：
  无命令专属参数；Fake 默认复位向量 0x08000400（向量表值 0x08000401）。

安全级别 / 目标状态：
  L1（改变执行状态）；默认放行；目标进入 halted，PC=复位向量，stop_id 递增。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, action:"reset", stop_id, state:"halted", stop_reason:"reset",
  pc, evidence }。未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot reset --backend fake --session sess-demo --json
  embedpilot reset --backend fake --dry-run --json
"#;

const STATE_LONG: &str = r#"用途：
  读取当前目标状态与同一 stop_id 下的完整现场摘要：运行状态、stop_reason、核心寄存器、故障寄存器、
  异常栈帧、断点列表、CFI 调用栈、栈顶帧局部变量（加载 --elf 时）、故障摘要与 ELF↔Flash 比对。
  目标 running 时 registers/fault_registers/stack_trace 为 null 并返回明确 warning，不拼装跨代次现场。
  读取期间若 stop_id 或运行状态变化返回 MIXED_STOP_STATE（exit 2, retryable=true）。

参数约束：
  --elf <FILE>   可选 ELF/AXF/OUT（.elf/.axf/.out，上限 128MB）；用于源码行、调用栈、局部变量与 Flash 比对。
  --svd <FILE>   可选 CMSIS-SVD（或环境变量 EMBEDPILOT_SVD / EMBEDPILOT_CMSIS_PACK_DIR）。
  --depth <N>    变量展开深度 1..=5，默认 3。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, state, run_state, stop_reason, registers,
  fault_registers, exception_frame, breakpoints, warnings, elf_path, svd_path, pc_resolution,
  stack_trace, locals, fault_summary, elf_check, evidence }。
  INVALID_FIRMWARE / MIXED_STOP_STATE / TARGET_RUNNING 等 exit 2；用法错 exit 1；超时 exit 3。

示例：
  embedpilot state --backend fake --session sess-demo --json
  embedpilot state --session sess-demo --elf build/app.axf --depth 3 --json
"#;

const DIAGNOSE_LONG: &str = r#"用途：
  抓取 Cortex-M 故障现场并输出证据包：读取 SCS（CPUID/ICSR/VTOR/CCSR/CFSR/HFSR/DFSR/MMFAR/BFAR/AFSR/
  CPACR/SHCSR），逐位解码故障位，严格 EXC_RETURN 定位硬件异常栈帧（支持基本帧与 FPU 扩展帧 warning），
  将 stacked PC/LR 映射到函数与源码行（加载 --elf 时），输出 CFI 调用栈、BFAR/MMFAR 的 SVD 反解、
  以及最多 3 条按证据排序的假设（每条附具体下一步 CLI 命令）。无活动故障时 hypotheses 为空且明确说明，
  绝不编造故障结论。读取期间若 stop_id 变化返回 MIXED_STOP_STATE（exit 2）。

参数约束：
  目标必须 halted（running 返回 TARGET_RUNNING，exit 2；先执行 halt）。
  --elf <FILE> 可选 ELF/AXF/OUT；--svd <FILE> 可选 SVD（或环境变量）；--depth <N> 变量深度。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, state, run_state, stop_reason, fault_detected,
  active_fault, fault_registers, exception_frame, pc, note, diagnosis, elf_path, svd_path,
  elf_check, warnings, evidence }。diagnosis 含 active_fault/exception/fault_registers/
  exception_frame/fault_location/stack_trace/hypotheses(<=3)。
  未实现后端 BACKEND_UNIMPLEMENTED exit 2；MIXED_STOP_STATE / INVALID_FIRMWARE exit 2；超时 exit 3。

示例：
  embedpilot diagnose --backend fake --session sess-demo --json
  embedpilot diagnose --session sess-demo --elf build/app.axf --svd GD32F30x_HD.svd --json
"#;

const READ_MEM_LONG: &str = r#"用途：
  读取目标内存（Flash 或 SRAM）。小结果内联 hex 返回；大结果自动落盘为产物并只返回引用元数据。

参数约束：
  --address <ADDR> 必填，支持 0x 十六进制或十进制；--length <BYTES> 必填（>0 且不越界）。
  超过 256 字节的结果写入产物文件，stdout 只返回 { summary, file, artifact_id }。
  Fake 默认 Flash: 0x08000000..0x08080000（512KB），SRAM: 0x20000000..0x20010000（64KB）。

安全级别 / 目标状态：
  L0（只读），不修改目标状态或 stop_id；越界返回 MEMORY_OUT_OF_RANGE（exit 2）。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, address, length, data_hex, artifact, evidence }。
  用法错 1；越界/探针错 2；超时 3。

示例：
  embedpilot read-mem --backend fake --address 0x08000000 --length 16 --json
  embedpilot read-mem --backend fake --address 0x20000000 --length 512 --json
"#;

const WRITE_MEM_LONG: &str = r#"用途：
  向目标内存写入数据（仅允许目标 SRAM 区间或受控外设寄存器窗口，L2 运行时状态写入）。

参数约束：
  --address <ADDR> 必填；--data <HEX> 必填，十六进制字节串（如 deadbeef，可带 0x 前缀，需偶数长度、非空）。
  硬范围规则（daemon 在任何后端写调用之前校验，绝不钳位截断）：
  1. 地址区间必须完整落在以下两个窗口之一，且不允许跨段：
     - 目标 SRAM：0x20000000..0x20010000（GD32F303VE 64KB，取自 TargetInfo.ram_base..ram_base+ram_size）；
     - 受控外设寄存器窗口：0x40000000..0x40100000（APB/AHB 1MB 窗口，便于调试用外设寄存器写入）。
     Flash（0x08000000 起）、SCS（0xE000_EDxx）、其它任意总线地址一律拒绝写入，返回 MEMORY_OUT_OF_RANGE（exit 2, category=target）。
  2. length > 0 且 address+length 不溢出 32 位/u64；
  3. 单次 --data 解码后字节长度 <= 64KiB（65536 字节），超出返回 INVALID_ARGUMENT（exit 1），防误粘贴超长 hex 打爆总线。
  4. 确认开关：属 L2，防手滑显式确认需加 --confirm（不是安全授权令牌）；未加返回 CONFIRMATION_REQUIRED（exit 4）。
  写入后 daemon 自动回读校验（write_memory + read_memory 比对）。--dry-run 返回计划动作与安全分类（exit 0）。

安全级别 / 目标状态：
  L2（运行时状态写入）：需 --confirm；未确认返回 exit 4（requires_confirmation=true），确认后写后回读并写审计日志。

JSON 返回与退出码：
  未确认 exit 4；空数据/超 64KiB 参数约束 INVALID_ARGUMENT exit 1；越出允许窗口 MEMORY_OUT_OF_RANGE exit 2；超时 exit 3；
  成功返回 { session_id, stop_id, address, length, bytes_written, verified, evidence }。

示例：
  embedpilot write-mem --backend fake --address 0x20000000 --data deadbeef --dry-run --json
  embedpilot write-mem --backend fake --address 0x20000000 --data deadbeef --confirm --session s1 --json
  embedpilot write-mem --backend fake --address 0x20000000 --data deadbeef --json   # exit 4（缺 --confirm）
"#;

const DAEMON_LONG: &str = r#"用途：
  管理 EmbedPilot 本地常驻 daemon（单实例、会话/租约/stop_id 跨 CLI 进程持久化）。
  普通调试命令默认在 daemon 未运行时自动拉起后台 daemon 并等待就绪；daemon 子命令用于显式管理生命周期。

参数约束：
  子命令：start（幂等启动）、status（查询状态/会话/租约/安全策略默认值）、stop（优雅退出并清理子进程与租约）、
  run（前台运行服务循环，供后台拉起与调试）。
  全局 --pipe <NAME> / 环境变量 EMBEDPILOT_DAEMON_PIPE 指定隔离端点；--json 输出结构化 JSON。

安全级别 / 目标状态：
  L1（管理本地进程生命周期，不直接修改目标或探针状态；stop 会断开会话并释放租约与子进程）。

JSON 返回与退出码：
  成功 exit 0；参数错误 exit 1；端点不可用或启动/停止失败 exit 2；超时 exit 3。

示例：
  embedpilot daemon start --json
  embedpilot daemon status --json
  embedpilot daemon stop --json
"#;

const DAEMON_START_LONG: &str = r#"用途：
  启动后台常驻 daemon（独立进程，不继承 CLI 标准输入输出）。若该端点已有 daemon 在运行则幂等返回已运行状态。

参数约束：
  使用全局 --pipe / EMBEDPILOT_DAEMON_PIPE 指定端点（默认按用户名与主机哈希生成 Windows 命名管道名）；
  启动后会等待 daemon 就绪（有界重试）。--json 输出 { endpoint, pid, started, already_running }。

安全级别 / 目标状态：
  L1（进程生命周期），不访问目标或探针硬件。

JSON 返回与退出码：
  成功 exit 0；参数错误 exit 1；启动失败/超时不可用 exit 2。

示例：
  embedpilot daemon start --json
  embedpilot --pipe embedpilot-test-1 daemon start --json
"#;

const DAEMON_STATUS_LONG: &str = r#"用途：
  查询 daemon 运行状态：PID、端点、协议版本、运行时长、活跃会话、探针租约与安全策略默认值。

参数约束：
  使用全局 --pipe / EMBEDPILOT_DAEMON_PIPE；未运行时返回 running=false（exit 0）便于脚本探测。

安全级别 / 目标状态：
  L0（只读），不访问目标、不占用租约。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { running, pid, endpoint, protocol_version, uptime_ms, version,
  active_sessions, active_leases, safety_policy_defaults }。参数错误 exit 1。

示例：
  embedpilot daemon status --json
  embedpilot --pipe embedpilot-test-1 daemon status --json
"#;

const DAEMON_STOP_LONG: &str = r#"用途：
  请求 daemon 优雅退出：断开所有会话、释放探针租约、停止 GDB Server/外部子进程并退出。
  若 daemon 未运行则幂等返回 was_running=false（exit 0）。

参数约束：
  使用全局 --pipe / EMBEDPILOT_DAEMON_PIPE；已关闭的测试/手动 daemon 应通过本命令清理。

安全级别 / 目标状态：
  L1（进程生命周期与租约释放）；不会修改目标 Flash。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { endpoint, stopped, was_running }。参数错误 exit 1。

示例：
  embedpilot daemon stop --json
  embedpilot --pipe embedpilot-test-1 daemon stop --json
"#;

const DAEMON_RUN_LONG: &str = r#"用途：
  在前台运行 daemon 本地 IPC 服务循环（供 `daemon start` / CLI 自动拉起在后台调用，也可手动排障运行）。

参数约束：
  使用全局 --pipe / EMBEDPILOT_DAEMON_PIPE；收到 `shutdown` RPC 或进程终止时清理会话/租约并退出。
  同一端点只允许单实例；端点已被占用时返回退出码 2。

安全级别 / 目标状态：
  L1（本地服务进程）；本身不访问探针，仅在客户端 RPC 经安全门后操作目标。

JSON 返回与退出码：
  成功退出 exit 0；端点占用/监听失败 exit 2；参数错误 exit 1。

示例：
  embedpilot --pipe embedpilot-dev daemon run
"#;

const SVD_LONG: &str = r#"用途：
  CMSIS-SVD 离线查询入口（不碰目标、不需要 daemon）：svd list 列出外设，svd get 查询单个外设寄存器或
  指定寄存器的位域 schema。支持真实 GD32F30x_HD.svd（自动剥离 BOM/前导空白）与 derivedFrom 扁平化。

参数约束：
  子命令 list（--file <SVD> 或全局 --svd / EMBEDPILOT_SVD，或 --target + EMBEDPILOT_CMSIS_PACK_DIR 经 PDSC 精确匹配）
  或 get（--peripheral 必填，--register 可选）。未找到 SVD 时返回 SVD_NOT_FOUND（exit 2），不会混用其他密度 SVD。

安全级别 / 目标状态：
  L0（只读/离线），不触碰目标或探针。

JSON 返回与退出码：
  成功 exit 0；svd list 返回 { svd_file, device_name, filter, peripheral_count, peripherals }；
  svd get 返回 { svd_file, device_name, peripheral, register? }。
  SVD_NOT_FOUND / SVD_PARSE_ERROR / PERIPHERAL_NOT_FOUND / REGISTER_NOT_FOUND exit 2；用法错 exit 1。

示例：
  embedpilot svd list --file GD32F30x_HD.svd --json
  embedpilot svd get --file GD32F30x_HD.svd --peripheral GPIOD --register CTL0 --json
"#;

const SVD_LIST_LONG: &str = r#"用途：
  列出 SVD 中的外设清单（名称、描述、基址、寄存器数量），支持 --filter 子串过滤（离线）。

参数约束：
  --file <FILE> 可选，指定 .svd 文件；省略时依次使用全局 --svd、EMBEDPILOT_SVD、或
  EMBEDPILOT_CMSIS_PACK_DIR 下 PDSC 的精确器件映射。--filter <TEXT> 按外设名/描述过滤。

安全级别 / 目标状态：
  L0（只读/离线），不触碰目标。

JSON 返回与退出码：
  成功 exit 0，返回 { svd_file, device_name, filter, peripheral_count, peripherals }。
  SVD_NOT_FOUND / SVD_PARSE_ERROR exit 2；用法错 exit 1。

示例：
  embedpilot svd list --file GD32F30x_HD.svd --json
  embedpilot svd list --file GD32F30x_HD.svd --filter GPIO --json
"#;

const SVD_GET_LONG: &str = r#"用途：
  查询单个外设的全部寄存器清单，或指定寄存器的地址、位域与访问属性（离线）。

参数约束：
  --peripheral <NAME> 必填；--register <NAME> 可选。SVD 来源同 svd list（--file / --svd / EMBEDPILOT_SVD / PDSC）。

安全级别 / 目标状态：
  L0（只读/离线），不触碰目标。

JSON 返回与退出码：
  成功 exit 0，返回 { svd_file, device_name, peripheral, register? }。
  SVD_NOT_FOUND / PERIPHERAL_NOT_FOUND / REGISTER_NOT_FOUND exit 2；用法错 exit 1。

示例：
  embedpilot svd get --file GD32F30x_HD.svd --peripheral USART0 --register STAT0 --json
"#;

const SYMBOL_LONG: &str = r#"用途：
  ELF/AXF 符号与地址→源码行查询。--name 按符号名查地址/大小/类型并给源码行；--address 按地址反查
  最近符号、函数名、文件:行与内联帧（无 .debug_line 时回退符号表并给 DWARF_LINE_INFO_MISSING warning）。
  不带 --session 时纯离线运行；带 --session 时经 daemon 并附加 elf_matches_target Flash 比对（同一 stop_id）。

参数约束：
  --elf <FILE>（全局参数）必填（离线路径）；--name <SYMBOL> 与 --address <HEX> 二选一互斥，缺失或同时
  指定为用法错误（exit 1）。文件须为 .elf/.axf/.out 且 <= 128MB。

安全级别 / 目标状态：
  L0（只读）；带 --session 时读取目标 Flash 比对，不改变目标状态或 stop_id。

JSON 返回与退出码：
  成功 exit 0，返回 { elf_path, query, name?, address?, symbol?, symbol_offset?, function?, location?,
  line_info_available, inline_frames, warnings, session_id?, stop_id?, elf_check? }。
  INVALID_FIRMWARE / DWARF_PARSE_ERROR / SYMBOL_NOT_FOUND / MIXED_STOP_STATE exit 2；用法错 exit 1；超时 exit 3。

示例：
  embedpilot symbol --elf build/app.axf --name trigger_hardfault --json
  embedpilot symbol --elf build/app.axf --address 0x080002b5 --json
  embedpilot symbol --session sess-demo --elf build/app.axf --name main --json
"#;

const PERIPH_LONG: &str = r#"用途：
  按 SVD 位域读取并解码外设寄存器（在线读目标 L0），或使用 --raw-value 纯离线解码给定位域值。
  不指定 --register 时读取该外设寄存器列表（单次最多 32 个，超出截断并给 warning）。

参数约束：
  --peripheral <NAME> 必填；--register <NAME> 可选（--raw-value 离线解码时必须提供）。
  --raw-value <HEX> 可选：纯离线解码，不连接 daemon/探针。
  SVD 来源：全局 --svd / 环境变量 EMBEDPILOT_SVD / EMBEDPILOT_CMSIS_PACK_DIR + PDSC 精确映射。
  在线读取目标须 halted，并核对 stop_id 一致性（变化返回 MIXED_STOP_STATE exit 2）。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id。

JSON 返回与退出码：
  成功 exit 0，返回 { session_id?, stop_id?, svd_file, peripheral, base_address, registers,
  warnings, evidence? }，其中每个寄存器含 raw_value/raw_hex/decoded(fields+enum_name)。
  SVD_NOT_FOUND / PERIPHERAL_NOT_FOUND / REGISTER_NOT_FOUND / MEMORY_OUT_OF_RANGE / MIXED_STOP_STATE exit 2；
  用法错 exit 1；超时 exit 3。

示例：
  embedpilot periph --svd GD32F30x_HD.svd --peripheral GPIOD --register CTL0 --raw-value 0x44444444 --json
  embedpilot periph --backend fake --session sess-demo --peripheral GPIOD --register CTL0 --json
  embedpilot periph --backend fake --session sess-demo --peripheral GPIOD --json
"#;

const RTT_LONG: &str = r#"用途：
  主机侧 RTT 日志读取、流式采集与 Down 通道激励写入（扫描目标 SRAM 中的 "SEGGER RTT" 控制块，按环形缓冲 WrOff/RdOff 操作）：
  - `rtt read`：一次性读取指定 Up 通道、推进 RdOff、完整原始字节落盘并返回预览与丢包/模式告警。
  - `rtt write`：向 Down 通道写入激励数据并推进 WrOff（L2 需 `--confirm`，支持 `--dry-run` 与 `--read-ms` 写后读 Up 回包，满缓冲拒绝覆盖）。
  - `rtt stream`：在 daemon 后台任务循环采集指定时长，持续落盘，返回 task_id 与统计摘要。
  - `rtt stop`：幂等取消当前会话正在进行的 RTT 后台流任务并返回已采集统计。
  SWO 说明：当前 J-Link GDB Server（jlink-gdb-server）路径 `trace.swo_itm = false`（本机无物理 SWO/ITM 通道），
  不支持 SWO 数据面读取；请求 SWO 能力返回结构化 UNSUPPORTED_CAPABILITY（exit 2），请改用 `rtt` 或 `serial capture`。

参数约束：
  子命令 read / write / stream / stop。公共参数 `--channel`（默认 0）、`--cb-address`（显式指定控制块地址跳过 RAM 扫描）；
  read/stream 另有 `--max-bytes`、`--regex`（可选 Rust `regex` 语法行过滤，非 PCRE；非法正则 exit 1）。需已有会话（--session 或自动解析唯一活跃会话）。

安全级别 / 目标状态：
  读取目标 SRAM 为 L0（不要求目标 halt，running 或 halted 均可读，绝不主动 halt 干扰目标）。
  **RdOff 消费副作用**：RTT 消费语义要求主机读完数据后向目标描述符 `+16`（RdOff 字段）写回新偏移；
  该写回在持有会话探针租约且会话内同通道串行锁保护下由 daemon 内部自动完成，**不需要用户加 `--confirm`**，但会导致其他 RTT 读者不再看到已消费字节。
  `rtt write` 为 L2（写 Down 缓冲并推进 WrOff），必须带 `--confirm`（或 `--dry-run` 预览），满缓冲报 RTT_DOWN_FULL（exit 2）绝不覆盖未读字节。
  目标默认 Flags=0（NO_BLOCK_SKIP）时缓冲满会静默丢弃新写入，返回结果 `warnings` 与 `overflow_suspected` 如实提示风险，绝不假装零丢失。

JSON 返回与退出码：
  成功 exit 0（--json 输出结构化对象）；非法参数/正则 exit 1；
  RTT_CONTROL_BLOCK_NOT_FOUND / UNSUPPORTED_CAPABILITY / 探针读取失败 exit 2；超时 exit 3。

示例：
  embedpilot rtt read --session s1 --channel 0 --max-bytes 4096 --json
  embedpilot rtt read --session s1 --regex "TICK|ERROR" --format text --json
  embedpilot rtt stream --session s1 --channel 0 --duration 5 --interval-ms 50 --events ndjson
  embedpilot rtt stop --session s1 --json
"#;

const RTT_READ_LONG: &str = r#"用途：
  一次性从目标 RAM 的 SEGGER RTT Up 通道读取当前可读数据并写回 RdOff 消费游标，原始完整字节写入产物文件，
  stdout 返回摘要、text_preview（≤8KiB，或 hex 预览）与丢数据/NO_BLOCK_SKIP 告警。支持 --cb-address 显式指定控制块跳过扫描。

参数约束：
  --channel <N> 默认 0（不得超出控制块 MaxNumUpBuffers）；--max-bytes <BYTES> 默认 4096（本次最多读取字节数，环形回绕自动分两段读取）。
  --regex <REGEX> 可选正则过滤行（Rust `regex` 线性时间语法，非 PCRE；非法正则返回 exit 1）。
  --format <text|hex> 默认 text（非 UTF-8 用 lossy 替换 U+FFFD 显示；完整未截断原始字节始终写入 file）。
  --cb-address <ADDR> 可选显式控制块地址（支持 0x 前缀）。

安全级别 / 目标状态：
  读 SRAM 为 L0（运行中或停机状态均可读取，不要求 halt）。
  **消费 RdOff 副作用**：读取后 daemon 在持有探针租约前提下将新 RdOff 写回目标描述符 +16 处（无需 `--confirm`）；
  同一会话同一通道在 daemon 内串行化，避免并发 read/stream 抢占 RdOff。
  Flags 模式始终通过 `rtt_mode` 返回（NO_BLOCK_SKIP / NO_BLOCK_TRIM / BLOCK_IF_FIFO_FULL）；NO_BLOCK_SKIP 下目标缓冲满丢数据无法由主机精确计数，
  相关警告写入 `warnings`。若 `Evidence.data` 超过 8KiB 会自动转为文件引用。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { session_id, channel, cb_address, rtt_mode, bytes_read, matched_count?, text_preview,
  overflow_suspected, dropped_bytes_estimate?, file, warnings, evidence }。
  非法正则/参数 exit 1（INVALID_ARGUMENT）；RTT_CONTROL_BLOCK_NOT_FOUND（next_action 含确认固件 RTT 符号、未 gc、RAM 权限及 --cb-address）/
  MEMORY_OUT_OF_RANGE exit 2；超时 exit 3。

示例：
  embedpilot rtt read --session s1 --channel 0 --max-bytes 4096 --json
  embedpilot rtt read --session s1 --regex "^TICK" --cb-address 0x20000014 --json
  embedpilot rtt read --session s1 --format hex --max-bytes 64 --json
"#;

const RTT_WRITE_LONG: &str = r#"用途：
  主机作为生产者向 SEGGER RTT Down 通道环形缓冲写入激励字节（先写环形数据字节——回绕分两段写，再单独一次 4 字节对齐写入提交新 WrOff），
  可选 `--read-ms` 在写完后轮询读取 Up 通道回复（`reply_text` / `reply_preview` / `reply_bytes` / `reply_file`），仅用一根探针完成双向命令闭环。

参数约束：
  --channel <N> 默认 0（须 < MaxNumDownBuffers）；--data <文本> 与 --hex <hex字符串> 二选一且必填、非空，单次上限 16 KiB（hex 非法返回 INVALID_ARGUMENT exit 1；
  --data 文本支持常见转义 \\n、\\r、\\t 还原为换行/回车/制表符以便 shell 传参）。
  --cb-address <ADDR> 可选显式指定 RTT 控制块地址（跳过自动扫描，同样严格校验 RAM 边界、通道号、SizeOfBuffer 16..=65536 与 pBuffer 范围）。
  --read-ms <MS> 可选默认 0（0..=60000），--read-channel <N> 默认 0。
  注意：--read-ms 读取 Up 会像 `rtt read` 一样推进 Up 的 RdOff 消费游标（其他 RTT 读者将读不到这部分字节）。

安全级别 / 目标状态：
  **L2（写目标 SRAM Down 环形缓冲并推进 WrOff，触发目标命令/状态变化）**：必须显式加 `--confirm`；未加返回 CONFIRMATION_REQUIRED（exit 4，requires_confirmation=true），CB/缓冲零写入。
  `--dry-run` 不要求 `--confirm`，返回计划 CB 地址、通道、字节数与当前 Down 可用空间估算（`dry_run: true`），不写目标内存。
  **满缓冲保护**：每次写前重读 RdOff/WrOff，按 `free = SizeOfBuffer - used - 1` 计算可用空间；`data.len() > free` 立即返回 RTT_DOWN_FULL（exit 2, category=target, retryable=true，
  附 `free_bytes`/`buffer_size`/`requested_bytes`），绝不部分写入、绝不覆盖未读字节、WrOff 保持不变。
  同会话同 Down 通道在 daemon 内互斥串行化；Down `Flags` 在结果中如实返回。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { dry_run, session_id, channel, cb_address, bytes_written, down_wr_off_before, down_wr_off_after,
  down_free_before, down_free_after, flags, reply_text?, reply_preview?, reply_bytes?, reply_file?, warnings, evidence }。
  未加 --confirm exit 4；非法 hex/参数 exit 1（INVALID_ARGUMENT）；RTT_DOWN_FULL / CB 或 Down 描述符非法 / 越界 exit 2；超时 exit 3。
  审计日志记录 RPC 方法 `rtt_write`、字节数、confirmed 标志与 outcome。

示例：
  embedpilot rtt write --session s1 --data "PING\\n" --confirm --read-ms 600 --json
  embedpilot rtt write --session s1 --hex "50494e470a" --confirm --read-ms 600 --read-channel 0 --json
  embedpilot rtt write --session s1 --data "PING\\n" --dry-run --json
"#;

const RTT_STREAM_LONG: &str = r#"用途：
  在 daemon 后台线程中持续采集指定 RTT Up 通道（轮询读缓冲并回写 RdOff），原始字节持续写入产物文件；
  不阻塞 daemon 其它 RPC（如 `daemon status` 或 `rtt stop`）。CLI 通过非阻塞 task_wait RPC 轮询等待完成。

参数约束：
  --channel <N> 默认 0；--duration <SECONDS> 默认 10（采集秒数）；--interval-ms <MS> 默认 50（轮询间隔毫秒，1..=60000）。
  --max-bytes <BYTES> 默认 4194304（4MiB 总量安全上限，达到后提前结束并返回 limit_reached=true）。
  --regex <REGEX> 可选行过滤正则（非法正则 exit 1）；--cb-address <ADDR> 可选显式 CB 地址。
  --events ndjson：stdout 先输出单行动态进度 JSON 事件（形如 {"event":"progress","bytes_collected":...}），最后输出最终结果 JSON 对象（每行均可单独 JSON.parse）。
  可用 `embedpilot rtt stop --session <ID>` 或 `disconnect` 提前取消采集并收尾文件。

安全级别 / 目标状态：
  读 SRAM 为 L0（目标 running 或 halted 均可采集，不主动 halt）。
  **RdOff 消费副作用**：每次轮询读完均回写 RdOff 推进消费游标（daemon 内部自动执行，无需 `--confirm`），同通道与其它 RTT 读串行互斥。
  NO_BLOCK_SKIP 模式丢数据风险在 `warnings` 与 `overflow_suspected` 中明确报告，不伪造精确目标侧丢包数。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { task_id, channel, duration_ms, bytes_collected, chunks, matched_count?, file, rtt_mode,
  overflow_suspected, limit_reached, cancelled, warnings, evidence }。
  用法/正则错 exit 1；RTT_CONTROL_BLOCK_NOT_FOUND exit 2；超时 exit 3。

示例：
  embedpilot rtt stream --session s1 --channel 0 --duration 5 --interval-ms 50 --json
  embedpilot rtt stream --session s1 --channel 0 --duration 10 --regex "TICK" --events ndjson
"#;

const RTT_STOP_LONG: &str = r#"用途：
  幂等取消当前会话正在运行的 RTT 后台流任务（rtt stream），等待其关闭并 flush 文件句柄、写入最终统计。
  会话执行 `disconnect` 时也会自动取消并收尾所有该会话的后台采集任务。

参数约束：
  通过 `--session <ID>`（或 EMBEDPILOT_SESSION）指定会话；无运行中的流任务时返回 stopped_count=0 且 exit 0。

安全级别 / 目标状态：
  L0/L1 宿主任务取消（只停止 daemon 后台轮询线程与关闭文件，不修改目标代码或 Flash，不影响探针租约所有权）。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { session_id, kind:"rtt", stopped_count, stopped_task_ids, results, evidence }。
  会话不存在 exit 1；超时 exit 3。

示例：
  embedpilot rtt stop --session s1 --json
"#;

const SERIAL_LONG: &str = r#"用途：
  UART 串口列表、采集与激励注入（所有串口打开都经 daemon 执行，单端口拥有者租约保护）：
  - `serial list`：列出宿主串口（无需目标会话），提醒区分 USB 转串口（如 CH340 COM6）与调试器 VCOM（如 J-Link COM3）。
  - `serial capture`：监听串口原始字节流并全文落盘，支持 `--until <REGEX>` 命中早停、超时或字节上限停止。
  - `serial write`：向目标串口写入激励字节（L2，默认需 `--confirm`，支持 `--dry-run` 与 `--capture-ms` 同步收回包）。

参数约束：
  子命令 list / capture / write / stop。串口默认参数：--baud 115200（8N1，无校验无流控），--duration 默认 5 秒（capture 1..=300 秒）。

安全级别 / 目标状态：
  `serial capture` 与 `serial list` 为 L0（纯宿主串口监听，绝不要求目标 halt，也不改变目标运行状态）。
  `serial write` 属 L2（向外部目标注入激励），默认需 `--confirm`（未加返回 exit 4 CONFIRMATION_REQUIRED），`--dry-run` 不打开串口。
  同一规范化串口（Windows 忽略大小写与首尾空格，如 com6 == COM6）同一时刻只允许一个活动租约；冲突返回 SERIAL_PORT_BUSY（exit 2, retryable=true）。
  端口租约与句柄在任务完成、取消、`serial stop` 或会话 `disconnect` 时释放。

JSON 返回与退出码：
  成功 exit 0（--json 返回结构化对象）；参数/正则错 exit 1；SERIAL_PORT_BUSY / SERIAL_PORT_ERROR / UNSUPPORTED_CAPABILITY exit 2；
  超时 exit 3；未加 --confirm 的 serial write exit 4。

示例：
  embedpilot serial list --json
  embedpilot serial capture --port COM6 --baud 115200 --duration 5 --until "TICK seq=" --json
  embedpilot serial write --port COM6 --data "PING\n" --confirm --capture-ms 500 --json
  embedpilot serial write --port COM6 --hex --data "50494e470a" --confirm --json
"#;

const SERIAL_LIST_LONG: &str = r#"用途：
  列出本机当前枚举到的串口设备（名称、USB VID/PID、产品名、厂商与描述），无需目标会话。
  注意区分 USB 转串口适配器（例如 `USB-SERIAL CH340 (COM6)`）与调试器自带虚拟串口（例如 J-Link VCOM 常为 COM3）。

参数约束：
  无命令专属参数；通过 daemon RPC `serial_list` 调用，不打开任何串口句柄。

安全级别 / 目标状态：
  L0（只读枚举宿主串口设备列表，不打开 COM 口、不连接探针、不影响目标运行）。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { ports: [{ name, usb_vid?, usb_pid?, product?, manufacturer?, description? }], count }。
  枚举失败 SERIAL_PORT_ERROR exit 2；参数错 exit 1。

示例：
  embedpilot serial list --json
"#;

const SERIAL_CAPTURE_LONG: &str = r#"用途：
  采集串口 RX 字节流并完整写入产物文件，同时维护尾部滚动窗口（64KiB）匹配 `--until` 正则实现早停。
  返回首 ≤8KiB 与尾 ≤8KiB 的 lossy 文本预览及完整文件路径，不将大段日志塞进 stdout。

参数约束：
  --port <PORT> 必填（如 CH340 目标串口 COM6；勿误用 J-Link VCOM COM3）；--baud <BAUD> 默认 115200（8N1）；
  --duration <SECONDS> 默认 5，范围 1..=300 秒；--until <REGEX> 可选停止正则（Rust `regex` 语法，非 PCRE，非法正则 exit 1）；
  --max-bytes <BYTES> 默认 8388608（8MiB 安全上限）；`--ignore-first-ms <MS>`（默认 0）丢弃串口打开/采集起点前 N ms 内的字节毛刺（如 CH340 首字节杂波），返回新增 `ignore_first_ms`、`ignored_prefix_bytes`。
  同端口单拥有者：若端口已被其他会话/任务的 capture 或 write 占用（比较时去空格忽略大小写），立即返回 SERIAL_PORT_BUSY（exit 2, retryable=true）。
  可用 `embedpilot serial stop --session <ID>` 或 `disconnect` 提前停止。

安全级别 / 目标状态：
  L0（只读宿主串口，不打开探针句柄、不要求目标 halt、不改变目标运行状态）。任务结束、取消或断开会自动关闭串口句柄并释放端口租约。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { task_id, port, baud, bytes_read, duration_ms, matched, stop_reason, cancelled,
  head_preview, tail_preview, file, warnings, evidence }（stop_reason 为 "regex_match" / "duration" / "max_bytes" / "cancelled"）。
  参数或正则错误 exit 1；SERIAL_PORT_BUSY / SERIAL_PORT_ERROR exit 2；超时 exit 3。

示例：
  embedpilot serial capture --port COM6 --baud 115200 --duration 5 --json
  embedpilot serial capture --port COM6 --duration 10 --until "PONG_UART" --json
"#;

const SERIAL_WRITE_LONG: &str = r#"用途：
  向指定串口写入激励数据（如发送 "PING\n" 或 "BURST\n" 触发目标命令），可选 `--capture-ms` 在写完后继续监听一段时间
  并把回包预览与落盘文件一并返回，方便一条命令完成 PING/PONG 闭环验证。

参数约束：
  --port <PORT> 必填；--baud <BAUD> 默认 115200（8N1）；--data <DATA> 必填（默认按 UTF-8 文本原样发送；若加 `--hex` 则按十六进制字节串解析，如 50494e470a）；
  `--hex` 布尔开关表示 `--data` 是十六进制而非字面文本；--capture-ms <MS> 可选写后监听毫秒数（0..=60000）。
  同样受端口单拥有者租约保护（占用冲突返回 SERIAL_PORT_BUSY exit 2）。

安全级别 / 目标状态：
  **L2（向外部目标注入激励，可能触发目标动作/状态变化）**：默认必须显式加 `--confirm`；未加 `--confirm` 返回 CONFIRMATION_REQUIRED（exit 4，requires_confirmation=true）。
  `--dry-run` 仅返回计划写入的字节数、端口、波特率与 L2 说明，不打开串口、不连接探针、不写数据。串口 8N1 参数固定，不向目标 Flash 写入数据。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { dry_run, bytes_written, port, baud, capture_ms?, reply_bytes?, reply_preview?, reply_file?, warnings, evidence? }。
  未加 `--confirm` 或安全策略拒绝 exit 4；参数/hex 解析错误 exit 1；SERIAL_PORT_BUSY / SERIAL_PORT_ERROR exit 2；超时 exit 3。

示例：
  embedpilot serial write --port COM6 --data "PING" --confirm --capture-ms 500 --json
  embedpilot serial write --port COM6 --hex --data "42555253540a" --confirm --json
  embedpilot serial write --port COM6 --data "PING" --dry-run --json
"#;

const SERIAL_STOP_LONG: &str = r#"用途：
  幂等取消当前会话正在运行的 `serial capture` 后台采集任务，关闭串口句柄、释放串口单拥有者租约并返回最终统计。

参数约束：
  通过 `--session <ID>` 指定会话；没有活动采集任务时幂等返回 stopped_count=0。

安全级别 / 目标状态：
  L0/L1 宿主任务清理（只停止采集并释放端口句柄，不影响目标运行状态）。

JSON 返回与退出码：
  成功 exit 0，返回 { session_id, kind:"serial", stopped_count, stopped_task_ids, results, evidence }；会话不存在 exit 1。

示例：
  embedpilot serial stop --session s1 --json
"#;

const SAMPLE_LONG: &str = r#"用途：
  实时变量后台采样：从 ELF/DWARF 解析全局标量变量或结构体字段路径（如 `g_wave,g_tick_count,g_boot_config.timeout_ms`），
  在 daemon 后台线程按周期通过会话 `read_memory` 在目标运行期间连续读取内存（不 halt/resume 目标），原始序列写入 CSV 文件，
  stdout 只返回统计摘要（min/max/mean/first/last、实际周期、丢点估计、错误计数）与 CSV 文件路径，不把大段采样数组塞进 stdout。
  子命令 `sample stop` 取消当前会话活动采样任务并返回最终摘要。

参数约束：
  --symbols <NAME,...> 必填（逗号分隔，1..=32 个符号/字段路径）；--duration <SECONDS> 默认 5（1..=300 秒）；
  --period-ms <MS> 默认 100（1..=60000 且 <= duration*1000）；--elf <FILE> 可选（省略时使用会话 connect 时配置的 elf_path，两者都无返回 exit 1）；
  --output <CSV路径> 可选（默认 daemon 产物目录 `sample-*.csv`）；--max-samples <N> 默认 200000（达到提前结束 limit_reached=true）。
  变量不存在返回 SYMBOL_NOT_FOUND（exit 2）；非 RAM 地址默认拒绝以防 MMIO 副作用读；不支持采样的非标量类型返回明确错误。

安全级别 / 目标状态：
  L0（只读目标 SRAM，运行中连续采样，绝不静默 halt 目标；若某后端不支持运行时读内存会停止任务并返回明确错误而非悄悄停机）。
  注意：采样在目标运行期间连续进行，每行 CSV 样本来自不同时刻（非同一 stop_id 一致快照），每行均含实际时间戳 `t_ms`（表头 `seq,t_ms,<col1>,...`）。
  单次某列读失败记为 `ERR` 并累计 `read_error_count`，绝不写 0 冒充读数。
  `--events ndjson`：每约 0.5s 输出一条 `{"event":"progress","samples":...}` 进度事件，结束时输出最终摘要 JSON 对象（单行 JSON，stdout 逐行可解析）。

JSON 返回与退出码：
  成功 exit 0，`--json` 返回 { task_id, session_id, file, samples, duration_ms, requested_period_ms, actual_mean_period_ms,
  max_period_ms, missed_period_estimate, read_error_count, limit_reached, cancelled, symbols:[{name,address,byte_size,type_kind,field_path?}],
  stats:{<col>:{count,min,max,mean,first,last}}, run_state_at_end, warnings, evidence }（evidence 标明 `mode=live_memory_read` 与结束 stop_id）。
  用法/参数错（缺 --symbols/--elf、非法周期）exit 1；SYMBOL_NOT_FOUND / MEMORY_OUT_OF_RANGE / RTT 探针错误 exit 2；超时 exit 3。

示例：
  embedpilot sample --session s1 --elf scripts/m3-fixture/build/m3_fixture.axf --symbols g_wave,g_tick_count --duration 5 --period-ms 100 --json
  embedpilot sample --session s1 --symbols g_boot_config.timeout_ms --duration 2 --period-ms 50 --output out.csv --json
  embedpilot sample stop --session s1 --json
"#;

const SAMPLE_STOP_LONG: &str = r#"用途：
  幂等取消当前会话正在进行的 `sample` 后台采样任务，等待其 flush 并关闭 CSV 文件、计算最终统计摘要并返回。

参数约束：
  通过 `--session <ID>` 指定会话；无活动采样任务时幂等返回 stopped_count=0。

安全级别 / 目标状态：
  L0/L1 宿主采样任务取消（停止后台读内存循环，绝不 halt 或改变目标执行状态）。

JSON 返回与退出码：
  成功 exit 0，返回 { session_id, kind:"sample", stopped_count, stopped_task_ids, results, evidence }（results 中每项为 sample 最终摘要 JSON）。
  会话不存在 exit 1；超时 exit 3。

示例：
  embedpilot sample stop --session s1 --json
"#;

const BREAK_LONG: &str = r#"用途：
  管理硬件断点：break set / break clear / break list。Fake 模拟 Cortex-M 的 6 个硬件断点比较器。

参数约束：
  使用子命令 set（--address 必填）、clear（--address 必填）或 list。
  --address 支持 0x 十六进制或十进制，Thumb 位会被清零；地址须落在 Flash/SRAM 映射范围内。

安全级别 / 目标状态：
  set/clear 为 L1（改变调试执行状态，默认放行，不影响 stop_id）；list 为 L0（只读）。
  超出 6 个断点返回 BREAKPOINT_LIMIT（exit 2）。

JSON 返回与退出码：
  成功 exit 0；--json 返回 breakpoints/address/index/stop_id/evidence。
  参数错 1；地址越界/断点不存在/后端未实现 2；超时 3。

示例：
  embedpilot break set --backend fake --address 0x08000410 --session sess-demo --json
  embedpilot break list --backend fake --session sess-demo --json
"#;

const BREAK_SET_LONG: &str = r#"用途：
  在指定地址设置硬件断点（L1，默认放行），并在响应中附带不阻断正常设置的断点预检 precheck（M4）。

参数约束：
  --address <ADDR> 必填；地址须在目标 Flash/SRAM 内，Thumb 位会被清除（address & !1）；最多 6 个断点，重复设置幂等。
  --elf <FILE>（全局参数）可选；若未传但 connect 时配置了会话 elf_path，则复用会话 ELF 做预检。

precheck 预检含义（新增字段，不破坏原有顶层字段）：
  返回 precheck: { warnings: [...], hints: [...], elf_matches_target: bool|null, in_code_section: bool|null }
  - BREAKPOINT_OUTSIDE_FLASH（warnings）：去 Thumb 位后不在目标 Flash 区间（RAM 软件断点提示，不无故阻断后端支持的断点）。
  - ELF_FLASH_MISMATCH（warnings）：复用 M2 ELF↔Flash 比对（同一 stop_id 下读），若 elf_matches_target=false 给出该 warning，
    并在 hints 提示“代码已修改或未烧录到当前目标，请先执行 embedpilot flash 烧录后再设断点”（仅警告，不阻断手动强设）。
  - in_code_section：检查地址是否落在 ELF 可加载段/函数符号区间内，false 时在 hints 提示可能被 --gc-sections 回收、内联或非代码地址。
  - ELF 缺少 .debug_line（如 -O2/release 构建）时给温和 hints 提示（建议 -O0 -g 调试构建体验更佳），绝不硬编码拒绝 -O2 硬件断点。
  - 超硬件断点上限且后端未声明软件断点支持时返回 BREAKPOINT_LIMIT（exit 2）与清除旧断点提示。

安全级别 / 目标状态：
  L1（执行状态改变），不改变 stop_id 与内存；预检只读 Flash。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, breakpoint:{address,index}, breakpoints, precheck, evidence }。
  地址越界/达上限 exit 2；--dry-run 返回计划与安全分类（exit 0）。

示例：
  embedpilot break set --backend fake --address 0x08000410 --json
  embedpilot break set --session s1 --elf build/app.axf --address 0x08000410 --json
"#;

const BREAK_CLEAR_LONG: &str = r#"用途：
  清除指定地址的硬件断点（L1，默认放行）。

参数约束：
  --address <ADDR> 必填；断点不存在返回 BREAKPOINT_NOT_FOUND（exit 2）。

安全级别 / 目标状态：
  L1（执行状态改变），不改变 stop_id 与内存。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, address, breakpoints, evidence }。
  断点不存在 exit 2；--dry-run 返回计划与安全分类（exit 0）。

示例：
  embedpilot break clear --backend fake --address 0x08000410 --json
"#;

const BREAK_LIST_LONG: &str = r#"用途：
  列出当前会话已设置的硬件断点（L0 只读）。

参数约束：
  无命令专属参数。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, breakpoints, evidence }。
  后端不支持断点列表时返回 UNSUPPORTED_CAPABILITY（exit 2）。

示例：
  embedpilot break list --backend fake --json
"#;

const SKILL_LONG: &str = r#"用途：
  EmbedPilot Skill（SOP 层）管理入口：skill install 将编译期内嵌的 SKILL.md 与 references/ 完整目录安装到目标客户端 skills 目录。

参数约束：
  使用子命令 install（--dir <DIR> 可选，别名 --dest）。

安全级别 / 目标状态：
  宿主本地文件写入（非目标操作），不触碰目标、探针或串口，不需要 daemon 在线或 --session。

JSON 返回与退出码：
  成功 exit 0，返回 { installed, skill_name, target_dir, files, file_count }；参数错误 exit 1；本地写入失败 exit 2。

示例：
  embedpilot skill install --dir ./.claude/skills --json
"#;

const SKILL_INSTALL_LONG: &str = r#"用途：
  把编译期内嵌在 embedpilot 二进制中的 skills/embedpilot 目录（SKILL.md + references/troubleshooting.md +
  references/safety.md）安装到 `<DIR>/embedpilot/`。单二进制在任意当前工作目录运行都无需仓库源文件即可完整安装。

参数约束：
  --dir <DIR>（别名 --dest <DIR>）：目标客户端的 **skills 根目录**，文件写入 `<DIR>/embedpilot/...`
  （例如 `--dir .claude/skills` 会生成 `.claude/skills/embedpilot/SKILL.md`，不会多嵌套一层 embedpilot）。
  若省略 --dir，按以下优先级选择第一个已存在的目录作为 skills 根目录（顺序固定）：
    1. 当前工作目录下存在 `.claude/` 时的 `<cwd>/.claude/skills`
    2. `~/.claude/skills`（Claude Code）
    3. `~/.gemini/skills`（Antigravity / Gemini CLI）
    4. `~/.codex/skills`（Codex）
    5. `~/.cursor/skills`（Cursor）
  若以上均不存在且未指定 --dir，返回 INVALID_ARGUMENT（exit 1）并提示显式传 --dir（非交互命令，不弹窗）。
  拒绝将磁盘根目录（如 `C:\` 或 `/`）作为 --dir；只清理并重建受管子目录 `<DIR>/embedpilot`，绝不删除 `<DIR>` 根目录或其它 skill，
  保证重复安装干净幂等、不残留旧 reference 文件。

安全级别 / 目标状态：
  宿主本地文件写入（非目标硬件操作）；L0 硬件只读（不碰目标/探针/串口/daemon），无需 --session 或 daemon 在线，不需要 --confirm。

JSON 返回与退出码：
  成功 exit 0，返回 { installed: true, skill_name: "embedpilot", target_dir, files: [...], file_count }。
  参数错误（根目录路径、自动检测无候选）exit 1；文件系统创建/删除/写入失败 exit 2。

示例：
  embedpilot skill install --dir ./.claude/skills --json
  embedpilot skill install --dest ~/.claude/skills --json
  embedpilot skill install --json
"#;

const AUDIT_LONG: &str = r#"用途：
  查询 daemon 本地 JSONL 操作审计日志（M4）。包含全部经 daemon 处理的 RPC（含被安全门拒绝的写操作），
  为 Agent 自查与后续 Web GUI 审计时间线提供数据源。

参数约束：
  子命令 list（支持 --session <ID>、--limit <N> 默认 50 最大 1000、--safety-level <L0..L4> 过滤）。
  审计文件位置优先级：daemon 启动参数 `--audit-dir` > 环境变量 `EMBEDPILOT_AUDIT_DIR` >
  系统本地数据目录（Windows `%LOCALAPPDATA%\EmbedPilot\audit`，Linux `~/.local/share/EmbedPilot/audit` 或 `$XDG_DATA_HOME/EmbedPilot/audit`，
  macOS `~/Library/Application Support/EmbedPilot/audit`）下的 `audit.jsonl`。
  单文件追加写，单文件超过 10MiB 简单轮换为 `audit.jsonl.1`（只保留 1 份轮换）；写失败不影响调试命令执行（stderr 记一次 warning）。
  CLI 查询 `audit list` 走 daemon RPC 读取当前 daemon 正在写入的同一审计文件，因此 daemon 未运行时会按常规规则拉起（或用 `--no-auto-daemon`）。

安全级别 / 目标状态：
  L0（只读审计文件），不访问探针或目标内存，不改变目标状态。

JSON 返回与退出码：
  成功 exit 0，返回 { audit_dir, file, count, entries: [...], warnings }；审计文件不存在或为空返回 count=0, entries=[]（exit 0）。
  返回的 entries 按时间正序（旧→新，页内最早在前最新在最后）排列。
  每条 entry 字段：ts（ISO8601/RFC3339 UTC）、ts_ms、request_id、session_id、method（RPC 方法名）、safety_level（L0..L4）、
  confirmed（是否带 --confirm）、confirm_flash（是否带 --confirm-flash）、confirm_chip_erase、args_summary（只含地址/长度/端口/文件名等摘要，
  write-mem 数据只记 data_len 与前 16 字节 data_prefix_hex，不整段写 hex）、outcome（"ok" 或错误码如 SAFETY_DENIED）、exit_code、duration_ms、
  probe_serial、backend。
  非法 --safety-level 返回 INVALID_ARGUMENT（exit 1）；超限时 --limit 截断至 1000。

示例：
  embedpilot audit list --json
  embedpilot audit list --session sess-1 --limit 20 --json
  embedpilot audit list --safety-level L3 --limit 100 --json
"#;

const AUDIT_LIST_LONG: &str = AUDIT_LONG;

const WEB_LONG: &str = r#"用途：
  查询（并在需要时拉起）本地常驻 daemon 的内嵌 Web GUI 服务地址与一次性访问令牌（M5）。
  Web 服务仅绑定 IPv4 回环地址 127.0.0.1（OS 分配空闲端口或 EMBEDPILOT_WEB_PORT 指定端口），与 CLI 共用同一个 daemon 会话、后端连接与探针租约。

参数约束：
  --open（可选）：使用系统默认浏览器打开返回的带 `#token=` URL（Windows 使用 `cmd /c start "" <url>`，macOS `open`，Linux `xdg-open`）。
  --start（可选，兼容开关）：默认 `embedpilot web` 已会自动拉起 daemon 并确保 Web 监听已启动（通过内部 `web_info` RPC 幂等启动）。
  全局 --pipe / --audit-dir / --json / --no-auto-daemon 同样生效：默认在 daemon 未运行时自动拉起后台 daemon；若后台 daemon 以 EMBEDPILOT_NO_WEB=1 运行且未指定 --start，则返回 running=false 提示。

安全级别 / 与鉴权说明：
  安全级别：L0（本机回环查询与观测控制台，无目标副作用；主动动作走 `/api/action` 白名单与 daemon 安全门）。
  - 每次 daemon 启动生成独立的 32 字节安全随机十六进制令牌，不复用固定字符串。
  - URL 形如 http://127.0.0.1:<port>/#token=<token>：令牌放在 `#` fragment 中，浏览器不会把 fragment 发送给 HTTP 服务器。
  - 静态资源（/、/app.js、/style.css）允许无 token 加载；所有 /api/* 与 /ws 必须校验令牌（Bearer 头或 ?token=）。
  - 校验 Host 仅允许 127.0.0.1/localhost 对应端口；Origin 必须与自身匹配，防止 DNS rebinding 与跨站 CSRF。
  - Web GUI 与 CLI 共享同一 daemon 会话与探针租约，不另开 GDB Server；写内存/烧录/擦除不在 Web 动作白名单内。

如何停止：
  随 daemon 一起关闭：`embedpilot daemon stop`（或对应 `--pipe` 隔离端点的 `daemon stop`）。也可设置 `EMBEDPILOT_NO_WEB=1` 启动 daemon 以完全关闭 Web 监听。

JSON 返回与退出码：
  成功 exit 0。--json 返回 { running, url, listen, port, token? }（浏览器打开失败仅写 stderr warning，不影响返回 URL 与 exit 0）。
  Web REST `/api/action` 响应约定：成功 HTTP 200 `{ ok: true, result: <daemon报告JSON> }`；业务失败（如 SESSION_NOT_FOUND、SESSION_BUSY、PROBE_BUSY）HTTP 200 `{ ok: false, error: { code, message, retryable, next_action, ... } }`；非白名单动作/非 JSON Content-Type 返回 HTTP 400；未授权返回 401；Origin/Host 拒绝返回 403。
  daemon 未运行且禁用自动拉起、或 Web 被关闭且未加 --start 时返回明确错误或 running=false（退出码 0 表示查询成功但 running=false，或 DAEMON_UNAVAILABLE exit 2）。
  退出码：0 成功；1 参数/用法错误；2 daemon/目标不可用；3 超时。

示例：
  embedpilot web --json
  embedpilot web --open
  embedpilot --pipe my-bench web --start --open
"#;

/// Top-level CLI arguments.
#[derive(Parser, Debug)]
#[command(
    name = "embedpilot",
    version,
    about = "EmbedPilot：面向 AI Agent 的嵌入式调试 CLI（P0 / M1）",
    long_about = TOP_LONG_ABOUT,
    color = clap::ColorChoice::Never,
    propagate_version = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Commands,
}

/// Global options accepted before or after any subcommand.
#[derive(Args, Debug, Clone)]
pub struct GlobalArgs {
    /// stdout 只输出机器可读 JSON（错误也是合法 JSON；人类日志走 stderr）
    #[arg(long, global = true)]
    pub json: bool,

    /// 会话 ID（也可通过环境变量 EMBEDPILOT_SESSION 提供）
    #[arg(long, global = true, env = "EMBEDPILOT_SESSION", value_name = "ID")]
    pub session: Option<String>,

    /// 超时秒数，默认 30；0 表示零时间预算并立即返回 TIMEOUT（exit 3）
    #[arg(
        long,
        global = true,
        value_name = "SECONDS",
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(0..=86400)
    )]
    pub timeout: u64,

    /// 写操作预演：返回计划动作与安全分类，不访问或修改目标
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// 后端选择：auto | fake | probe-rs | jlink-gdb-server | openocd
    #[arg(long, global = true, value_enum, default_value_t = BackendArg::Auto, value_name = "BACKEND")]
    pub backend: BackendArg,

    /// 探针序列号或规范化 selector（如 cmsisdap:<SN> / jlink:<SN> / stlink:<SN>）
    #[arg(long, global = true, value_name = "SELECTOR")]
    pub probe: Option<String>,

    /// 覆盖目标器件型号（默认 GD32F303VE）
    #[arg(long, global = true, value_name = "PART")]
    pub target: Option<String>,

    /// ELF/AXF/OUT 固件路径（.elf/.axf/.out，上限 128MB），供 state/diagnose/symbol 使用
    #[arg(long, global = true, value_name = "FILE")]
    pub elf: Option<String>,

    /// CMSIS-SVD 文件路径（也可用 EMBEDPILOT_SVD 或 EMBEDPILOT_CMSIS_PACK_DIR + PDSC）
    #[arg(long, global = true, value_name = "FILE")]
    pub svd: Option<String>,

    /// 变量递归展开深度（1..=5，默认 3）
    #[arg(long, global = true, value_name = "N", default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=5))]
    pub depth: u8,

    /// 仅附着目标：不擦 Flash、不自动复位
    #[arg(long, global = true)]
    pub attach_only: bool,

    /// 初始连接请求的 SWD 时钟速度（kHz，如 `--speed <khz>`；省略为后端默认 4000）
    #[arg(long, global = true, value_name = "KHZ", value_parser = clap::value_parser!(u32).range(1..=100_000))]
    pub speed: Option<u32>,

    /// OpenOCD 目标配置脚本名或路径（如 `stm32f4x.cfg` 或完整路径），也可用 EMBEDPILOT_OPENOCD_TARGET_CFG
    #[arg(long, global = true, value_name = "CFG")]
    pub openocd_target_cfg: Option<String>,

    /// 防呆显式确认 L2 运行时写入（写 RAM/受控外设窗口、串口注入）；非安全授权令牌
    #[arg(long, global = true)]
    pub confirm: bool,

    /// 防呆显式确认 L3 Flash 烧录/范围擦除（默认拒绝）；非安全授权令牌
    #[arg(long, global = true)]
    pub confirm_flash: bool,

    /// 全片擦除额外独立防呆确认（erase --all 必须与 --confirm-flash 同时提供）
    #[arg(long, global = true)]
    pub confirm_chip_erase: bool,

    /// 审计日志目录（也可通过环境变量 EMBEDPILOT_AUDIT_DIR；自动拉起 daemon 时传递给子进程）
    #[arg(long, global = true, env = "EMBEDPILOT_AUDIT_DIR", value_name = "DIR")]
    pub audit_dir: Option<String>,

    /// daemon 本地 IPC 管道/套接字名（也可用环境变量 EMBEDPILOT_DAEMON_PIPE）
    #[arg(long, global = true, value_name = "NAME")]
    pub pipe: Option<String>,

    /// 禁用 CLI 自动拉起 daemon（测试用；也可用环境变量 EMBEDPILOT_NO_AUTO_DAEMON=1）
    #[arg(long, global = true)]
    pub no_auto_daemon: bool,

    /// 禁用内嵌 Web GUI 服务（等价环境变量 EMBEDPILOT_NO_WEB=1；daemon run/start 时生效）
    #[arg(long, global = true)]
    pub no_web: bool,

    /// 预留长操作事件流格式，目前仅接受 ndjson
    #[arg(long, global = true, value_name = "FORMAT", value_parser = ["ndjson"])]
    pub events: Option<String>,
}

/// Backend selection accepted on the CLI.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendArg {
    /// Auto-route by selector/probe: CMSIS-DAP -> probe-rs, J-Link -> jlink-gdb-server, ST-Link -> openocd
    Auto,
    /// In-memory FakeBackend simulating GD32F303VE (no hardware)
    Fake,
    /// probe-rs 0.32.0 hardware backend (CMSIS-DAP v1 HID / v2 Bulk)
    #[value(name = "probe-rs")]
    ProbeRs,
    /// SEGGER official JLinkGDBServerCL.exe over GDB RSP (official driver, no WinUSB)
    #[value(name = "jlink-gdb-server")]
    JLinkGdbServer,
    /// OpenOCD generic fallback via shared GDB RSP foundation
    #[value(name = "openocd")]
    OpenOcd,
}

impl From<BackendArg> for BackendKind {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Auto => BackendKind::Auto,
            BackendArg::Fake => BackendKind::Fake,
            BackendArg::ProbeRs => BackendKind::ProbeRs,
            BackendArg::JLinkGdbServer => BackendKind::JLinkGdbServer,
            BackendArg::OpenOcd => BackendKind::OpenOcd,
        }
    }
}

/// EmbedPilot P0 command surface (M0 skeleton).
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 一键只读自检：后端信息、能力位图、目标参数与 Evidence（L0；--probe-open 可选启动探测）
    #[command(about = "一键只读自检：后端信息、能力位图、目标参数与 Evidence（L0；--probe-open 可选启动探测）", long_about = DOCTOR_LONG)]
    Doctor(DoctorArgs),

    /// 建立会话、获取探针租约并将目标停机在复位向量（L1）
    #[command(about = "建立会话、获取探针租约并将目标停机在复位向量（L1）", long_about = CONNECT_LONG)]
    Connect,

    /// 断开后端会话并释放探针租约（L1）
    #[command(about = "断开后端会话并释放探针租约（L1）", long_about = DISCONNECT_LONG)]
    Disconnect,

    /// 烧录固件到 Flash（L3，默认拒绝；支持 --dry-run 预览）
    #[command(about = "烧录固件到 Flash（L3，默认拒绝；支持 --dry-run 预览）", long_about = FLASH_LONG)]
    Flash(FlashArgs),

    /// 擦除 Flash（全片或指定范围，L3，默认拒绝）
    #[command(about = "擦除 Flash（全片或指定范围，L3，默认拒绝）", long_about = ERASE_LONG)]
    Erase(EraseArgs),

    /// 恢复目标运行（L1）
    #[command(about = "恢复目标运行（L1）", long_about = RUN_LONG)]
    Run,

    /// 停止目标并返回新的 stop_id 与 PC（L1）
    #[command(about = "停止目标并返回新的 stop_id 与 PC（L1）", long_about = HALT_LONG)]
    Halt,

    /// 单步执行指令（L1）
    #[command(about = "单步执行指令（L1）", long_about = STEP_LONG)]
    Step(StepArgs),

    /// 复位目标并停机在复位向量（L1）
    #[command(about = "复位目标并停机在复位向量（L1）", long_about = RESET_LONG)]
    Reset,

    /// 读取目标状态、寄存器、故障寄存器与断点（L0）
    #[command(about = "读取目标状态、寄存器、故障寄存器与断点（L0）", long_about = STATE_LONG)]
    State,

    /// 抓取 HardFault 现场证据：逐位解码 + 异常栈帧 + 源码行 + 排序假设（L0）
    #[command(about = "抓取 HardFault 现场证据：逐位解码 + 异常栈帧 + 源码行 + 排序假设（L0）", long_about = DIAGNOSE_LONG)]
    Diagnose,

    /// RTOS 任务感知：列出 FreeRTOS/RTX5/ThreadX 任务状态、优先级与栈水位（L0）
    #[command(about = "RTOS 任务感知：列出 FreeRTOS/RTX5/ThreadX 任务状态、优先级与栈水位（L0）", long_about = RTOS_LONG)]
    Rtos(RtosArgs),

    /// 导出 GDB ELF core 转储与寄存器/RTOS 清单（L0；--halt 为 L1 短暂停机）
    #[command(about = "导出 GDB ELF core 转储与寄存器/RTOS 清单（L0；--halt 为 L1 短暂停机）", long_about = CORE_LONG)]
    Core(CoreArgs),

    /// ELF/AXF 符号与地址→源码行查询（L0；离线或带 --session 比对 Flash）
    #[command(about = "ELF/AXF 符号与地址→源码行查询（L0；离线或带 --session 比对 Flash）", long_about = SYMBOL_LONG)]
    Symbol(SymbolArgs),

    /// 读取目标内存（L0；大结果落盘为 artifact 引用）
    #[command(name = "read-mem", about = "读取目标内存（L0；大结果落盘为 artifact 引用）", long_about = READ_MEM_LONG)]
    ReadMem(ReadMemArgs),

    /// 写入目标内存（SRAM 为 L2 需确认，Flash 为 L3 默认拒绝；--dry-run 可预览）
    #[command(name = "write-mem", about = "写入目标内存（SRAM 为 L2 需确认，Flash 为 L3 默认拒绝；--dry-run 可预览）", long_about = WRITE_MEM_LONG)]
    WriteMem(WriteMemArgs),

    /// CMSIS-SVD 离线查询（L0；无需 daemon/探针）
    #[command(about = "CMSIS-SVD 离线查询（L0；无需 daemon/探针）", long_about = SVD_LONG)]
    Svd(SvdArgs),

    /// 按 SVD 读取并解码外设寄存器，或离线解码 --raw-value（L0）
    #[command(about = "按 SVD 读取并解码外设寄存器，或离线解码 --raw-value（L0）", long_about = PERIPH_LONG)]
    Periph(PeriphArgs),

    /// 主机侧 RTT 日志读取与流式采集（L0；M3 实现）
    #[command(about = "主机侧 RTT 日志读取与流式采集（L0；消费并回写目标 RdOff）", long_about = RTT_LONG)]
    Rtt(RttArgs),

    /// UART/串口列表与采集（L0；M3 实现）
    #[command(about = "UART 串口列表、采集（L0）与激励注入（L2 需 --confirm）", long_about = SERIAL_LONG)]
    Serial(SerialArgs),

    /// 后台定时采样 ELF 变量并落盘 CSV（L0；M3 实现）
    #[command(about = "后台定时采样 ELF 变量并落盘 CSV（L0；运行时读内存）", long_about = SAMPLE_LONG)]
    Sample(SampleArgs),

    /// 管理硬件断点：set / clear / list（L1/L0）
    #[command(about = "管理硬件断点：set / clear / list（L1/L0）", long_about = BREAK_LONG)]
    Break(BreakArgs),

    /// EmbedPilot Skill 安装（编译期内嵌，纯本地文件操作）
    #[command(about = "EmbedPilot Skill 安装（编译期内嵌，纯本地文件操作）", long_about = SKILL_LONG)]
    Skill(SkillArgs),

    /// 本机初始化辅助（默认 dry-run 预览；--apply 才写入用户 PATH / 安装 Skill，纯本地操作）
    #[command(about = "本机初始化辅助（默认 dry-run 预览；--apply 才写入用户 PATH / 安装 Skill，纯本地操作）", long_about = SETUP_LONG)]
    Setup(SetupArgs),

    /// CMSIS-Pack（.pack/解压目录）Flash 算法导入与本地缓存管理（纯本地文件操作，不走 daemon）
    #[command(about = "CMSIS-Pack Flash 算法导入与缓存查询（纯本地文件操作，不走 daemon）", long_about = PACK_LONG)]
    Pack(PackArgs),

    /// 查询 daemon 本地 JSONL 操作审计日志（L0 只读）
    #[command(about = "查询 daemon 本地 JSONL 操作审计日志（L0 只读）", long_about = AUDIT_LONG)]
    Audit(AuditArgs),

    /// 获取内嵌 Web GUI 的回环访问 URL（含 #token= 令牌），可选打开浏览器（L0）
    #[command(about = "获取内嵌 Web GUI 的回环访问 URL（含 #token= 令牌），可选打开浏览器（L0）", long_about = WEB_LONG)]
    Web(WebArgs),

    /// 管理常驻本地 daemon：start / status / stop / run
    #[command(about = "管理常驻本地 daemon：start / status / stop / run", long_about = DAEMON_LONG)]
    Daemon(DaemonArgs),
}

#[derive(Args, Debug)]
pub struct RtosArgs {
    #[command(subcommand)]
    pub command: RtosCommand,
}

#[derive(Subcommand, Debug)]
pub enum RtosCommand {
    /// 列出当前 FreeRTOS/RTX5/ThreadX 任务名称、状态、优先级、栈基址/大小与栈余量
    #[command(about = "列出当前 FreeRTOS/RTX5/ThreadX 任务名称、状态、优先级、栈基址/大小与栈余量", long_about = RTOS_TASKS_LONG)]
    Tasks(RtosTasksArgs),
}

#[derive(Args, Debug, Default)]
pub struct RtosTasksArgs {
    /// ELF/AXF 固件路径（缺省回落到 connect 时记录的会话 ELF；两者都无报错提示传 --elf）
    #[arg(long, value_name = "FILE")]
    pub elf: Option<String>,

    /// 指定 RTOS 内核类型：auto（默认自动检测 FreeRTOS→RTX5→ThreadX→RT-Thread→Zephyr）、freertos、rtx5、threadx、rtthread 或 zephyr；指定非匹配内核时返回 detected=false 并附说明
    #[arg(long, value_name = "KIND", default_value = "auto", value_parser = ["auto", "freertos", "rtx5", "threadx", "rtthread", "zephyr"])]
    pub rtos: String,

    /// 目标正在运行时先短暂 halt 停机再读取（L1 状态变化），避免链表跨切换撕裂；不加时运行中返回 TARGET_RUNNING(exit 2)
    #[arg(long)]
    pub halt: bool,
}

#[derive(Args, Debug)]
pub struct CoreArgs {
    #[command(subcommand)]
    pub command: CoreCommand,
}

#[derive(Subcommand, Debug)]
pub enum CoreCommand {
    /// 导出 GDB 兼容 ELF32 ARM core 文件与同名 .json 摘要清单
    #[command(about = "导出 GDB 兼容 ELF32 ARM core 文件与同名 .json 摘要清单", long_about = CORE_DUMP_LONG)]
    Dump(CoreDumpArgs),
}

#[derive(Args, Debug, Default)]
pub struct CoreDumpArgs {
    /// ELF/AXF 固件路径（用于 e_flags、可选 Flash PT_LOAD 及 manifest 中的 RTOS 摘要；缺省回落会话 ELF）
    #[arg(long, value_name = "FILE")]
    pub elf: Option<String>,

    /// core 文件输出路径（默认当前目录 `core_<session>_<stop_id>.core`；同时写出 `<core>.json` manifest）
    #[arg(long, value_name = "FILE")]
    pub out: Option<String>,

    /// 自定义采集起始物理地址（需与 --length 同时使用；仅允许合法 SRAM/RAM 区域）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub address: Option<u32>,

    /// 自定义采集字节长度（单次不超过 16MiB；内部按 4 字节对齐读取保证数据完整）
    #[arg(long, value_name = "BYTES", value_parser = parse_u32_auto)]
    pub length: Option<u32>,

    /// 显式请求采集整个目标 SRAM（默认行为即采集目标完整 SRAM，如 GD32F303VE 64KB 0x20000000..0x20010000）
    #[arg(long)]
    pub all_sram: bool,

    /// 额外包含 ELF 中的 Flash PT_LOAD 段为只读可执行 PT_LOAD（默认不包含以控制 core 文件大小）
    #[arg(long)]
    pub include_flash: bool,

    /// 目标运行时先执行 halt 获取新 stop_id 再采集；不加时目标运行中返回 TARGET_RUNNING(exit 2)
    #[arg(long)]
    pub halt: bool,
}

const RTOS_LONG: &str = r#"用途：
  RTOS 任务感知入口，支持 `rtos tasks` 子命令读取 FreeRTOS、CMSIS-RTOS RTX5（v5.9.0+）、ThreadX（v6.x）、RT-Thread（v5.2.2）与 Zephyr（v4.1.0）任务列表、优先级与栈水位。
  所有结构成员字段偏移均从 --elf（或会话记录的 ELF）的 DWARF 定义动态解析，不硬编码 TCB 偏移。

RTOS 检测与选择：
  --rtos <auto|freertos|rtx5|threadx|rtthread|zephyr> 默认 auto：按 FreeRTOS（pxCurrentTCB+pxReadyTasksLists）→ RTX5（osRtxInfo+DWARF）→ ThreadX（_tx_thread_created_ptr）→ RT-Thread（_object_container）→ Zephyr（_kernel.threads）顺序自动识别。
  显式指定 --rtos 时仅使用对应 provider；若目标 ELF 不匹配该内核，返回 detected=false, task_count=0, exit 0 并在 warnings 说明，不跨内核误报。
  非 RTOS 固件维持 detected=false, task_count=0, exit 0；非 RTOS 时 rtos_kind 省略（或 null），检测到内核时顶层附带 rtos_kind="freertos"|"rtx5"|"threadx"|"rtthread"|"zephyr"。

安全级别与退出码：
  默认 L0 只读：目标处于 halted 停机态时只读取 SRAM 链表与 TCB，不写目标内存、不复位、不运行。
  目标运行中未加 `--halt` 返回 TARGET_RUNNING（exit 2）；加 `--halt` 会先执行 halt 短暂停机（安全级别 L1），审计记录为 L1。
  参数/缺 --elf 错误 exit 1，目标侧错误 exit 2，成功 exit 0，超时 exit 3。

示例：
  embedpilot rtos tasks --session sess-1 --elf build/rtx5_fixture.axf --json
  embedpilot rtos tasks --session sess-1 --rtos threadx --halt --json
"#;

const RTOS_TASKS_LONG: &str = r#"用途：
  读取目标 RTOS 任务快照（支持 FreeRTOS / RTX5 / ThreadX / RT-Thread / Zephyr），从 DWARF 动态解析 TCB 与链表根成员偏移。
  顶层返回 rtos_kind（"freertos" / "rtx5" / "threadx" / "rtthread" / "zephyr"；未检测到 RTOS 时省略/为 null）与 kernel 字段，tasks[] 内原有键保持兼容。

参数说明：
  --session <ID>     目标会话 ID（必填，或通过环境变量 EMBEDPILOT_SESSION 指定）。
  --elf <FILE>       带 DWARF 的固件 ELF/AXF；缺省回落 connect 时记录的会话 ELF，两者都无返回 INVALID_ARGUMENT。
  --rtos <KIND>      auto（默认）| freertos | rtx5 | threadx | rtthread | zephyr。指定非匹配内核时返回 detected=false 并在 warnings 说明。
  --halt             当目标处于 running 时先 halt 获取新 stop_id 再读；未加 --halt 且目标 running 返回 TARGET_RUNNING（exit 2）。

各内核字段与栈水位诚实性说明：
  - FreeRTOS：stack_base=pxStack，stack_top=pxEndOfStack+4；扫描栈底 0xA5A5A5A5 填充字得到历史峰值低水位 stack_free_bytes（a5_fill_scan）。
    无运行时版本符号时 kernel_version=null。原有 FreeRTOS 行为完全不变。
  - RTX5：遍历 osRtxInfo.thread（ready/delay/wait/terminate/robin）与 thread.run.curr，TCB 取 osRtxThread_s 的 name/stack_mem/stack_size/sp/priority/state。
    state 映射 0=inactive/1=ready/2=running/3=blocked/4=terminated（细分等待态归一为 blocked 并在 state_raw 保留原值，如 delay=0x13、flags=0x13 等）。
    仅当 osRtxConfig.flags 开启 OS_STACK_WATERMARK（bit2）时扫描 0xCCCCCCCC（跳过栈底 0xE25A2EA5 魔术字，方法 cc_fill_scan，历史峰值含义）；
    若未开启水位填充则 stack_free_bytes=null（cc_fill_disabled），绝不编造。
  - ThreadX：遍历 _tx_thread_created_ptr 沿 tx_thread_created_next 环形链（当前线程参考 _tx_thread_current_ptr）。
    TCB 取 tx_thread_name/priority/state/stack_start/stack_end/stack_ptr；tx_thread_stack_end 为闭区间末字节（stack_size=end-start+1）。
    state 映射 TX_READY=0→ready、COMPLETED=1→completed、TERMINATED=2→terminated、SUSPENDED=3→suspended、SLEEP/QUEUE/SEMAPHORE 等=4..14→blocked，当前指针所指线程标 running，state_raw 保留原值。
    ThreadX 默认无跨配置保证的栈填充水位（支持 TX_DISABLE_STACK_FILLING 与自定义 TX_STACK_FILL），因此 stack_free_bytes 恒为 null 并附 stack_free_note/warnings 诚实说明；
    另提供 stack_used_current_estimate_bytes=(stack_top-stack_pointer) 明确标注仅为当前 SP 瞬时使用估算而非历史峰值。
  - RT-Thread：遍历 `_object_container` 中 `RT_Object_Class_Thread` 对象容器双链（container-of `rt_thread.parent.list`），当前线程参考 `_cpu.current_thread`。
    名称取 `rt_object.name` 内联字符数组（RT_NAME_MAX>0 时），优先级取 `sched_thread_ctx.sched_thread_priv.current_priority`（uint8，数值越小优先级越高，照实输出不颠倒）。
    state 映射 `stat & RT_THREAD_STAT_MASK(0x07)`：0=init、1=close、2=ready、3=running（当前 TCB 亦标 running）、4..7=suspend，state_raw 保留原值。
    `_thread_init` 固定以 `'#'`（0x23）填充栈，扫描栈底连续 0x23 得到 `stack_free_bytes`（0x23_fill_scan）。
  - Zephyr：要求固件开启 `CONFIG_THREAD_MONITOR=y`（DWARF 中 `z_kernel.threads` 存在），遍历 `_kernel.threads` 沿 `k_thread.next_thread` 单链（未开启该配置时 detected=false 并在 warnings 明确提示 CONFIG_THREAD_MONITOR=y）。
    名称同时支持 `k_thread.name` 内联 `char[N]` 与 `char *` 两种 DWARF 形态；优先级取 `base.prio`（int8 原始数值，越小优先级越高）；
    state 按 `base.thread_state` 的 `_THREAD_*` 位映射（DEAD→terminated、SUSPENDED→suspended、PENDING→blocked、SLEEPING→sleeping、QUEUED→ready 等），当前 `_kernel.cpus[0].current` 标 running，state_raw 保留位掩码原值。
    栈区间取 `stack_info.start`/`stack_info.size`（需 CONFIG_THREAD_STACK_INFO=y）；仅当内核启用 `CONFIG_INIT_STACKS` 时扫描栈底 0xAA 填充（aa_fill_scan），否则 stack_free_bytes=null 并附诚实说明。

安全级别与退出码：
  未加 --halt 时安全级别 L0 只读；加 --halt 时安全级别 L1 停机状态变更。非匹配固件返回 detected=false, task_count=0。
  成功或 detected=false exit 0；缺少 --elf 等用法参数错误 exit 1；目标 running 未加 --halt（TARGET_RUNNING）或固件加载失败 exit 2；超时 exit 3；安全拒绝 exit 4。

示例：
  embedpilot rtos tasks --session sess-1 --elf crates/ep-target/tests/fixtures/rtos_fixture.axf --json
  embedpilot rtos tasks --session sess-1 --elf build/rtx5_fixture.axf --rtos rtx5 --halt --json
"#;

const CORE_LONG: &str = r#"用途：
  GDB ELF core 导出工具集，目前支持 `core dump` 将目标停机现场导出为标准 32 位 ARM ELF ET_CORE 文件。

安全级别与退出码：
  默认安全级别 L0 只读（在已停机目标上只读 RAM 并写主机磁盘文件）；加 `--halt` 时先短暂停机（安全级别 L1）。
  成功 exit 0；用法参数错误 exit 1；目标 running 无 --halt（TARGET_RUNNING）或目标/内存范围错误 exit 2；超时 exit 3。
  单次导出限制最大 16MiB（累计不超过 32MiB），禁止导出非 RAM 的无意义超大地址空洞。

示例：
  embedpilot core dump --session sess-1 --elf build/rtos_fixture.axf --out crash.core --json
  embedpilot core dump --session sess-1 --address 0x20000000 --length 0x10000 --halt --json
"#;

const CORE_DUMP_LONG: &str = r#"用途：
  导出 GDB ELF core 文件（ELF32 小端、e_type=ET_CORE(4)、e_machine=EM_ARM(40)、PT_NOTE 携带 NT_PRSTATUS
  18 个通用寄存器 r0..r12/sp/lr/pc/cpsr(xpsr)，以及若干 PT_LOAD 内存段），同时写出 `<out>.json` manifest
  （含 session_id、stop_id、寄存器快照、segments、elf_path、FreeRTOS 任务摘要与 warnings），方便离线分析或 GDB 加载。

默认采集范围：
  不传 `--address` 时默认采集整个目标 SRAM（如 GD32F303VE 的 `[0x20000000, 0x20010000)` 64KiB），使所有 FreeRTOS
  任务栈与 heap_4 堆完整落在一个连续 PT_LOAD 内；若 ELF 有额外 RAM PT_LOAD 也会合并去重。`--all-sram` 与默认一致。
  传 `--address` + `--length` 时只采指定 SRAM/RAM 区间（按 4 字节对齐读取，单次上限 16MiB，拒绝空洞/越界区间）。
  传 `--include-flash` 时额外加入 ELF Flash PT_LOAD 段（只读可执行 flags）。

安全级别与退出码：
  安全级别：目标 running 且未传 `--halt` 时返回 TARGET_RUNNING（exit 2, category=target，next_action 提示先 halt 或加 --halt）。
  传 `--halt` 时先 halt（安全级别 L1）获取新 stop_id 再读，其余情况安全级别为 L0。所有段都校验同一 stop_id（若读取期间 stop_id 变化返回 MIXED_STOP_STATE exit 2，
  绝不拼出混合状态 core）。e_flags 从 --elf ELF header 继承（无 ELF 时为 0x05000000 硬浮点 ABI）。
  成功 exit 0；参数错误 exit 1；TARGET_RUNNING/MIXED_STOP_STATE/MEMORY_OUT_OF_RANGE exit 2；超时 exit 3；安全拒绝 exit 4。

参数：
  --session <ID>    会话 ID（也可用环境变量 EMBEDPILOT_SESSION）。
  --elf <FILE>      可选 ELF/AXF（缺省用会话 ELF；无 ELF 也可导出 SRAM core）。
  --out <FILE>      输出 core 路径；默认当前目录 `core_<session>_<stop_id>.core`（JSON 返回绝对路径 file 与 manifest_file）。

注意：本机未安装 arm-none-eabi-gdb 时，core 文件可通过离线 ELF 结构解析、`object` 库或安装 GDB 后执行
`arm-none-eabi-gdb <axf> <core>`（或 gdb-multiarch）验证。本命令本身绝不会自动启动 GDB 或连接真实硬件。

示例：
  embedpilot core dump --session sess-1 --elf crates/ep-target/tests/fixtures/rtos_fixture.axf --out out/fault.core --json
  embedpilot core dump --session sess-1 --address 0x20000000 --length 65536 --halt --json
"#;

#[derive(Args, Debug, Default)]
pub struct WebArgs {
    /// 使用系统默认浏览器打开带 #token= 令牌的 Web GUI URL
    #[arg(long)]
    pub open: bool,
    /// 若 daemon 以 EMBEDPILOT_NO_WEB=1 关闭 Web 启动，则通过 RPC 动态拉起 Web 服务
    #[arg(long)]
    pub start: bool,
}

#[derive(Args, Debug, Default)]
pub struct DoctorArgs {
    /// 以有硬超时的独立子进程执行一次 JLinkGDBServerCL.exe 启动探测（默认关闭；仅 jlink-gdb-server/auto）
    #[arg(long)]
    pub probe_open: bool,
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// 启动后台常驻 daemon（幂等：已在运行则报告已运行）
    #[command(about = "启动后台常驻 daemon（幂等）", long_about = DAEMON_START_LONG)]
    Start,

    /// 查询 daemon 运行状态、活跃会话与探针租约
    #[command(about = "查询 daemon 运行状态、活跃会话与探针租约", long_about = DAEMON_STATUS_LONG)]
    Status,

    /// 请求 daemon 优雅退出并清理会话/租约与子进程
    #[command(about = "请求 daemon 优雅退出并清理会话/租约与子进程", long_about = DAEMON_STOP_LONG)]
    Stop,

    /// 前台运行 daemon 服务循环（供后台拉起与调试）
    #[command(about = "前台运行 daemon 服务循环（供后台拉起与调试）", long_about = DAEMON_RUN_LONG)]
    Run,
}

#[derive(Args, Debug)]
pub struct FlashArgs {
    /// 固件文件路径（.bin / .elf / .hex）
    #[arg(long, value_name = "FILE")]
    pub file: String,

    /// 写入起始地址（十六进制或十进制；默认 GD32F303VE Flash 基址 0x08000000）
    #[arg(long, value_name = "ADDR", default_value = "0x08000000", value_parser = parse_u32_auto)]
    pub address: u32,
}

#[derive(Args, Debug)]
pub struct EraseArgs {
    /// 全片擦除（L3）；与 --address/--length 互斥
    #[arg(long, conflicts_with_all = ["address", "length"])]
    pub all: bool,

    /// 擦除起始地址（必须与 --length 同时使用）
    #[arg(long, value_name = "ADDR", requires = "length", value_parser = parse_u32_auto)]
    pub address: Option<u32>,

    /// 擦除长度（字节，必须与 --address 同时使用）
    #[arg(long, value_name = "BYTES", requires = "address", value_parser = parse_u64_auto)]
    pub length: Option<u64>,
}

#[derive(Args, Debug)]
pub struct StepArgs {
    /// 单步次数（1..=100000；命中硬件断点时提前停止）
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    pub count: u32,
}

#[derive(Args, Debug)]
pub struct ReadMemArgs {
    /// 读取起始地址（0x 十六进制或十进制）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub address: u32,

    /// 读取字节数（>0，且不得超出目标映射区间）
    #[arg(long, value_name = "BYTES", value_parser = parse_u64_auto)]
    pub length: u64,
}

#[derive(Args, Debug)]
pub struct WriteMemArgs {
    /// 写入起始地址（0x 十六进制或十进制）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub address: u32,

    /// 十六进制字节串（如 deadbeef，可带 0x 前缀，长度须为偶数且非空）
    #[arg(long, value_name = "HEX")]
    pub data: HexBytes,
}

/// Parsed hexadecimal byte payload for `write-mem --data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexBytes(pub Vec<u8>);

impl std::str::FromStr for HexBytes {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        parse_hex_bytes(input).map(Self)
    }
}

#[derive(Args, Debug)]
pub struct SymbolArgs {
    /// 按符号名查询（与 --address 互斥）
    #[arg(long, value_name = "SYMBOL", group = "symbol_query")]
    pub name: Option<String>,

    /// 按地址查询（十六进制或十进制，与 --name 互斥）
    #[arg(long, value_name = "ADDR", group = "symbol_query", value_parser = parse_u32_auto)]
    pub address: Option<u32>,
}

#[derive(Args, Debug)]
pub struct PeriphArgs {
    /// 外设名称（来自 SVD）
    #[arg(long, value_name = "NAME")]
    pub peripheral: String,

    /// 可选寄存器名称
    #[arg(long, value_name = "NAME")]
    pub register: Option<String>,

    /// 可选纯离线解码原始寄存器值（十六进制或十进制；不碰目标/daemon）
    #[arg(long, value_name = "HEX", value_parser = parse_u32_auto)]
    pub raw_value: Option<u32>,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct SampleArgs {
    /// 要采样的变量符号或结构体字段列表（逗号分隔，1..=32 个；`sample stop` 时无需提供）
    #[arg(long, value_name = "SYMBOLS", value_delimiter = ',')]
    pub symbols: Option<Vec<String>>,

    /// 采样时长（秒，1..=300）
    #[arg(long, value_name = "SECONDS", default_value_t = 5)]
    pub duration: u64,

    /// 轮询周期（毫秒，1..=60000 且不大于 duration*1000）
    #[arg(long, value_name = "MS", default_value_t = 100)]
    pub period_ms: u64,

    /// CSV 输出文件路径（默认 daemon 产物目录 sample-*.csv）
    #[arg(long, value_name = "CSV")]
    pub output: Option<String>,

    /// 最大采样行数安全上限（达到提前结束并标 limit_reached）
    #[arg(long, value_name = "N", default_value_t = 200_000)]
    pub max_samples: u64,

    /// 可选子命令（如 `sample stop`）
    #[command(subcommand)]
    pub command: Option<SampleCommand>,
}

#[derive(Subcommand, Debug)]
pub enum SampleCommand {
    /// 取消当前会话活动采样任务并返回最终摘要
    #[command(about = "取消当前会话活动采样任务并返回最终摘要", long_about = SAMPLE_STOP_LONG)]
    Stop,
}

#[derive(Args, Debug)]
pub struct SvdArgs {
    #[command(subcommand)]
    pub command: SvdCommand,
}

#[derive(Subcommand, Debug)]
pub enum SvdCommand {
    /// 列出 SVD 外设/寄存器（离线，M2 实现）
    #[command(about = "列出 SVD 外设/寄存器（离线，M2 实现）", long_about = SVD_LIST_LONG)]
    List(SvdListArgs),

    /// 查询单个外设或寄存器（离线，M2 实现）
    #[command(about = "查询单个外设或寄存器（离线，M2 实现）", long_about = SVD_GET_LONG)]
    Get(SvdGetArgs),
}

#[derive(Args, Debug)]
pub struct SvdListArgs {
    /// SVD 文件路径（省略时使用全局 --svd、EMBEDPILOT_SVD 或 CMSIS-Pack 解析结果）
    #[arg(long, value_name = "FILE")]
    pub file: Option<String>,

    /// 按外设名称/描述子串过滤（大小写不敏感）
    #[arg(long, value_name = "TEXT")]
    pub filter: Option<String>,
}

#[derive(Args, Debug)]
pub struct SvdGetArgs {
    /// 外设名称
    #[arg(long, value_name = "NAME")]
    pub peripheral: String,

    /// 可选寄存器名称
    #[arg(long, value_name = "NAME")]
    pub register: Option<String>,

    /// SVD 文件路径（省略时使用全局 --svd、EMBEDPILOT_SVD 或 CMSIS-Pack 解析结果）
    #[arg(long, value_name = "FILE")]
    pub file: Option<String>,
}

#[derive(Args, Debug)]
pub struct RttArgs {
    #[command(subcommand)]
    pub command: RttCommand,
}

#[derive(Subcommand, Debug)]
pub enum RttCommand {
    /// 一次性读取 RTT 通道、推进 RdOff 并落盘（L0 读内存 + 内部 RdOff 回写）
    #[command(about = "一次性读取 RTT 通道、推进 RdOff 并落盘（L0 读内存 + 内部 RdOff 回写）", long_about = RTT_READ_LONG)]
    Read(RttReadArgs),

    /// 向 RTT Down 通道写入激励字节（L2，需 --confirm；支持 --hex/--read-ms 收回包）
    #[command(about = "向 RTT Down 通道写入激励字节（L2，需 --confirm；支持 --hex/--read-ms 收回包）", long_about = RTT_WRITE_LONG)]
    Write(RttWriteArgs),

    /// daemon 后台持续采集 RTT 通道并落盘（支持 --regex/--interval-ms/--events ndjson）
    #[command(about = "daemon 后台持续采集 RTT 通道并落盘（支持 --regex/--interval-ms/--events ndjson）", long_about = RTT_STREAM_LONG)]
    Stream(RttStreamArgs),

    /// 幂等取消当前会话的 RTT 后台流任务
    #[command(about = "幂等取消当前会话的 RTT 后台流任务", long_about = RTT_STOP_LONG)]
    Stop,
}

#[derive(Args, Debug)]
pub struct RttReadArgs {
    /// RTT 通道号（默认 0）
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub channel: u16,

    /// 单次最多读取字节数
    #[arg(long, value_name = "BYTES", default_value_t = 4096)]
    pub max_bytes: u32,

    /// 可选正则过滤行（Rust `regex` 语法；非法正则 exit 1）
    #[arg(long, value_name = "REGEX")]
    pub regex: Option<String>,

    /// 预览格式：text（lossy UTF-8）或 hex
    #[arg(long, value_name = "FORMAT", default_value = "text", value_parser = ["text", "hex"])]
    pub format: String,

    /// 显式指定 RTT 控制块 RAM 地址（跳过 RAM 扫描）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub cb_address: Option<u32>,
}

#[derive(Args, Debug)]
pub struct RttWriteArgs {
    /// RTT Down 通道号（默认 0，须小于 MaxNumDownBuffers）
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub channel: u16,

    /// 要写入的 UTF-8 文本（与 --hex 二选一且必填；支持 \\n 转义换行，单次上限 16 KiB）
    #[arg(
        long,
        value_name = "TEXT",
        conflicts_with = "hex",
        required_unless_present = "hex"
    )]
    pub data: Option<String>,

    /// 十六进制字节串（与 --data 二选一且必填，如 50494e470a）
    #[arg(long, value_name = "HEX", conflicts_with = "data")]
    pub hex: Option<String>,

    /// 可选：写完后在最多 read_ms 内轮询读 Up 收集回包（会推进 Up RdOff 消费游标）
    #[arg(long, value_name = "MS", default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=60_000))]
    pub read_ms: u64,

    /// 可选：--read-ms 读取的 Up 通道号（默认 0）
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub read_channel: u16,

    /// 显式指定 RTT 控制块 RAM 地址（跳过 RAM 扫描）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub cb_address: Option<u32>,
}

#[derive(Args, Debug)]
pub struct RttStreamArgs {
    /// RTT 通道号（默认 0）
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub channel: u16,

    /// 采集时长（秒）
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    pub duration: u64,

    /// 轮询间隔（毫秒）
    #[arg(long, value_name = "MS", default_value_t = 50)]
    pub interval_ms: u64,

    /// 采集总量安全上限（字节，默认 4MiB；达到提前结束 limit_reached）
    #[arg(long, value_name = "BYTES", default_value_t = 4_194_304)]
    pub max_bytes: u64,

    /// 可选行过滤正则（Rust `regex` 语法；非法正则 exit 1）
    #[arg(long, value_name = "REGEX")]
    pub regex: Option<String>,

    /// 显式指定 RTT 控制块 RAM 地址（跳过 RAM 扫描）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub cb_address: Option<u32>,
}

#[derive(Args, Debug)]
pub struct SerialArgs {
    #[command(subcommand)]
    pub command: SerialCommand,
}

#[derive(Subcommand, Debug)]
pub enum SerialCommand {
    /// 列出可用串口（区分 USB 转串口与调试器 VCOM）
    #[command(about = "列出可用串口（区分 USB 转串口与调试器 VCOM）", long_about = SERIAL_LIST_LONG)]
    List,

    /// 采集串口输出并落盘，支持 --until 正则早停（L0，单端口拥有者）
    #[command(about = "采集串口输出并落盘，支持 --until 正则早停（L0，单端口拥有者）", long_about = SERIAL_CAPTURE_LONG)]
    Capture(SerialCaptureArgs),

    /// 向串口写入激励数据（L2，默认需 --confirm；支持 --hex/--capture-ms）
    #[command(about = "向串口写入激励数据（L2，默认需 --confirm；支持 --hex/--capture-ms）", long_about = SERIAL_WRITE_LONG)]
    Write(SerialWriteArgs),

    /// 幂等取消当前会话的 serial capture 任务并释放端口租约
    #[command(about = "幂等取消当前会话的 serial capture 任务并释放端口租约", long_about = SERIAL_STOP_LONG)]
    Stop,
}

#[derive(Args, Debug)]
pub struct SerialCaptureArgs {
    /// 串口名（目标串口如 COM6；勿误用 J-Link VCOM COM3）
    #[arg(long, value_name = "PORT")]
    pub port: String,

    /// 波特率（8N1）
    #[arg(long, value_name = "BAUD", default_value_t = 115200)]
    pub baud: u32,

    /// 采集时长（秒，1..=300）
    #[arg(long, value_name = "SECONDS", default_value_t = 5)]
    pub duration: u64,

    /// 早停正则表达式（Rust `regex` 语法，命中即提前结束）
    #[arg(long, value_name = "REGEX")]
    pub until: Option<String>,

    /// 字节数安全上限（默认 8MiB）
    #[arg(long, value_name = "BYTES", default_value_t = 8_388_608)]
    pub max_bytes: u64,

    /// 忽略采集开始后的前 N 毫秒毛刺字节（默认 0；丢弃字节不计入 bytes_read、不参与 --until 正则匹配）
    #[arg(long, value_name = "MS", default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=60_000))]
    pub ignore_first_ms: u64,
}

#[derive(Args, Debug)]
pub struct SerialWriteArgs {
    /// 串口名（必填）
    #[arg(long, value_name = "PORT")]
    pub port: String,

    /// 波特率（8N1，默认 115200）
    #[arg(long, value_name = "BAUD", default_value_t = 115200)]
    pub baud: u32,

    /// 要发送的数据（默认 UTF-8 文本；加 --hex 时为十六进制字节串）
    #[arg(long, value_name = "DATA")]
    pub data: String,

    /// 将 --data 按十六进制字节串解析
    #[arg(long)]
    pub hex: bool,

    /// 写完后继续监听回包的毫秒数（可选）
    #[arg(long, value_name = "MS")]
    pub capture_ms: Option<u64>,

    /// 忽略 --capture-ms 回包采集窗口起点的毛刺毫秒数（默认 0；丢弃字节不计入回包预览/文件）
    #[arg(long, value_name = "MS", default_value_t = 0, value_parser = clap::value_parser!(u64).range(0..=60_000))]
    pub ignore_first_ms: u64,
}

#[derive(Args, Debug)]
pub struct BreakArgs {
    #[command(subcommand)]
    pub command: BreakCommand,
}

#[derive(Subcommand, Debug)]
pub enum BreakCommand {
    /// 设置硬件断点（L1）
    #[command(about = "设置硬件断点（L1）", long_about = BREAK_SET_LONG)]
    Set(BreakSetArgs),

    /// 清除硬件断点（L1）
    #[command(about = "清除硬件断点（L1）", long_about = BREAK_CLEAR_LONG)]
    Clear(BreakClearArgs),

    /// 列出硬件断点（L0）
    #[command(about = "列出硬件断点（L0）", long_about = BREAK_LIST_LONG)]
    List,
}

#[derive(Args, Debug)]
pub struct BreakSetArgs {
    /// 断点地址（0x 十六进制或十进制；Thumb 位会被清除）
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub address: u32,
}

#[derive(Args, Debug)]
pub struct BreakClearArgs {
    /// 要清除的断点地址
    #[arg(long, value_name = "ADDR", value_parser = parse_u32_auto)]
    pub address: u32,
}

#[derive(Args, Debug, Default, Clone)]
pub struct SetupArgs {
    /// 真正执行选中的写入动作（默认 dry-run 只读预览，不写注册表也不写磁盘 skills 目录）
    #[arg(long)]
    pub apply: bool,

    /// 将 embedpilot.exe 所在目录加入用户级 HKCU\Environment\Path（与 --remove-from-path 互斥）
    #[arg(long, conflicts_with = "remove_from_path")]
    pub add_to_path: bool,

    /// 从用户级 HKCU\Environment\Path 移除 embedpilot.exe 所在目录
    #[arg(long)]
    pub remove_from_path: bool,

    /// 安装内嵌 Skill 到默认已存在的客户端 skills 目录（或用 --skill-dir 指定目录）
    #[arg(long)]
    pub install_skill: bool,

    /// 自定义 skills 根目录（安装到 <DIR>/embedpilot/；指定此参数即视为安装 Skill）
    #[arg(long, value_name = "DIR")]
    pub skill_dir: Option<String>,
}

#[derive(Args, Debug)]
pub struct SkillArgs {
    #[command(subcommand)]
    pub command: SkillCommand,
}

#[derive(Subcommand, Debug)]
pub enum SkillCommand {
    /// 安装 EmbedPilot Skill 到指定/检测到的客户端 skills 目录（M4 实现）
    #[command(about = "安装 EmbedPilot Skill 到指定/检测到的客户端 skills 目录（M4 实现）", long_about = SKILL_INSTALL_LONG)]
    Install(SkillInstallArgs),
}

const SETUP_LONG: &str = r#"用途：
  本机初始化辅助：检查 `embedpilot` 所在目录是否已加入用户 PATH，并将编译期内嵌的 Skill
  安装到 AI 客户端 skills 目录。纯本地操作，不走 daemon、不打开探针 USB、不启动 GDB Server、不碰串口。

默认安全模式（dry-run 只读预览）：
  不加 `--apply` 时仅输出计划与当前状态（`dry_run=true, applied=false`），绝不修改注册表、绝不写入任何 skills 目录。
  只有显式加 `--apply` 才会执行选中的写入动作（`dry_run=false, applied=true`）。

参数约束：
  --apply            真正执行选中的 --add-to-path / --remove-from-path / --install-skill（或 --skill-dir）动作。
  --add-to-path      将 embedpilot.exe 所在目录追加到 HKCU\\Environment\\Path（仅用户级，不改 HKLM，无需管理员权限）。
                     保留原有 `%VAR%` 字面量不展开（写入为 REG_EXPAND_SZ），按分号切分做大小写不敏感去重比对。
                     写入后广播 WM_SETTINGCHANGE，但已打开的终端不会自动继承新 PATH，需新开终端。
  --remove-from-path 从用户 PATH 移除 embedpilot.exe 所在目录（方便撤销；与 --add-to-path 互斥）。
                     非 Windows 平台不修改 shell dotfile，返回 status="unsupported" 并给出 export PATH 提示（exit 0）。
  --install-skill    安装内嵌 Skill：未指定 --skill-dir 时安装到已存在的 `~/.claude/skills`（当 ~/.claude 存在）
                     及本机已存在的 `~/.gemini/skills`、`~/.codex/skills`、`~/.cursor/skills`；无任何默认目标时不乱建目录。
  --skill-dir <DIR>  指定自定义 skills 根目录（安装到 `<DIR>/embedpilot/...`）；单独指定 `--skill-dir` 即视为请求安装 Skill。
  裸运行 `embedpilot setup`（不带上述选项）：预览当前 exe 路径、PATH 是否已包含 exe 目录、建议的 Skill 安装目标、
  本地工具二进制可用性摘要（仅查文件存在，不启动 GDB Server）与 SVD/Pack 使用提示（不做 SVD 自动绑定，需显式 `--svd`）。

安全级别与退出码：
  本地环境配置（L0 级只读预览 / 显式 `--apply` 本地写入；不访问目标硬件，不触碰真实会话）。
  成功或预览 exit 0（非 Windows 的 PATH unsupported 提示同样 exit 0）；参数冲突/非法参数 exit 1；本地读写失败 exit 2。

JSON 返回与退出码：
  返回 `{ dry_run, applied, actions: [{ kind, status, detail, ... }], current_exe, exe_dir, path_already_configured, skill_targets, environment_tools, svd_hint, warnings }`。

示例：
  embedpilot setup --json
  embedpilot setup --add-to-path --install-skill --json
  embedpilot setup --apply --add-to-path --install-skill --json
  embedpilot setup --apply --install-skill --skill-dir ./.claude/skills --json
  embedpilot setup --remove-from-path --json
"#;

const PACK_LONG: &str = r#"用途：
  管理本地 CMSIS-Pack Flash 算法缓存：把厂商 DFP（如 GD32F30x_DFP-2.2.1.pack 或已解压目录）中的
  PDSC 与 .FLM 转换为 probe-rs 原生 target YAML 并缓存（同时解压匹配 SVD 并记录路径到 manifest.json）。

参数约束：
  子命令 `pack import <PACK> [--target <型号>] [--dir <目录>]` 与 `pack list [--dir <目录>]`。

安全级别 / 目标状态：
  安全级别：纯本地文件读写（L0，不连接 daemon、不打开探针 USB、不触碰串口或目标板，不建立会话）。
  默认缓存目录优先级：--dir > 环境变量 EMBEDPILOT_TARGET_CACHE_DIR > %LOCALAPPDATA%\EmbedPilot\targets
  （非 Windows 使用 XDG/HOME data 目录）。重复导入幂等覆盖同包同版本 family 目录，采用临时目录原子替换，失败不留半成品。
  导入后 `--backend probe-rs` 在对应芯片无内置 Flash 算法时会自动查找缓存 YAML（内置已有非空算法则优先内置）。

JSON 返回与退出码：
  `pack import --json` 返回 { imported: [{ family, chip_names, yaml_path, svd_path?, flash_algorithms_count }], cache_dir }；
  `pack list --json` 返回 { cache_dir, families: [...] }。
  成功退出码 0；参数错退出码 1（INVALID_ARGUMENT）；找不到目标 TARGET_NOT_SUPPORTED / PDSC/FLM 解析失败 INVALID_FIRMWARE 退出码 2。

示例：
  embedpilot pack import GD32F30x_DFP-2.2.1.pack --target GD32F303VE --json
  embedpilot pack import ./packs/GD32F30x_DFP-2.2.1 --dir ./pack-cache/targets --json
  embedpilot pack list --json
"#;

const PACK_IMPORT_LONG: &str = r#"用途：
  从 `.pack`（ZIP 压缩包）或已解压 CMSIS-Pack 目录导入 Flash 算法到本地缓存。

参数约束：
  `<PACK>` 位置参数为 `.pack`/`.zip` 路径或包含 `.pdsc` + `Flash/*.FLM` 的目录。
  `--target <PART>` 可选精确芯片型号（如 `GD32F303VE`，区分 HD/CL/XD 密度）；不填导入 Pack 内所有支持的型号。
  `--dir <DIR>` 可选覆盖缓存根目录。转换结果强制经过 `Registry::add_target_family_from_yaml` 校验后原子写入缓存。

安全级别 / 目标状态：
  安全级别 L0（纯本地文件写入，不连接 daemon 或硬件，不影响目标运行状态）。

JSON 返回与退出码：
  成功退出码 0，返回 { imported, cache_dir }；参数错退出码 1；型号未匹配或 FLM/PDSC 解析失败退出码 2（不写半成品目录）。

示例：
  embedpilot pack import GD32F30x_DFP-2.2.1.pack --target GD32F303VE --json
"#;

const PACK_LIST_LONG: &str = r#"用途：
  列出本地缓存中已导入的 probe-rs target family、芯片型号列表、YAML 路径、SVD 缓存路径与来源 Pack 版本。

参数约束：
  `--dir <DIR>` 可选覆盖默认缓存根目录（优先级同 `pack import`）。

安全级别 / 目标状态：
  安全级别 L0（纯本地只读目录扫描，不连接 daemon 或硬件）。

JSON 返回与退出码：
  成功退出码 0，返回 { cache_dir, families }（无缓存时 families 为空数组）；参数错退出码 1。

示例：
  embedpilot pack list --json
"#;

#[derive(Args, Debug)]
pub struct PackArgs {
    #[command(subcommand)]
    pub command: PackCommand,
}

#[derive(Subcommand, Debug)]
pub enum PackCommand {
    /// 从 `.pack` 文件或已解压目录导入 Flash 算法到本地缓存
    #[command(about = "导入 CMSIS-Pack Flash 算法到本地缓存", long_about = PACK_IMPORT_LONG)]
    Import(PackImportArgs),

    /// 列出本地缓存中已导入的 family、芯片名与 YAML/SVD 路径
    #[command(about = "列出已导入的目标缓存", long_about = PACK_LIST_LONG)]
    List(PackListArgs),
}

#[derive(Args, Debug)]
pub struct PackImportArgs {
    /// `.pack` 文件路径或已解压 CMSIS-Pack 目录
    #[arg(value_name = "PACK")]
    pub pack: String,

    /// 只导入指定完整芯片型号（如 GD32F303VE；省略则导入 Pack 中全部支持的型号）
    #[arg(long, value_name = "PART")]
    pub target: Option<String>,

    /// 覆盖默认缓存根目录（默认优先级：--dir > EMBEDPILOT_TARGET_CACHE_DIR > OS 本地数据目录）
    #[arg(long, value_name = "DIR")]
    pub dir: Option<String>,
}

#[derive(Args, Debug)]
pub struct PackListArgs {
    /// 覆盖默认缓存根目录（默认优先级：--dir > EMBEDPILOT_TARGET_CACHE_DIR > OS 本地数据目录）
    #[arg(long, value_name = "DIR")]
    pub dir: Option<String>,
}

#[derive(Args, Debug)]
pub struct SkillInstallArgs {
    /// 目标客户端 skills 根目录（安装到 <DIR>/embedpilot/；省略时按 --help 优先级自动检测）
    #[arg(long, visible_alias = "dest", value_name = "DIR")]
    pub dir: Option<String>,
}

#[derive(Args, Debug)]
pub struct AuditArgs {
    #[command(subcommand)]
    pub command: AuditCommand,
}

#[derive(Subcommand, Debug)]
pub enum AuditCommand {
    /// 列出最近 N 条审计记录（默认 50，最大 1000，按时间正序返回）
    #[command(about = "列出最近 N 条审计记录（默认 50，最大 1000，按时间正序返回）", long_about = AUDIT_LIST_LONG)]
    List(AuditListArgs),
}

#[derive(Args, Debug)]
pub struct AuditListArgs {
    /// 按会话 ID 过滤（只返回该 session_id 的记录）
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,

    /// 返回最近记录条数（默认 50，范围 1..=1000，超过 1000 截断为 1000）
    #[arg(long, value_name = "N", default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=10_000))]
    pub limit: u64,

    /// 按安全等级过滤：L0 | L1 | L2 | L3 | L4（大小写不敏感）
    #[arg(long, value_name = "LEVEL")]
    pub safety_level: Option<String>,
}

fn parse_u64_auto(input: &str) -> Result<u64, String> {
    let cleaned = input.trim().replace('_', "");
    if cleaned.is_empty() {
        return Err("数值不能为空".to_owned());
    }
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        if hex.is_empty() {
            return Err(format!("无效的十六进制数值 `{input}`"));
        }
        u64::from_str_radix(hex, 16).map_err(|err| format!("无效的十六进制数值 `{input}`：{err}"))
    } else {
        cleaned.parse::<u64>().map_err(|err| {
            format!("无效的十进制数值 `{input}`：{err}（可使用 0x 前缀表示十六进制）")
        })
    }
}

fn parse_u32_auto(input: &str) -> Result<u32, String> {
    let value = parse_u64_auto(input)?;
    u32::try_from(value).map_err(|_| format!("数值 `{input}` 超出 32 位地址范围"))
}

fn parse_hex_bytes(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = input
        .trim()
        .strip_prefix("0x")
        .or_else(|| input.trim().strip_prefix("0X"))
        .unwrap_or_else(|| input.trim())
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '_')
        .collect();
    if cleaned.is_empty() {
        return Err("--data 不能为空，请提供十六进制字节串（如 deadbeef）".to_owned());
    }
    if cleaned.len() % 2 != 0 {
        return Err(format!(
            "--data 十六进制字节串长度必须为偶数（当前 {} 个字符）",
            cleaned.len()
        ));
    }
    if !cleaned.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Err("--data 仅允许十六进制字符 0-9a-fA-F".to_owned());
    }
    let mut bytes = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.as_bytes().chunks(2) {
        let pair_str = std::str::from_utf8(pair).map_err(|err| err.to_string())?;
        let byte = u8::from_str_radix(pair_str, 16).map_err(|err| err.to_string())?;
        bytes.push(byte);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn assert_help_fields(command: &clap::Command, path: &str) {
        let about = command
            .get_about()
            .map(|text| text.to_string())
            .unwrap_or_default();
        let long_about = command
            .get_long_about()
            .map(|text| text.to_string())
            .unwrap_or_default();
        assert!(!about.trim().is_empty(), "`{path}` missing about");
        assert!(!long_about.trim().is_empty(), "`{path}` missing long_about");
        assert!(
            long_about.contains("示例"),
            "`{path}` long_about must contain an example section"
        );
        assert!(
            long_about.contains("退出码"),
            "`{path}` long_about must document exit codes"
        );
        assert!(
            long_about.contains("安全级别"),
            "`{path}` long_about must document safety level"
        );
        for sub in command.get_subcommands() {
            let sub_path = format!("{path} {}", sub.get_name());
            assert_help_fields(sub, &sub_path);
        }
    }

    #[test]
    fn every_subcommand_has_about_and_long_about_with_examples() {
        let cmd = Cli::command();
        for sub in cmd.get_subcommands() {
            let path = format!("embedpilot {}", sub.get_name());
            assert_help_fields(sub, &path);
        }
    }

    #[test]
    fn top_level_help_mentions_global_args_and_exit_codes() {
        let cmd = Cli::command();
        let long_about = cmd.get_long_about().unwrap().to_string();
        for needle in [
            "--json",
            "--session",
            "EMBEDPILOT_SESSION",
            "--timeout",
            "--dry-run",
            "--events",
            "ndjson",
            "退出码",
            "BACKEND_UNIMPLEMENTED",
            "embedpilot doctor --backend fake --json",
        ] {
            assert!(long_about.contains(needle), "top help missing `{needle}`");
        }
    }

    #[test]
    fn numeric_and_hex_parsers_are_forgiving_but_strict() {
        assert_eq!(parse_u32_auto("0x08000000").unwrap(), 0x0800_0000);
        assert_eq!(parse_u32_auto("134217728").unwrap(), 134_217_728);
        assert_eq!(parse_u64_auto("0x1_000").unwrap(), 0x1000);
        assert!(parse_u32_auto("0x1_0000_0000").is_err());
        assert!(parse_u32_auto("not-a-number").is_err());

        assert_eq!(
            parse_hex_bytes("deadbeef").unwrap(),
            vec![0xDE, 0xAD, 0xBE, 0xEF]
        );
        assert_eq!(parse_hex_bytes("0x01 02_03").unwrap(), vec![1, 2, 3]);
        assert!(parse_hex_bytes("abc").is_err());
        assert!(parse_hex_bytes("zz").is_err());
        assert!(parse_hex_bytes("").is_err());
    }

    #[test]
    fn cli_parses_global_args_before_and_after_subcommand() {
        let cli = Cli::try_parse_from([
            "embedpilot",
            "doctor",
            "--backend",
            "jlink-gdb-server",
            "--probe-open",
            "--json",
        ])
        .unwrap();
        assert!(cli.global.json);
        assert_eq!(cli.global.backend, BackendArg::JLinkGdbServer);
        match cli.command {
            Commands::Doctor(args) => assert!(args.probe_open),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["embedpilot", "doctor", "--backend", "fake", "--json"]).unwrap();
        assert!(cli.global.json);
        assert_eq!(cli.global.backend, BackendArg::Fake);
        match cli.command {
            Commands::Doctor(args) => assert!(!args.probe_open),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "embedpilot",
            "--json",
            "--backend",
            "fake",
            "read-mem",
            "--address",
            "0x20000000",
            "--length",
            "16",
        ])
        .unwrap();
        assert!(cli.global.json);
        match cli.command {
            Commands::ReadMem(args) => {
                assert_eq!(args.address, 0x2000_0000);
                assert_eq!(args.length, 16);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn events_only_accepts_ndjson() {
        assert!(Cli::try_parse_from([
            "embedpilot",
            "doctor",
            "--backend",
            "fake",
            "--events",
            "ndjson"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "embedpilot",
            "doctor",
            "--backend",
            "fake",
            "--events",
            "jsonl"
        ])
        .is_err());
    }
}
