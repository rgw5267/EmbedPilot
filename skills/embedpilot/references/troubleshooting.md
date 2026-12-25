# EmbedPilot 实战陷阱速查（Troubleshooting）

以下每一条都来自实际台架调试经验。遇到异常先按症状对号入座，不要靠盲目重试“碰运气”。

## 1. RTT `NO_BLOCK_SKIP` 丢数据 / “RTT 没读到”不等于代码没执行

- **现象**：`rtt read` / `rtt stream` 返回的字节不连续、日志缺段，`overflow_suspected=true`，或长时间 `bytes_read=0`。
- **根因**：固件 SEGGER RTT 默认 Flags=0（`NO_BLOCK_SKIP`）时，环形缓冲满会**静默丢弃新写入**且目标不会阻塞等待主机；主机只能看到 `WrOff/RdOff` 边缘接近满缓冲或游标跳变，无法精确统计目标侧丢弃字节数。
- **判读字段**：`rtt_mode`（`NO_BLOCK_SKIP` / `NO_BLOCK_TRIM` / `BLOCK_IF_FIFO_FULL`）、`overflow_suspected`、`dropped_bytes_estimate`、`warnings`、`evidence.warnings`（Fake 或模拟丢包标记）。
- **对策**：
  - 不要把“没读到 RTT”直接等同于“代码没执行/任务没跑”。改用 `read-mem` 读运行计数器或 `sample` 采关键状态变量交叉验证。
  - 日志量大或高频中断打印时，优先切到 **UART 串口** `serial capture`，或在固件里增大 RTT `BUFFER_SIZE_UP` 缓冲并降低主机轮询间隔（`rtt stream --interval-ms 20`）。

## 2. SWO / ITM 无硬件接口（`swo_itm=false` / `UNSUPPORTED_CAPABILITY`）

- **现象**：请求 SWO 读取返回 `code="UNSUPPORTED_CAPABILITY"`（exit 2），提示 `swo_itm=false`。
- **根因**：当前 J-Link GDB Server 路径 `trace.swo_itm = false`（本机/接线无物理 SWO/ITM 通道）。OpenOCD 兜底也需探针、接线与目标时钟分频同时支持。
- **对策**：**不要在 J-Link GDB Server 路径反复尝试 SWO**。直接改用主机侧 RTT（`rtt read` / `rtt stream`）或物理串口（`serial capture --port COM6`）。用 `doctor --json` 的 `capabilities.trace.swo_itm` 先确认能力位图。

## 3. J-Link USB 假死、超时与 `RECOVERY_EXHAUSTED`

- **现象**：GDB Server 输出卡在 `Connecting to J-Link...`，或命令返回 `TIMEOUT`（exit 3）/ `GDB_SERVER_EXITED` / `GDB_RSP_ERROR`（连接断开类），随后返回 `RECOVERY_EXHAUSTED`（exit 2，`category="probe"`，`retryable=false`）。
- **daemon 已做的自动恢复**：第一次传输超时/断连时，daemon 内部已自动做过 **至多 1 次轻量状态探测 + 至多 1 次受控重连**；仍失败或紧接再故障就会冻结该会话为 `needs_manual_recovery=true`。冻结后后续目标命令**零后端 I/O 快速失败**，防止重试风暴打挂探针。
- **Agent 纪律（硬性）**：
  1. **绝不写 shell 循环重连或循环重烧**（如 `while true; do embedpilot connect ...; done`）。
  2. 先执行一次 `embedpilot disconnect --session <ID> --json`（坏会话清理永远放行，不被恢复锁卡死），检查供电/SWD 后可尝试**一次**新的 `connect`。
  3. 若新 `connect` 仍超时或报 `GDB_SERVER_EXITED`：明确告知用户**物理拔插 J-Link USB**、检查目标板供电与排线后再继续，停止自动重试。
- **Flash 失败不重烧**：`flash` / `erase` 失败后 daemon 绝不自动重放烧录；人工确认目标状态与范围后再决定是否重新执行。

## 4. USB 驱动冲突：`DRIVER_MISMATCH`（J-Link 官方驱动 vs WinUSB）

- **现象**：把处于 SEGGER 官方驱动下的 J-Link 传给 `--backend probe-rs`，返回 `code="DRIVER_MISMATCH"`（exit 2）。
- **对策**：J-Link 改用 `--backend jlink-gdb-server`（保留 SEGGER 官方驱动、免 WinUSB）；CMSIS-DAP 探针用 `--backend probe-rs`。
- **红线**：EmbedPilot 绝不自动跑 Zadig / `pnputil` 切驱动，Agent **也绝不要建议或自动执行 Zadig 切 WinUSB**（切了会让 SEGGER 官方工具全部失效）。

## 5. 串口串台与占用冲突：`SERIAL_PORT_BUSY`

- **现象**：`serial capture` 收不到目标日志或收到乱码；或者打开串口报 `SERIAL_PORT_BUSY`（exit 2，`retryable=true`）。
- **串台根因**：`COM3` 常是 J-Link 自带 VCOM（虚拟串口），而目标板独立 USB 转串口芯片（如 CH340）可能是 `COM6`。
  - 对策：先跑 `embedpilot serial list --json`，看 `name`、`usb_vid`、`usb_pid`、`product`、`manufacturer`（如 CH340 的 VID `0x1A86`）选对物理目标串口。
- **占用冲突根因**：同一规范化串口同一时刻只允许一个活动租约（前一个 `serial capture` 后台任务未结束，或别的会话还挂着）。
  - 对策：对持有串口的会话执行 `embedpilot serial stop --session <ID> --json` 或 `disconnect` 释放端口租约，不要并发抢同一 COM 口。端口租约在 capture 完成/取消、`serial stop` 或会话 `disconnect` 时释放。

## 6. `MIXED_STOP_STATE` / `STALE_STOP_ID`（停止代次不一致）

- **现象**：`state`、`diagnose`、`periph`、`symbol` 返回 `MIXED_STOP_STATE`（exit 2，`retryable=true`）或写后检查报 `STALE_STOP_ID`。
- **根因**：一次复合快照抓取中途目标被外部复位、跑飞、中断进入异常或别的会话操作导致 `stop_id` / 运行状态变化；EmbedPilot 拒绝拼装“跨代次的寄存器+栈+变量”。
- **对策**：执行 `embedpilot halt --session <ID> --json` 让目标稳定停机，再重新执行 `state` / `diagnose`（不要拿上一次旧 `stop_id` 的局部结果拼凑结论）。

## 7. 断点不命中、变量 `optimized_out` 与 `DWARF_LINE_INFO_MISSING`

- **先看 `break set` 返回的 `precheck` 结构**：
  - `precheck.elf_matches_target == false` 且 `precheck.warnings` 含 `ELF_FLASH_MISMATCH`：**代码改了但没重新烧录**，断点地址对应的 Flash 内容与 ELF 不一致。先 `embedpilot flash --file ... --confirm-flash --session <ID>` 重烧再设断点。
  - `precheck.in_code_section == false`：地址不在 ELF 已知代码段/函数符号区间（可能被 `--gc-sections` 回收、被 `-O2` 内联消除，或地址传错）。用 `symbol --elf build/app.elf --name <FUNC>` 查函数真实地址。
- **`-O2` 优化影响**：`-O2` 下函数内联、代码重排、局部变量优化掉是正常现象（硬件断点本身可以设，不阻断）。若需稳定单步、准确源码行与局部变量展开，用 `-O0 -g` 编译调试固件。
- **`DWARF_LINE_INFO_MISSING` warning**：ELF 缺 `.debug_line`（常见于纯 release 或未加 `-g` 构建）。断点仍可设，但行号回退到符号表最近符号+偏移；传带 `-g` 编译的 `--elf <FILE>` 获取完整源码映射。
- **超上限**：Cortex-M FPB 硬件比较器通常 6 个。报 `BREAKPOINT_LIMIT`（exit 2）时先 `break list` 再 `break clear --address <ADDR>` 清理不用的断点。

## 8. `--attach-only` 与普通 `connect` 的区别、异常退出后清理

- **普通 `connect`**：默认复位目标并停机在复位向量（适合从零开始调试新烧固件）。
- **`--attach-only`**：透传 `-noreset`（J-Link GDB Server）/ attach-only 模式，不擦 Flash、不自动复位目标，只附着并停机在**当前 PC**（适合保留现场、排查运行一段时间后才出现的偶发卡死）。
  - 注意：`--attach-only` 下若目标运行状态未变，`state` 可能显示 `run_state="running"`（执行 `halt` 后即可读全量寄存器）；若连接时目标已在异常态，结合 `diagnose` 看故障栈帧。
- **GDB Server 异常退出后的清理**：如果之前 daemon 或 GDB Server 异常退出，先执行 `disconnect --session <ID>` 确保旧句柄、子进程与租约释放，再重新 `connect`；若是自己用 `--pipe` 拉起的隔离 daemon，用完执行 `daemon stop --pipe <NAME>` 收尾。


## 9. probe-rs 缺 Flash 算法与 CH340 首字节杂波

- **probe-rs 烧录提示缺 Flash 算法**（`flash_algorithms` 为空或 `TARGET_NOT_SUPPORTED`）：先执行 `embedpilot pack import <GD32F30x DFP.pack> --target GD32F303VE --json` 把 DFP 中的 `.FLM` 自动转换为 probe-rs target YAML 缓存（纯本地操作，不碰硬件）；随后重新 `connect --backend probe-rs` 会自动查找缓存（若芯片在内置 registry 已有非空算法则优先内置）。也可显式设置 `EMBEDPILOT_PROBE_RS_TARGET_YAML`。
- **OpenOCD 烧录报 `FLASH_TARGET_CFG_REQUIRED`**：显式加 `--openocd-target-cfg <name.cfg>`（或设 `EMBEDPILOT_OPENOCD_TARGET_CFG`）。注意 `GD32F30x` 不等于 `GD32F3x0`，也不要默认与 `stm32f1x.cfg` 混用（Flash 控制器参数有风险），EmbedPilot 不会替你盲猜。
- **CH340 打开瞬间杂波**：`serial capture` 和 `serial write` 支持 `--ignore-first-ms <MS>`（默认 0），例如 `--ignore-first-ms 20` 丢弃前 20ms 字节，丢弃数量见 `ignored_prefix_bytes`，不计入 `bytes_read` 也不触发 `--until` 正则。
- **SWD 速度偏高连不上目标**：`connect` 支持 `--speed <khz>`；`jlink-gdb-server` 初始连接遇到目标侧连接失败/超时会按严格递减序列（如 4000 -> 1000 -> 400）降速重试，USB 假死不会盲目降速。


## 10. FreeRTOS 任务状态异常、栈水位低与 core dump 离线分析

- **运行中读 RTOS 链表被拒绝（`TARGET_RUNNING` exit 2）**：
  - `rtos tasks` 与 `core dump` 默认要求目标 halted 才能保证链表/栈不被调度器切换撕裂。运行中会返回 `TARGET_RUNNING`。
  - 排查思路：显式先执行 `embedpilot halt --session <ID> --json` 再读（此时为纯 L0），或加 `--halt` 由 daemon 一次性先 halt 获取新 `stop_id` 再读取（审计记为 L1）。
- **`rtos tasks` 返回 `detected=false` 或 `stack_size=null` / 水位异常**：
  - 确认 `--elf` 指向当前运行固件且未 strip（带 `.debug_info` 的 `-g` 固件），并在 connect 时传过 `--elf` 或命令上显式带 `--elf`。若 Flash 与 ELF 不一致，看 `elf_matches_target` 是否为 `false`，先用 `flash --confirm-flash` 重烧匹配固件。
  - `stack_size` 依赖 FreeRTOS `configRECORD_STACK_HIGH_ADDRESS=1` 生成的 TCB 字段 `pxEndOfStack`；若内核配置未开启该宏，解析器不会硬编码假设栈大小，`stack_size` 为 `null` 并仅用 `0xA5` 填充估算 `stack_free_bytes`。
  - `stack_high_watermark_method="a5_fill_scan_bottom_written"` 或 `stack_free_bytes=0` 说明栈底历史上被写过（不代表此刻 SP 贴着栈底，而是历史峰值曾把 `0xA5` 覆盖到栈底附近），需要结合 `core dump` 中栈区间字节或增大任务栈深度进一步确认。
- **HardFault 定位到任务但匹配方式不是 high confidence**：
  - 查看 `diagnosis.rtos.match_method`：`psp_in_task_stack`（EXC_RETURN bit2=1 且异常帧基址落在任务栈区间，high）最可靠；`exception_frame_sp_in_task_stack`（MSP 异常栈帧/PSP 线索命中任务栈，medium）常见于 ISR 内故障；`current_tcb_fallback`（low）仅表示当前调度器 `pxCurrentTCB`，不保证异常发生时就在该任务。
- **`core dump` 导出后怎么用**：
  - 生成 `<out>`（标准 ELF32 ARM `ET_CORE`）与 `<out>.json`（寄存器、`stop_id`、段列表与 FreeRTOS 任务栈摘要）。
  - 本机装有 `arm-none-eabi-gdb` 或 `gdb-multiarch` 时可离线打开：`<gdb> build/app.axf <out>`，再用 `info registers`、`x/64xw <stack_base>` 查看各任务栈。没有 GDB 时也可直接用 JSON manifest 中的 RTOS 栈地址 + `read-mem` 或 Python/ELF 工具检查 `.core` 内 `PT_LOAD` 字节。
  - 若 `core dump` 中途遇到目标被外部复位/运行导致 `MIXED_STOP_STATE`，本次不会写出损坏的混合 core，重新 `halt` 后再导出即可。

## 11. RTX5 / ThreadX / RT-Thread / Zephyr 任务感知与 RTT 扫描稳定性补充

- **`rtos tasks` 的 `--rtos` 与 `rtos_kind`**：
  - 默认 `--rtos auto` 按 FreeRTOS（`pxCurrentTCB` + `pxReadyTasksLists`）→ RTX5（`osRtxInfo` + DWARF）→ ThreadX（`_tx_thread_created_ptr`）→ RT-Thread（`_object_container`）→ Zephyr（`_kernel.threads`）顺序识别，命中后顶层返回 `rtos_kind`（`"freertos"` / `"rtx5"` / `"threadx"` / `"rtthread"` / `"zephyr"`）。
  - 显式指定 `--rtos freertos|rtx5|threadx|rtthread|zephyr` 但 ELF 没有对应符号或 DWARF 结构体时，返回 `detected=false, task_count=0`（exit 0）并在 `warnings` 说明原因；非 RTOS 固件同样返回 `detected=false`。
- **RT-Thread 优先级方向与栈水位**：
  - RT-Thread `priority` 是 `rt_uint8_t`（来自 `sched_thread_ctx.sched_thread_priv.current_priority`），**数值越小优先级越高**（如 0 最高）；provider 照实输出原始数值，不做大小颠倒。
  - 遍历 `_object_container` 中 `type == RT_Object_Class_Thread` 的对象信息链表，链表节点为 `rt_object.list`（`next`/`prev`），container-of 通过 DWARF 计算 `tcb = node - offset(parent) - offset(list)`，防环上限 1024；当前线程取静态 `_cpu.current_thread`。
  - 栈水位来自 `src/thread.c` `_thread_init` 固定填充的 `'#'`（`0x23`）字节，扫描方法名为 `0x23_fill_scan`，代表历史低水位。`stat & RT_THREAD_STAT_MASK(0x07)` 映射 0=init、1=close、2=ready、3=running、4..7=suspend（`state_raw` 保留原始 `stat`）。
- **Zephyr `detected=false` 或 `stack_free_bytes=null`**：
  - Zephyr `_kernel.threads` 链表受 `CONFIG_THREAD_MONITOR` 宏保护。若固件未开 `CONFIG_THREAD_MONITOR=y`，DWARF `struct z_kernel` 中没有 `threads` 成员，provider 返回 `detected=false` 并在 `warnings` 明确提示开启 `CONFIG_THREAD_MONITOR=y`，绝不伪造空任务表。开启后沿 `k_thread.next_thread` 单链遍历。
  - 名称取 `k_thread.name`（同时支持内联 `char[N]` 与 `char *` 两种 DWARF 类型，建议 `CONFIG_THREAD_NAME=y`、`CONFIG_THREAD_MAX_NAME_LEN=32`）；栈区间取 `stack_info.start`/`stack_info.size`（需 `CONFIG_THREAD_STACK_INFO=y`），当前线程参考 `_kernel.cpus[0].current`。
  - 优先级取 `base.prio`（有符号 `int8`，**数值越小优先级越高**，负数协作优先级以原始字节值输出并在 warning 说明）。`state` 按 `base.thread_state` 位掩码映射（DEAD→terminated、SUSPENDED→suspended、PENDING→blocked、SLEEPING→sleeping、QUEUED→ready 等），当前 TCB 标 `running`，`state_raw` 保留原始位掩码。
  - 仅当内核开启 `CONFIG_INIT_STACKS=y`（且 `CONFIG_THREAD_STACK_INFO=y`，编译出 `z_impl_k_thread_stack_space_get`）时按 `0xAA` 填充扫描 `stack_free_bytes`（`aa_fill_scan`，与 `k_thread_stack_space_get` 一致），否则返回 `null` 并附 `stack_free_note`。
  - Zephyr 故障处理默认在 `arch_system_halt` 死循环中停住（不自动复位需 `CONFIG_REBOOT=n`）；HardFault/UsageFault 在 PSP 上会保留硬件异常帧，`diagnose` 通过校验 Thumb xPSR 定位真实硬件帧并做 `psp_in_task_stack` 匹配。
  - Zephyr 已知现象（`CFSR=0` 与 `UNCLASSIFIED_FAULT`）：Zephyr 自己的 fault handler 在打印完原因后会执行 `SCB->CFSR |= SCB_CFSR_USGFAULTSR_Msk;`（Cortex-M 的 CFSR 是写 1 清零寄存器，`|=` 实际把这些故障状态位清掉了，见 Zephyr `arch/arm/core/cortex_m/fault.c`）。因此事后 `diagnose` 可能看到 `CFSR=0`、首选假设为 `UNCLASSIFIED_FAULT`（low），但仍会从 ICSR 正确判定 `active_fault=true`（summary 标注 UsageFault / HardFault 与异常号），并通过 `psp_handler_scan` 找到 PSP 上的硬件压栈帧把 `fault_location.stacked_pc` 精确定位到出错源码行、同时高置信给出 `fault_task`。解释结果时优先参考 `summary` 中的活动异常类型、`fault_location` 行号和 `rtos.fault_task`，不要把 `UNCLASSIFIED_FAULT(low)` 误读为“没有崩溃”。
  - 例程串口行结束符：本仓库部分测试固件（如 Zephyr 例程）按 `
` 分帧，发送命令若用仅 `
` 未响应，改用 `serial write --data "PING
"` 或 `--hex` 带 `0d0a`。
- **RTX5 栈水位为空（`stack_free_bytes=null`）**：
  - RTX5 只有编译配置 `OS_STACK_WATERMARK=1`（对应运行时 `osRtxConfig.flags & osRtxConfigStackWatermark`）时才把栈填为 `0xCCCCCCCC`。未开启时 provider 返回 `method="cc_fill_disabled"` 与 `stack_free_bytes=null`，不伪造水位。
  - 开启时扫描会跳过 `stack_mem[0]` 的 `0xE25A2EA5` 魔术字；若栈底魔术字被覆盖会附带 warning（`cc_fill_scan_no_magic*`），提示历史峰值已触达栈底或发生栈溢出。
- **ThreadX `stack_free_bytes` 恒为 `null`**：
  - ThreadX `tx_thread_create` 支持 `TX_DISABLE_STACK_FILLING` 关闭填充、或在 `TX_ENABLE_STACK_CHECKING` + `TX_ENABLE_RANDOM_NUMBER_STACK_FILLING` 下用随机字节填充，不存在跨配置恒定的默认水位字节。因此 provider 诚实返回 `stack_free_bytes=null`、`stack_high_watermark_method="unavailable_threadx_no_default_fill"`，并在 `stack_free_note` / `warnings` 说明。
  - `stack_used_current_estimate_bytes`（= `stack_top - stack_pointer`）只反映当前被保存 SP 到栈顶的瞬时差值，不代表历史峰值；`tx_thread_stack_end` 在源码里是闭区间末字节（`start + size - 1`），provider 已按 `stack_base + stack_size` 换算为半开区间上界。
- **J-Link GDB Server 运行态 RTT 自动扫描报 `E01` 或卡死**：
  - 运行态自动扫描 RTT 控制块需要读取 RAM（可能触发 2048B 块读），在部分连接状态下 J-Link GDB Server 运行态块读可能返回 `E01` 或超时。
  - 规避方法：先离线执行 `embedpilot symbol --elf <固件.axf> --name g_rtt_cb --json` 查到 RTT 控制块地址（本仓库自备例程导出符号名为 `g_rtt_cb`，SEGGER 原版固件可能为 `_SEGGER_RTT`），然后 `rtt read` / `rtt stream` / `rtt write` 显式带上 `--cb-address 0x<地址>` 跳过 RAM 扫描（实测刚在 `rtt write` 验证有效）。
