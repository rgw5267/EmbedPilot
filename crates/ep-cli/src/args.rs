//! Clap command definitions and Agent-oriented help texts for `embedpilot`.
//!
//! Every subcommand documents its purpose, argument constraints, safety level /
//! target-state impact, JSON return and exit-code conventions, plus at least one
//! example so an Agent that has never seen the codebase can learn from `--help`.

use clap::{Args, Parser, Subcommand, ValueEnum};

use ep_core::BackendKind;

const TOP_LONG_ABOUT: &str = r#"EmbedPilot — 面向 AI Agent 的嵌入式固件调试 CLI（P0 / M0 工程骨架）。

架构与当前里程碑：
  所有命令都通过 ep-daemon 门面执行；M0 仅内置内存态 FakeBackend（模拟 GD32F303VE：
  Cortex-M4、512KB Flash @0x08000000、64KB SRAM @0x20000000），不访问真实探针。
  probe-rs / OpenOCD 真实后端将在 M1 接入；MCP 在 P1 提供。M0 的 daemon 是单进程
  内存态：--backend fake 下未指定 --session 时自动创建临时会话，状态不跨 CLI 调用持久化。

全局参数（可放在子命令前或后）：
  --json                  stdout 只输出机器可读 JSON；错误同样是合法 JSON（人类日志走 stderr）。
  --session <ID>          显式会话句柄；也可用环境变量 EMBEDPILOT_SESSION。
  --timeout <SECONDS>     命令超时秒数，默认 30；设为 0 表示零时间预算（立即模拟超时，退出码 3）。
  --dry-run               写操作预演：返回计划动作与安全分类，不访问或修改目标（对只读命令无效果）。
  --backend <BACKEND>     auto | fake | probe-rs | openocd；默认 auto（M0 下仅 fake 可用）。
  --events <FORMAT>       预留长操作事件流，目前仅接受 ndjson（flash/rtt/serial/sample；M0 仅校验取值）。

退出码约定（固定）：
  0  成功
  1  用法/参数错误（含未知命令、缺失必填参数、非法数值）
  2  探针或目标错误（含未实现后端的 BACKEND_UNIMPLEMENTED、内存越界、目标运行中）
  3  超时（TIMEOUT）
  4  被安全策略拒绝或需要确认（SAFETY_DENIED / CONFIRMATION_REQUIRED）

安全分级：L0 只读；L1 执行状态改变；L2 运行时状态写入（需确认）；L3 持久破坏性（默认拒绝）；
L4 宿主逃逸（默认拒绝）。完整限位与确认令牌在 M4 接入；M0 默认拒绝 L2+ 实际写入。

输出约定：--json 下成功结果为单个 JSON 对象；错误为
  {"code","category","message","retryable","next_action","requires_confirmation"}。
  证据包（Evidence）携带 evidence_id/session_id/probe_serial/target_part/stop_id/timestamp/
  source/confidence/warnings/data；大结果（>256 字节的 read-mem）写入产物文件并以
  {"summary","file","artifact_id"} 引用返回，不把大段内存 dump 塞进默认 JSON。

示例：
  embedpilot doctor --backend fake --json
  embedpilot halt --backend fake --json
  embedpilot write-mem --address 0x20000000 --data deadbeef --backend fake --dry-run --json
  embedpilot read-mem --address 0x08000000 --length 16 --backend fake --json
"#;

const DOCTOR_LONG: &str = r#"用途：
  一键只读自检：查询后端身份、能力位图、目标内存映射与探针租约状态，并生成 Evidence 元数据。

参数约束：
  无命令专属参数；使用全局 --backend/--session/--timeout/--json。--timeout 0 返回超时（exit 3）。

安全级别 / 目标状态：
  L0（只读），不修改目标或 Fake 内存；doctor 不占用探针租约。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, backend, capabilities, target, checks, evidence }。
  backend 未实现（auto/probe-rs/openocd）返回 BACKEND_UNIMPLEMENTED，exit 2。
  M0 必须使用 --backend fake 才能成功。

示例：
  embedpilot doctor --backend fake --json
  embedpilot doctor --backend fake
"#;

const CONNECT_LONG: &str = r#"用途：
  建立调试会话：打开后端、获取单拥有者探针租约，并将目标停机在复位向量（Fake 下 stop_id=1、PC=0x08000400）。

参数约束：
  --session <ID> 可指定会话 ID（省略则生成）；同一 daemon 内同一探针被其他会话持有时返回
  PROBE_BUSY（exit 2）。--dry-run 只返回计划动作（L1）与安全分类，不打开会话。

安全级别 / 目标状态：
  L1（改变执行状态/会话生命周期）；默认放行（审计日志在 M4 落地）；连接后目标进入 halted。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, backend, capabilities, target, probe_serial,
  lease, evidence }。未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot connect --backend fake --session sess-demo --json
  embedpilot connect --backend fake --dry-run --json
"#;

const DISCONNECT_LONG: &str = r#"用途：
  关闭会话、断开后端并释放探针租约。

参数约束：
  --session <ID> 指定会话（或 EMBEDPILOT_SESSION）；M0 --backend fake 下不存在该会话时会先建立
  临时会话再断开，保证单次调用幂等成功。

安全级别 / 目标状态：
  L1（会话生命周期/执行状态）；默认放行；释放租约后目标不再由本会话控制。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, disconnected, evidence }。
  未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot disconnect --backend fake --session sess-demo --json
  embedpilot disconnect --backend fake --dry-run --json
"#;

const FLASH_LONG: &str = r#"用途：
  将固件文件烧录到目标 Flash（M1 实现 probe-rs/OpenOCD 烧录；M0 仅提供计划与安全门骨架）。

参数约束：
  --file <FILE> 必填，固件路径（.bin/.elf/.hex）；--address <ADDR> 可选，默认 0x08000000。
  --dry-run 预览动作与安全分类；--events ndjson 预留。

安全级别 / 目标状态：
  L3（持久破坏性，修改 Flash）：默认拒绝（exit 4，SAFETY_DENIED）；需 M4 限位文件显式开启 +
  确认令牌。--dry-run 返回计划与 L3 判定（exit 0），不读取或修改目标。

JSON 返回与退出码：
  安全拒绝 exit 4；未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3；参数错误 exit 1。
  --dry-run 成功 exit 0，返回 { dry_run, command, action, safety, target, session_id, note }。

示例：
  embedpilot flash --backend fake --file build/app.bin --dry-run --json
  embedpilot flash --backend fake --file build/app.bin --json   # exit 4（L3 默认拒绝）
"#;

const ERASE_LONG: &str = r#"用途：
  擦除目标 Flash（M1 实现）：支持全片擦除或指定地址范围擦除。

参数约束：
  --all 全片擦除；或同时提供 --address <ADDR> 与 --length <BYTES>。两者不可混用；都不提供为用法错（exit 1）。

安全级别 / 目标状态：
  L3（持久破坏性）：默认拒绝（exit 4，SAFETY_DENIED）；需 M4 限位配置与确认令牌。
  --dry-run 返回计划动作（chip_erase / flash_erase）与 L3 判定（exit 0），不触碰目标。

JSON 返回与退出码：
  安全拒绝 exit 4；用法错 exit 1；--dry-run 成功 exit 0。

示例：
  embedpilot erase --backend fake --all --dry-run --json
  embedpilot erase --backend fake --address 0x08000000 --length 0x10000 --dry-run --json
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
  读取当前目标状态与同一 stop_id 下的现场摘要：运行状态、stop_reason、核心寄存器、故障寄存器、
  异常栈帧与断点列表，并生成 Evidence。

参数约束：
  无命令专属参数；目标 running 时 registers/fault_registers 为 null（避免跨代次拼接现场）。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, state, stop_reason, registers, fault_registers,
  exception_frame, breakpoints, evidence }。未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot state --backend fake --session sess-demo --json
  embedpilot state --backend fake --json
"#;

const DIAGNOSE_LONG: &str = r#"用途：
  抓取 Cortex-M 故障现场：故障寄存器（CFSR/HFSR/DFSR/MMFAR/BFAR/AFSR）、异常栈帧与 PC，
  并以 Evidence 返回。M0 仅返回原始证据；逐位解码、PC→源码行与最多 3 条排序假设在 M2 提供。

参数约束：
  目标必须 halted（running 返回 TARGET_RUNNING，exit 2；先执行 halt）。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id；若抓取期间 stop_id 变化返回 STALE_STOP_ID（exit 2）。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, state, stop_reason, fault_detected,
  fault_registers, exception_frame, pc, note, evidence }。
  未实现后端 BACKEND_UNIMPLEMENTED exit 2；超时 exit 3。

示例：
  embedpilot diagnose --backend fake --session sess-demo --json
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
  向目标内存写入数据（SRAM 属 L2 运行时状态写入；落在 Flash 区间属 L3 持久破坏性）。

参数约束：
  --address <ADDR> 必填；--data <HEX> 必填，十六进制字节串（如 deadbeef，可带 0x 前缀，需偶数长度）。
  --dry-run 返回计划动作与安全分类（exit 0），不访问或修改 Fake 状态。

安全级别 / 目标状态：
  SRAM 写入为 L2：需要确认令牌（M4 提供），M0 默认返回 CONFIRMATION_REQUIRED（exit 4，
  requires_confirmation=true），不执行写入。Flash 区间为 L3：默认拒绝（SAFETY_DENIED，exit 4）。
  安全拦截在 daemon 入口先于后端执行。

JSON 返回与退出码：
  默认拒绝/需确认 exit 4；--dry-run 成功 exit 0，返回 { dry_run, command, action, safety, target,
  session_id, note }。参数错误 exit 1；超时 exit 3。

示例：
  embedpilot write-mem --backend fake --address 0x20000000 --data deadbeef --dry-run --json
  embedpilot write-mem --backend fake --address 0x20000000 --data deadbeef --json   # exit 4
"#;

const SVD_LONG: &str = r#"用途：
  CMSIS-SVD 离线查询入口：svd list 列出外设/寄存器，svd get 查询单个外设或寄存器。
  纯离线能力不触碰目标（在 M2 提供）。

参数约束：
  使用子命令 list（可选 --file <SVD>）或 get（--peripheral 必填，--register 可选）。

安全级别 / 目标状态：
  L0（只读/离线），不修改目标。

JSON 返回与退出码：
  M0 占位：返回 BACKEND_UNIMPLEMENTED（exit 2，next_action 指向 M2）。

示例：
  embedpilot svd list --json
  embedpilot svd get --peripheral GPIOA --register CTL --json
"#;

const SVD_LIST_LONG: &str = r#"用途：
  列出 SVD 中的外设与寄存器（M2 实现）。

参数约束：
  --file <FILE> 可选，指定 .svd 文件；省略时使用 CMSIS-Pack 解析结果。

安全级别 / 目标状态：
  L0（只读/离线），不触碰目标。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M2 成功 exit 0 返回外设/寄存器清单。

示例：
  embedpilot svd list --file GD32F30x.svd --json
"#;

const SVD_GET_LONG: &str = r#"用途：
  查询单个外设或寄存器的地址、位域与访问属性（M2 实现）。

参数约束：
  --peripheral <NAME> 必填；--register <NAME> 可选。

安全级别 / 目标状态：
  L0（只读/离线），不触碰目标。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M2 成功 exit 0。

示例：
  embedpilot svd get --peripheral USART0 --register STAT0 --json
"#;

const PERIPH_LONG: &str = r#"用途：
  按 SVD 位域读取并解码外设寄存器（M2 实现，实时读取目标）。

参数约束：
  --peripheral <NAME> 必填；--register <NAME> 可选（省略时读取外设摘要/全部寄存器）。

安全级别 / 目标状态：
  L0（只读），不改变目标状态或 stop_id。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M2 成功 exit 0 返回解码后的字段与 Evidence。

示例：
  embedpilot periph --backend fake --peripheral GPIOA --register OCTL --json
"#;

const RTT_LONG: &str = r#"用途：
  主机侧 RTT 日志读取入口：rtt read 做一次性快照落盘，rtt stream 持续输出 NDJSON 事件到文件（M3 实现）。

参数约束：
  使用子命令 read（--channel 默认 0，--max-bytes 默认 4096）或 stream（--channel、--duration）。

安全级别 / 目标状态：
  L0（只读内存中的 SEGGER_RTT 控制块），不改变目标状态。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M3 成功 exit 0，大日志落盘只回摘要+文件引用。

示例：
  embedpilot rtt read --backend fake --channel 0 --json
  embedpilot rtt stream --backend fake --channel 0 --duration 5 --events ndjson
"#;

const RTT_READ_LONG: &str = r#"用途：
  一次性读取指定 RTT 通道并落盘，返回摘要、丢数据告警与文件引用（M3 实现）。

参数约束：
  --channel <N> 默认 0；--max-bytes <BYTES> 默认 4096（超出部分继续落盘并统计丢数据）。

安全级别 / 目标状态：
  L0（只读），不改变目标状态。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2。

示例：
  embedpilot rtt read --backend fake --channel 0 --max-bytes 4096 --json
"#;

const RTT_STREAM_LONG: &str = r#"用途：
  持续采集 RTT 通道并输出 NDJSON 事件/落盘（M3 实现）。

参数约束：
  --channel <N> 默认 0；--duration <SECONDS> 默认 10；可配合 --events ndjson。

安全级别 / 目标状态：
  L0（只读），不改变目标状态。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2。

示例：
  embedpilot rtt stream --backend fake --channel 0 --duration 5 --events ndjson
"#;

const SERIAL_LONG: &str = r#"用途：
  UART/串口日志入口：serial list 列出串口，serial capture 一次性采集并落盘（M3 实现）。

参数约束：
  使用子命令 list 或 capture（--port 必填，--baud 默认 115200，--duration 默认 5 秒，--until 可选正则）。

安全级别 / 目标状态：
  L0（只读宿主串口，不触碰目标）。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2。

示例：
  embedpilot serial list --json
  embedpilot serial capture --port COM3 --baud 115200 --duration 5 --json
"#;

const SERIAL_LIST_LONG: &str = r#"用途：
  列出可用串口（M3 实现）。

参数约束：
  无命令专属参数。

安全级别 / 目标状态：
  L0（只读宿主串口列表）。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2。

示例：
  embedpilot serial list --json
"#;

const SERIAL_CAPTURE_LONG: &str = r#"用途：
  采集串口输出，直至 --until 正则命中或 --duration 超时；全文落盘，只回首尾摘要与文件引用（M3 实现）。

参数约束：
  --port <PORT> 必填；--baud <BAUD> 默认 115200；--duration <SECONDS> 默认 5；--until <REGEX> 可选。
  串口为单拥有者资源，冲突时返回结构化错误。

安全级别 / 目标状态：
  L0（只读宿主串口，不触碰目标）。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M3 成功 exit 0，超时返回已知摘要与文件引用。

示例：
  embedpilot serial capture --port COM3 --baud 115200 --duration 5 --json
"#;

const SAMPLE_LONG: &str = r#"用途：
  后台定时采样 ELF 变量（无需固件打印），原始序列写 CSV/二进制文件，只返回统计摘要与文件路径（M3 实现）。

参数约束：
  --symbols <NAME,...> 必填（逗号分隔）；--duration <SECONDS> 默认 5；--period-ms <MS> 默认 100；
  --elf <FILE> 可选符号文件。采样默认在 daemon 后台执行，不经 LLM 往返。

安全级别 / 目标状态：
  L0（只读目标内存），不改变目标状态。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M3 成功 exit 0，返回摘要+CSV 文件引用。

示例：
  embedpilot sample --backend fake --symbols g_tick,g_fault_cnt --duration 5 --elf build/app.elf --json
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
  在指定地址设置硬件断点（L1，默认放行）。

参数约束：
  --address <ADDR> 必填；地址须在 Flash/SRAM 内，Thumb 位会被清除；最多 6 个断点，重复设置幂等。

安全级别 / 目标状态：
  L1（执行状态改变），不改变 stop_id 与内存。

JSON 返回与退出码：
  成功 exit 0；--json 返回 { session_id, stop_id, breakpoint:{address,index}, breakpoints, evidence }。
  地址越界/达上限 exit 2；--dry-run 返回计划与安全分类（exit 0）。

示例：
  embedpilot break set --backend fake --address 0x08000410 --json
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
  EmbedPilot Skill（SOP 层）管理入口：skill install 将 SKILL.md 与 references 安装到指定或检测到的
  客户端 skills 目录（M4 实现；M0 仅占位）。

参数约束：
  使用子命令 install（--dir <DIR> 可选）。

安全级别 / 目标状态：
  宿主文件写入（非目标操作），不触碰目标或探针。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2（next_action 指向 M4）。

示例：
  embedpilot skill install --dir ./.claude/skills/embedpilot --json
"#;

const SKILL_INSTALL_LONG: &str = r#"用途：
  安装 EmbedPilot Skill 文件（SKILL.md + references）到客户端 skills 目录（M4 实现）。

参数约束：
  --dir <DIR> 可选；省略时自动检测常见客户端 skills 目录，检测不到则要求显式 --dir。

安全级别 / 目标状态：
  宿主文件写入（非目标操作），不触碰目标或探针；M0 返回占位错误。

JSON 返回与退出码：
  M0 占位：BACKEND_UNIMPLEMENTED exit 2；M4 成功 exit 0 返回安装路径清单。

示例：
  embedpilot skill install --dir ./skills/embedpilot --json
"#;

/// Top-level CLI arguments.
#[derive(Parser, Debug)]
#[command(
    name = "embedpilot",
    version,
    about = "EmbedPilot：面向 AI Agent 的嵌入式调试 CLI（P0 / M0 骨架）",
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

    /// 后端选择：auto | fake | probe-rs | openocd（M0 仅 fake 可用）
    #[arg(long, global = true, value_enum, default_value_t = BackendArg::Auto, value_name = "BACKEND")]
    pub backend: BackendArg,

    /// 预留长操作事件流格式，目前仅接受 ndjson
    #[arg(long, global = true, value_name = "FORMAT", value_parser = ["ndjson"])]
    pub events: Option<String>,
}

/// Backend selection accepted on the CLI.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendArg {
    /// M1+ real probe auto-detection (M0: BACKEND_UNIMPLEMENTED)
    Auto,
    /// In-memory FakeBackend simulating GD32F303VE (M0 usable backend)
    Fake,
    /// probe-rs real hardware backend (M1, not implemented in M0)
    #[value(name = "probe-rs")]
    ProbeRs,
    /// OpenOCD fallback backend (M1, not implemented in M0)
    #[value(name = "openocd")]
    OpenOcd,
}

impl From<BackendArg> for BackendKind {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Auto => BackendKind::Auto,
            BackendArg::Fake => BackendKind::Fake,
            BackendArg::ProbeRs => BackendKind::ProbeRs,
            BackendArg::OpenOcd => BackendKind::OpenOcd,
        }
    }
}

/// EmbedPilot P0 command surface (M0 skeleton).
#[derive(Subcommand, Debug)]
pub enum Commands {
    /// 一键只读自检：后端信息、能力位图、目标参数与 Evidence（L0）
    #[command(about = "一键只读自检：后端信息、能力位图、目标参数与 Evidence（L0）", long_about = DOCTOR_LONG)]
    Doctor,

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

    /// 抓取 HardFault 现场证据（L0；M0 返回原始寄存器与异常帧）
    #[command(about = "抓取 HardFault 现场证据（L0；M0 返回原始寄存器与异常帧）", long_about = DIAGNOSE_LONG)]
    Diagnose,

    /// 读取目标内存（L0；大结果落盘为 artifact 引用）
    #[command(name = "read-mem", about = "读取目标内存（L0；大结果落盘为 artifact 引用）", long_about = READ_MEM_LONG)]
    ReadMem(ReadMemArgs),

    /// 写入目标内存（SRAM 为 L2 需确认，Flash 为 L3 默认拒绝；--dry-run 可预览）
    #[command(name = "write-mem", about = "写入目标内存（SRAM 为 L2 需确认，Flash 为 L3 默认拒绝；--dry-run 可预览）", long_about = WRITE_MEM_LONG)]
    WriteMem(WriteMemArgs),

    /// CMSIS-SVD 离线查询（L0；M2 实现）
    #[command(about = "CMSIS-SVD 离线查询（L0；M2 实现）", long_about = SVD_LONG)]
    Svd(SvdArgs),

    /// 按 SVD 读取并解码外设寄存器（L0；M2 实现）
    #[command(about = "按 SVD 读取并解码外设寄存器（L0；M2 实现）", long_about = PERIPH_LONG)]
    Periph(PeriphArgs),

    /// 主机侧 RTT 日志读取与流式采集（L0；M3 实现）
    #[command(about = "主机侧 RTT 日志读取与流式采集（L0；M3 实现）", long_about = RTT_LONG)]
    Rtt(RttArgs),

    /// UART/串口列表与采集（L0；M3 实现）
    #[command(about = "UART/串口列表与采集（L0；M3 实现）", long_about = SERIAL_LONG)]
    Serial(SerialArgs),

    /// 后台定时采样 ELF 变量并落盘 CSV（L0；M3 实现）
    #[command(about = "后台定时采样 ELF 变量并落盘 CSV（L0；M3 实现）", long_about = SAMPLE_LONG)]
    Sample(SampleArgs),

    /// 管理硬件断点：set / clear / list（L1/L0）
    #[command(about = "管理硬件断点：set / clear / list（L1/L0）", long_about = BREAK_LONG)]
    Break(BreakArgs),

    /// EmbedPilot Skill 安装（M4 实现）
    #[command(about = "EmbedPilot Skill 安装（M4 实现）", long_about = SKILL_LONG)]
    Skill(SkillArgs),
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
pub struct PeriphArgs {
    /// 外设名称（来自 SVD）
    #[arg(long, value_name = "NAME")]
    pub peripheral: String,

    /// 可选寄存器名称
    #[arg(long, value_name = "NAME")]
    pub register: Option<String>,
}

#[derive(Args, Debug)]
pub struct SampleArgs {
    /// 要采样的变量符号列表（逗号分隔）
    #[arg(long, value_name = "SYMBOLS", value_delimiter = ',', required = true)]
    pub symbols: Vec<String>,

    /// 采样时长（秒）
    #[arg(long, value_name = "SECONDS", default_value_t = 5)]
    pub duration: u64,

    /// 轮询周期（毫秒）
    #[arg(long, value_name = "MS", default_value_t = 100)]
    pub period_ms: u64,

    /// ELF 符号文件路径（可选）
    #[arg(long, value_name = "FILE")]
    pub elf: Option<String>,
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
    /// SVD 文件路径（省略时使用 CMSIS-Pack 解析结果）
    #[arg(long, value_name = "FILE")]
    pub file: Option<String>,
}

#[derive(Args, Debug)]
pub struct SvdGetArgs {
    /// 外设名称
    #[arg(long, value_name = "NAME")]
    pub peripheral: String,

    /// 可选寄存器名称
    #[arg(long, value_name = "NAME")]
    pub register: Option<String>,
}

#[derive(Args, Debug)]
pub struct RttArgs {
    #[command(subcommand)]
    pub command: RttCommand,
}

#[derive(Subcommand, Debug)]
pub enum RttCommand {
    /// 一次性读取 RTT 通道并落盘（M3 实现）
    #[command(about = "一次性读取 RTT 通道并落盘（M3 实现）", long_about = RTT_READ_LONG)]
    Read(RttReadArgs),

    /// 持续流式采集 RTT 通道（M3 实现）
    #[command(about = "持续流式采集 RTT 通道（M3 实现）", long_about = RTT_STREAM_LONG)]
    Stream(RttStreamArgs),
}

#[derive(Args, Debug)]
pub struct RttReadArgs {
    /// RTT 通道号（默认 0）
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub channel: u16,

    /// 单次最多读取字节数
    #[arg(long, value_name = "BYTES", default_value_t = 4096)]
    pub max_bytes: u32,
}

#[derive(Args, Debug)]
pub struct RttStreamArgs {
    /// RTT 通道号（默认 0）
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub channel: u16,

    /// 采集时长（秒）
    #[arg(long, value_name = "SECONDS", default_value_t = 10)]
    pub duration: u64,
}

#[derive(Args, Debug)]
pub struct SerialArgs {
    #[command(subcommand)]
    pub command: SerialCommand,
}

#[derive(Subcommand, Debug)]
pub enum SerialCommand {
    /// 列出可用串口（M3 实现）
    #[command(about = "列出可用串口（M3 实现）", long_about = SERIAL_LIST_LONG)]
    List,

    /// 采集串口输出并落盘（M3 实现）
    #[command(about = "采集串口输出并落盘（M3 实现）", long_about = SERIAL_CAPTURE_LONG)]
    Capture(SerialCaptureArgs),
}

#[derive(Args, Debug)]
pub struct SerialCaptureArgs {
    /// 串口名（如 COM3 / /dev/ttyUSB0）
    #[arg(long, value_name = "PORT")]
    pub port: String,

    /// 波特率
    #[arg(long, value_name = "BAUD", default_value_t = 115200)]
    pub baud: u32,

    /// 采集时长（秒）
    #[arg(long, value_name = "SECONDS", default_value_t = 5)]
    pub duration: u64,

    /// 停止采集的正则表达式（可选）
    #[arg(long, value_name = "REGEX")]
    pub until: Option<String>,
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

#[derive(Args, Debug)]
pub struct SkillInstallArgs {
    /// 目标 skills 目录（省略时自动检测）
    #[arg(long, value_name = "DIR")]
    pub dir: Option<String>,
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
        let cli =
            Cli::try_parse_from(["embedpilot", "doctor", "--backend", "fake", "--json"]).unwrap();
        assert!(cli.global.json);
        assert_eq!(cli.global.backend, BackendArg::Fake);
        assert!(matches!(cli.command, Commands::Doctor));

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
