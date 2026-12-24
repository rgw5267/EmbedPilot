# M1 开发报告与真机 HIL 清单

- 分支：`rgw/m1-probes`
- 日期：2026-12-23
- 范围：P0 / M1（本地常驻 daemon + 共享 GDB RSP 底座 + 双后端最小闭环）
- 基线：`c81b7ae`（M0 骨架 + M1 双后端策略文档）

## 1. 提交记录（仅本地提交，未 push / 未建 PR / 未合并）

| 顺序 | Commit SHA | 提交信息 |
|---|---|---|
| 1 | `8e694288c928ca6fdd3e7a6dbb8a21bf0d8fbb0b` | `feat(core): add jlink-gdb-server backend kind and M1 error codes` |
| 2 | `3ee25ccc098a2083bd2a74c57ba2f79b480ee5fd` | `feat(probe): shared GDB RSP, supervised GDB server and J-Link/probe-rs/OpenOCD backends` |
| 3 | `9a440ecf2ab5c6d1eda6fea6cf9afd2d48cced20` | `feat(daemon): resident IPC daemon with persistent sessions, leases, environment doctor and M1 confirm policy` |
| 4 | `172e49512dadc119efcd1ebecddf8d93c2dc5b5c` | `feat(cli): daemon IPC auto-start, daemon subcommands, M1 flags/help and cross-process tests` |
| 5 | 本报告所在 `docs:` 提交 | `docs: add M1 README, development report and HIL checklist` |

## 2. 交付摘要

### 2.1 常驻 daemon 与本地 IPC
- Windows 命名管道 `\\.\pipe\embedpilot-<user>-<hash>`（`interprocess` 本地 socket；Unix 为临时目录本地 socket），每行 JSON-RPC：
  `protocol_version`(1) / `id` / `method` / `params`；响应含 `protocol_version` / `id` 与 `result` 或结构化 `ErrorInfo`。
- `embedpilot daemon start|status|stop|run`；普通命令默认自动拉起后台 daemon 并等待就绪（`--pipe` / `EMBEDPILOT_DAEMON_PIPE` 指定隔离端点；`--no-auto-daemon` / `EMBEDPILOT_NO_AUTO_DAEMON=1` 禁用）。
- 会话（`session_id`）、目标状态、内存/断点与 `stop_id` 跨 CLI 进程持久保持；单探针单拥有者租约（TTL 续期 + `disconnect` 显式释放），冲突返回 `PROBE_BUSY`（exit 2, `retryable=true`）。
- 安全门强制位于 daemon 调用路径：L2 需 `--confirm`，L3 默认拒绝且仅 `--confirm-flash` 高风险放行测试/HIL 路径，L4 始终拒绝。M4 升级为限位文件 + 参数绑定确认令牌。
- Windows 自动拉起使用 `win-custody` 的显式 `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 启动，避免 detached daemon 继承调用方 stdout/stderr 管道导致上层无法读到 EOF（本地工作区无 `unsafe` 代码）。

### 2.2 共享 GDB RSP 客户端与 GDB Server 监督
- `GdbRspClient`：`$...#xx` 成帧/转义/校验和；ACK/NACK 与校验和错误有界重传（默认 3 次）；`qSupported` 协商 `PacketSize`；`?`、`g`/`G`、`p`/`P`、`m`/`M`（按 PacketSize 分片）、`c`/`s`/`vCont`、`T05`/`T02` 停止回复解析、`O` 控制台包与 `OK` 区分、`qRcmd` monitor、`Z0`/`z0` + `Z1`/`z1` 回退、超时、Ctrl-C(0x03) 中断与取消。
- `SupervisedServer`：仅监听 `127.0.0.1` 动态回环端口；有界就绪轮询；stdout/stderr 重定向日志文件；启动期/运行中异常退出检测（`GDB_SERVER_EXITED`）；Windows `taskkill /T /F` 进程树清理（Unix kill）；Drop 清理；幂等 stop。
- 单测覆盖：就绪超时 (`TIMEOUT` exit3)、启动异常退出 + 日志内容、运行中异常退出检测、Drop 杀子进程。

### 2.3 后端与路由（`BackendRegistry`）
- `FakeBackend`（`fake`）：完整 L0–L3 无硬件模拟（新增 Flash 烧录/擦除/全片擦除、`flash_program=true`）。
- `ProbeRsBackend`（`probe-rs`）：`probe-rs = 0.32.0`，`default-features=false`，`features=["builtin-targets","cmsisdap_v1","builtin-formats"]`（Windows MSVC 编译通过，含 hidapi）。
  - 探针枚举：VID/PID/序列号/接口/传输/家族；CMSIS-DAP v1 HID（Windows 免 WinUSB）与 v2 Bulk；同序列号双暴露时优先 v2 Bulk；0 探针返回 `PROBE_NOT_FOUND`（exit2, retryable）并提示 `doctor` 与 `jlink-gdb-server`。
  - 连接：SWD 速率设置、目标电压检查（<1500mV → `TARGET_VOLTAGE_LOW`）、halt/reset-and-halt、复位后 PC 校验（`RESET_PC_INVALID`，含重 halt 自愈）；核心/内存/断点/SCS 故障寄存器/异常帧读写；Flash 下载+校验+擦除，无 Flash 算法时结构化报错不假装成功。
  - GD32F303VE Flash 算法来源：优先 probe-rs 内置目标；否则通过 `EMBEDPILOT_PROBE_RS_TARGET_YAML` 提供由 `GD32F30x_DFP` 导出的 target YAML（含 `GD32F30x_512.FLM`）。
  - J-Link 官方驱动红线：selector `jlink:<SN>` 或枚举到 J-Link 路由到 `probe-rs` 时在 open/resolve 阶段即返回 `DRIVER_MISMATCH`（exit2），`next_action` 指向 `--backend jlink-gdb-server`，绝不自动切换 WinUSB。
- `JLinkGdbServerBackend`（`jlink-gdb-server`）：托管 `JLinkGDBServerCL.exe`（参数：`-device <part> -if SWD -speed <khz> -port <dynamic> -nogui -silent -localhostonly [-timeout <ms>] [-USB <十进制SN>] [-noreset]`；首次 HIL 实测后将 `-SelectEmuBySN` 修正为 `-USB`，详见文末“首次 HIL 实测发现与修复记录”）。
  - 工具发现：`EMBEDPILOT_JLINK_GDB_SERVER` / `EMBEDPILOT_JLINK_EXE` → PATH → 常见 SEGGER 安装目录；缺失返回 `TOOL_NOT_FOUND`（exit2）+ 安装提示（本机发现 `C:\Program Files\SEGGER\JLink_V846\...`）。
- `OpenOcdBackend`（`openocd`）：临时 cfg（`adapter driver`、`transport select swd`、`adapter speed`、`adapter serial`、`swd newdap`、`cortex_m`、`bindto 127.0.0.1`、动态 `gdb_port`、`telnet_port disabled`、`tcl_port disabled`），复用 `GdbServerSession`；断开/退出删除临时 cfg。通用 cfg 不启用 Flash bank，故 `flash_program=false` 且烧录/擦除返回 `UNSUPPORTED_CAPABILITY`。
- 路由 `auto`：CMSIS-DAP → `probe-rs`；J-Link → `jlink-gdb-server`；ST-Link/兜底 → `openocd`；支持 `cmsisdap:` / `jlink:` / `stlink:` / `openocd:` 前缀与序列号匹配。
- `doctor`：`--backend fake` 全 Pass + `environment`；`auto`/`probe-rs` 仅环境检查无硬件也 exit0；显式 `jlink-gdb-server`/`openocd` 缺失工具返回 `TOOL_NOT_FOUND`（exit2）。`environment` 包含 fake 可用性、probe-rs 版本/枚举（0 探针合法）、工具路径/安装提示、驱动指导（`winusb_auto_switch=false`）、安全策略默认值。

### 2.4 J-Link 协调烧录流程
1. 安全门：L3 默认 `SAFETY_DENIED`（exit4）；仅 `--confirm-flash` 放行测试/HIL 路径；缺文件等用法错 exit1。
2. `flash_program`/`flash_erase`/`chip_erase` 先校验会话存活与 `.bin`/`.elf`/`.hex` 格式；暂停并停止当前 `JLinkGDBServerCL.exe`（释放探针）。
3. 以 `JLink.exe -CommanderScript <script> -ExitOnError 1 -AutoConnect 1 -NoGui 1`（有界超时）运行官方 Commander 脚本并写日志：
   - 烧录：`device <part>` / `si SWD` / `speed <khz>` / 可选 `SelectEmuBySN <SN>` / `loadfile "<file>" 0x<addr>` / `verify "<file>" 0x<addr>`（ELF 不带地址）/ `r` / `g` / `exit`。
   - 擦除：同前缀 + `erase 0x<start> 0x<end>` 或 `erase` + `exit`。
4. **严格输出校验**：退出码 0 + 无 `error`/`failed`/`could not`/`cannot` 等错误行 + 正向成功标记（`O.K.` / `Script processing completed` / `Verify successful` 等），否则 `FLASH_VERIFY_FAILED`（exit2），绝不把未确认输出当成功。
5. 无论脚本成功或校验失败，均重新在动态回环端口拉起 `JLinkGDBServerCL.exe` 并 re-attach（`stop_id` 递增、目标恢复复位停止态）；若脚本成功但重启失败返回 `GDB_RSP_ERROR` 并附日志路径。
6. Mock 测试验证：launch 参数、脚本内容（loadfile/verify/r/g/exit 与 erase 范围）、旧 server 停止 → JLink 执行 → 新 server 启动与 `stop_id` 更新；`NonZeroExit`/`UnconfirmedOutput` → `FLASH_VERIFY_FAILED`、`ExecutorError` → `GDB_RSP_ERROR`，且均完成恢复。

## 3. 质量门结果

| 门 | 命令 | 结果 |
|---|---|---|
| 格式 | `cargo fmt --all -- --check` | PASS（exit 0） |
| Clippy | `cargo clippy --workspace --all-targets -- -D warnings` | PASS（exit 0，无 warning） |
| 测试 | `cargo test --workspace` | PASS：**129 passed / 0 failed**（exit 0） |

测试分布：`ep-core` 21；`ep-daemon` 单测 6 + `daemon_contract` 19；`ep-probe` 单测 25 + `fake_backend` 16 + `gdb_backends_mock` 5 + `gdbrsp_mock` 9；`ep-safety` 5；`ep-target` 0；`ep-cli` 单测 5 + `cli` 16 + `ipc_integration` 2；doc-tests 0。基线 74 → 129。

无硬件约束：全部测试不需要真实探针或已安装 SEGGER/OpenOCD，不在测试中打开真实 USB（`EMBEDPILOT_SKIP_USB_ENUM=1` 或 mock 枚举）；真实 `JLinkGDBServerCL/openocd` 启动不被任何自动测试触发（发现本机已安装 SEGGER V846 后专门避免真实连接）。

## 4. 手工 CLI 验证摘要（本机实跑）

1. `embedpilot --help`：exit 0（151 行），含 `--confirm-flash` / `--no-auto-daemon` / `daemon start|status|stop|run` / `jlink-gdb-server` / `probe-rs` / `退出码`。
2. `embedpilot doctor --json`（默认 auto，自动拉起默认 daemon）：exit 0；`backend=auto`、`checks=7`（6 pass / 1 warn：openocd 未安装）、`probe-rs 0.32.0`、`probes=1`（只读枚举）、`jlink_gdb_found=true`（`C:\Program Files\SEGGER\JLink_V846\JLinkGDBServerCL.exe`）、`jlink_exe_found=true`、`winusb_auto_switch=false`。
3. `embedpilot daemon status --json`：exit 0，`running=true`，`endpoint=\\.\pipe\embedpilot-rgw52-763541e1a5b55f1c`，`protocol_version=1`。
4. `embedpilot doctor --backend fake --json`：exit 0；`FakeBackend`、GD32F303VE 512KiB Flash/64KiB SRAM、5/5 checks pass、`evidence.source=fake (FakeBackend)`、`confidence=medium`、warning `FakeBackend 模拟数据，非真实硬件读数`。
5. `embedpilot doctor --backend jlink-gdb-server --json`：exit 0；路径自检通过（不启动真实 GDB Server）。
6. 跨 CLI 进程演示（7 个独立进程，默认 daemon）：
   - `connect --backend fake --session manual-s` → exit0，`stop_id=1`，PC=`0x08000400`，`lease=lease-...-1`；
   - `step --session manual-s --count 2` → exit0，`stop_id=3`，PC=`0x08000404`；
   - `read-mem --session manual-s --address 0x08000000 --length 16` → exit0，`data_hex=00000120010400088104000801050008`；
   - `write-mem --session manual-s --address 0x20000000 --data deadbeef --confirm` → exit0，`verified=true`；
   - `read-mem --session manual-s --address 0x20000000 --length 4` → exit0，`data_hex=deadbeef`；
   - 另一进程 `connect --backend fake --session manual-busy` → exit2，`code=PROBE_BUSY`、`category=probe`、`retryable=true`；
   - `connect --backend probe-rs --probe jlink:JP-1` → exit2，`code=DRIVER_MISMATCH`，`next_action` 指向 `--backend jlink-gdb-server` 且声明“绝不自动切换 WinUSB 驱动”；
   - `disconnect --backend fake --session manual-s` → exit0，`disconnected=true`；
   - `daemon status`：`running=true`、`sessions=0`、`leases=0`；
   - `daemon stop`：exit0，`stopped=true`、`was_running=true`；再查 `status`：`running=false`。
7. 结束后无残留 `embedpilot`/`JLinkGDBServerCL`/`openocd` 进程。

## 5. 验证中发现并修复的问题

1. **Windows detached daemon 继承调用方管道**：`std::process::Command` 会继承所有可继承句柄，导致自动拉起的 daemon 持有上层 stdout/stderr 管道，调用方只能等到 daemon 退出才读到 EOF（测试挂起，`doctor` 实际 461ms 却等 21s+）。改用 `win-custody` 显式句柄列表（仅 NUL + 日志文件），自动拉起 <0.6s 完成且不阻塞。
2. **GDB RSP `OK` 被误判为 `O<hex>` 控制台包**：`"OK"` 也以 `O` 开头，monitor 读取 `qRcmd` 的最终 `OK` 时曾被吞掉导致超时。现仅将 `O` 后为偶数长度合法十六进制且非空的包视为控制台输出；`wait_for_stop_reply` 同步修正。
3. **`EXC_RETURN` 误判复位 LR**：Cortex-M 复位 LR=`0xFFFFFFFF` 被旧判断 `(lr & 0xFF000000)==0xFF000000` 误当异常栈帧。现严格匹配 bits[31:5] 全 1 且低 5 位 ∈ {0x01,0x09,0x0D,0x11,0x19,0x1D}，复位值与普通返回地址不再误报异常帧。
4. **PacketSize 分片**：mock 测试验证 64 字节协商后读 60 字节分 3 个 `m`、写 60 字节分 4 个 `M`，每帧不超协商长度。

## 6. 当前限制与后续里程碑
- `svd`/`periph`（M2）、`rtt`/`serial`/`sample`（M3）、`skill install`（M4）仍为占位：`BACKEND_UNIMPLEMENTED`（exit2，next_action 指向里程碑）。
- M1 的 `--confirm` / `--confirm-flash` 为过渡显式标志；M4 升级为限位文件 + 绑定参数哈希的确认令牌与审计日志。
- OpenOCD 通用 cfg 未启用 Flash bank（烧录返回 `UNSUPPORTED_CAPABILITY`）；如真机需 OpenOCD 烧录，需提供带 Flash bank/算法的 cfg 或使用 J-Link/probe-rs。
- probe-rs 0.32 内置目标若不含 GD32F303VE Flash 算法，需配置 `EMBEDPILOT_PROBE_RS_TARGET_YAML`。
- SWO/ETM 能力未声明（J-Link 默认 `swo_itm=false`，OpenOCD 同上）；VTref/USB 速率未测量时保持 `null`，不伪造。

## 7. 真机 HIL 清单（待在真实硬件环境勾选）

### A. 环境与工具
- [ ] Windows 10/11 x64，安装 SEGGER J-Link Software Pack（`JLinkGDBServerCL.exe` 与 `JLink.exe` 在 PATH 或常见目录，或设置 `EMBEDPILOT_JLINK_GDB_SERVER` / `EMBEDPILOT_JLINK_EXE`）。
- [ ] （可选）安装 OpenOCD 并验证 `embedpilot doctor --backend openocd --json` 能定位路径（或确认缺失时返回 `TOOL_NOT_FOUND` + 安装提示）。
- [ ] `embedpilot doctor --json` 中 `environment.driver_guidance.winusb_auto_switch=false`，不出现任何自动驱动切换/Zadig/pnputil 调用。
- [ ] J-Link 使用 SEGGER 官方驱动（非 WinUSB/Zadig）；若先把它改成 WinUSB，需确认 `jlink-gdb-server` 行为与恢复官方驱动步骤（EmbedPilot 不代做）。

### B. 探测与路由
- [ ] CMSIS-DAP v1（HID）真机：`doctor` 枚举到（VID/PID/SN/transport=hid/v1）；`connect --backend probe-rs --probe cmsisdap:<SN>` 成功并 halt。
- [ ] CMSIS-DAP v2（Bulk）真机：同 SN 同时暴露 v1/v2 时自动/显式选择 v2 Bulk；`connect` 成功。
- [ ] J-Link 真机：`connect --backend jlink-gdb-server --probe jlink:<十进制SN> --json` 启动 `JLinkGDBServerCL.exe`（`-localhostonly -USB <十进制SN>`，`-timeout <ms>` 由预算传入；不再传 `-SelectEmuBySN`），GDB Server 日志落盘，仅监听 127.0.0.1 动态端口；可先用 `doctor --backend jlink-gdb-server --probe-open --json` 做有硬超时的启动探测。
- [ ] 把 J-Link selector 传给 `--backend probe-rs` 得到 `DRIVER_MISMATCH`（exit2，next_action 指向 `jlink-gdb-server`），不会触碰驱动。
- [ ] `--backend auto` 分别接 J-Link / CMSIS-DAP / ST-Link 验证路由；0 探针返回 `PROBE_NOT_FOUND`。
- [ ] `--attach-only`：JLink 参数带 `-noreset`，不擦 Flash、不自动复位，保留当前 PC。

### C. GDB RSP 与基本调试（GD32F303VE + 真实探针）
- [ ] `connect` 后 `state`：halted、PC 位于复位向量（GD32F303 默认 0x08000000/0x08000400 视工程向量表）、SP 合法、stop_id=1。
- [ ] `step --count 2`：PC 前进、stop_id 递增；`reset`：PC 回到复位向量、stop_id 递增。
- [ ] `run` → `state`（running、registers=null）→ `halt`（stop_id 递增、PC 正确）。
- [ ] `read-mem` 读 0x08000000 向量表（SP/Reset/NMI/HardFault）与 SRAM 边界；越界返回 `MEMORY_OUT_OF_RANGE`；>256 字节落盘 artifact 且证据仅含三元引用。
- [ ] `write-mem --confirm` 写 SRAM 并回读校验；未加 `--confirm` 返回 `CONFIRMATION_REQUIRED`。
- [ ] `break set/clear/list`：真实硬件断点命中（`run` 后停/ `step` 落在断点），≥6 个返回 `BREAKPOINT_LIMIT`；Z1 不支持时软件断点回退路径。
- [ ] `diagnose`：人工触发 HardFault（如空指针/非法指令），核对 CFSR/HFSR/BFAR/MMFAR 与异常栈帧（r0-r3/r12/lr/pc/xpsr）合理，且 `is_exc_return` 不把复位 LR 误报为异常帧。
- [ ] 目标电压检查：SWD VTref 过低（<1500mV）或掉电时得到明确错误（probe-rs 返回 `TARGET_VOLTAGE_LOW`），不崩溃。

### D. 烧录与擦除
- [ ] 准备真实 GD32F303VE 测试工程 `.bin` 与 `.elf`，确认 Flash 地址 `0x08000000`。
- [ ] J-Link：`flash --backend jlink-gdb-server --confirm-flash --file <app.bin> --address 0x08000000 --session s1`：观察旧 GDB Server 停止 → `JLink.exe` Commander 脚本日志（含 `loadfile`/`verify`/`r`/`g`/`exit` 与 `O.K.` 类正向标记）→ 新 GDB Server 启动 → 重新 attach 且 `stop_id` 递增；`state`/`read-mem` 验证 Flash 内容与复位后运行。
- [ ] J-Link 擦除：`erase --address 0x08000000 --length 0x1000 --confirm-flash` 与 `erase --all --confirm-flash` 分别验证日志中 `erase` 范围/全片擦除、回读 0xFFFF...。
- [ ] J-Link 失败注入：拔掉/断电/占用探针或错误文件，确认返回 `FLASH_VERIFY_FAILED`/`GDB_SERVER_EXITED`/`TOOL_NOT_FOUND` 等结构化错误且绝不报 `verified=true`；脚本失败后会话仍恢复。
- [ ] probe-rs：默认内置 GD32F303VE 若可用则直接烧录；否则按 `GD32F30x_DFP` 生成 probe-rs target YAML（含 `GD32F30x_512.FLM`，设置 `EMBEDPILOT_PROBE_RS_TARGET_YAML`）后重测烧录/校验/擦除。
- [ ] probe-rs 缺少 Flash 算法时返回明确错误而非假装成功。
- [ ] （可选）OpenOCD 配置 Flash bank / 目标 cfg 后验证烧录回读校验；默认通用 cfg 下确认 `flash`/`erase` 返回 `UNSUPPORTED_CAPABILITY`。

### E. daemon / IPC / 安全 / 多进程
- [ ] 默认端点 `\\.\pipe\embedpilot-<user>-<hash>`：无 daemon 时直接运行 `embedpilot doctor --json` 自动拉起后台 daemon，命令 <2s 返回且终端/管道正常 EOF；`daemon start` 幂等；`daemon stop` 清理子进程与租约。
- [ ] 进程 1 `connect --session s1`，进程 2 `step/state/read-mem/write-mem --session s1` 看到同一 `stop_id`/内存；重启 CLI 进程不丢失连接。
- [ ] 进程 2 用不同会话连接同一真实探针 → `PROBE_BUSY`（exit2, retryable）；释放/`disconnect` 后另一会话可接管；不同序列号探针可并行。
- [ ] L2 无 `--confirm` → exit4；`--confirm` 放行；L3 默认 `SAFETY_DENIED`（exit4）；仅 `--confirm-flash` 放行；`--dry-run` 不触碰目标（只回计划）。
- [ ] `--timeout 0` → `TIMEOUT` exit3；真实 GDB Server 异常退出（手动杀 `JLinkGDBServerCL.exe`）后下一命令返回 `GDB_SERVER_EXITED` 并可 `disconnect`/重连。
- [ ] 拔除探针或断开目标后调用命令：返回结构化探针错误，不 panic、不遗留锁/租约。

### F. 记录与回传
- [ ] 记录各探针序列号/固件版本、`JLinkGDBServerCL.exe`/`JLink.exe`/probe-rs/OpenOCD 版本、Windows 驱动类型（官方驱动/厂商驱动）。
- [ ] 保存 `doctor --json`、J-Link 烧录日志、失败注入命令的 JSON 输出（含 ErrorInfo）作为 HIL 证据。
- [ ] 将 HIL 结果、发现的问题与所需后续修复（如 GD32F30x target YAML 细节）回填到后续里程碑计划。

## 8. 首次 HIL 实测发现与修复记录

- 实测环境：Windows 本机，J-Link V9.3 Plus（USB 序列号字符串 `000069745445`），SEGGER J-Link Software V8.46（`C:\Program Files\SEGGER\JLink_V846\`），目标板 GD32F303VE。
- **USB 探针假死（阶段区分）**：实测探针 USB 端点假死时，官方 `JLink.exe` 与 `JLinkGDBServerCL.exe` 均卡在 `Connecting to J-Link...`（超过 45s 不动，Ctrl-C 无效，属内核 USB IOCTL 阻塞，需拔插 USB 复位探针）。此类卡死发生在 **连接 J-Link USB 探针** 阶段，尚未出现 `J-Link is connected`；与之相对，若日志已出现 `J-Link is connected` 后停在 `Connecting to target...`/电压检查，则属于 **连接目标板（SWD/供电/接线）** 阶段。修复后启动超时会解析 GDB Server 日志并返回阶段化错误：
  - 阶段 = 连接 J-Link USB 探针：`PROBE_CONNECT_TIMEOUT`（`category=timeout`，exit 3，`retryable=true`），`next_action` 提示检查探针 USB 占用、拔插 USB/换线、确认官方驱动并用 `doctor --probe-open` 探测。
  - 阶段 = 连接目标板（SWD/供电/接线）：`TARGET_CONNECT_TIMEOUT`（`category=timeout`，exit 3，`retryable=true`），`next_action` 提示检查供电 VTref、SWDIO/SWCLK/GND 接线与器件型号。
- **`JLinkGDBServerCL.exe` 参数修正（`-SelectEmuBySN` → `-USB <十进制SN>`）**：SEGGER V8.46 实测对 `-SelectEmuBySN <SN>` 输出 `WARNING: Unknown command line parameter -SelectEmuBySN found.` / `WARNING: Unknown command line parameter <SN> found.`；对 `JLinkGDBServerCL.exe` 二进制字符串核查确认选探针参数为 `-USB`（程序字符串 `Select connection via USB (+ serial number of J-Link) %d`），传不存在的 S/N 会立即报 `Could not select J-Link with specified S/N (<SN>).` 并退出。现已改为仅传入十进制整数（去掉前导零，如 `000069745445` → `-USB 69745445`）；非纯数字序列号在 `open`/参数构建阶段返回 `INVALID_ARGUMENT`（exit 1）而不传非法参数。`JLink.exe` Commander 脚本里的 `SelectEmuBySN <SN>` 保持不变。
- **目标连接超时参数**：在 `JLinkGDBServerCL.exe` 二进制字符串与 SEGGER ReleaseNotes 中核实存在 `-timeout` / `-notimeout` 选项（`Target connection timeout` 默认 0 ms = 无限；`-timeout` 接收毫秒数字）。现启动参数从连接预算传入 `-timeout <ms>`，并由监督器硬超时兜底强制结束子进程。
- **超时预算传递**：此前 `daemon connect` 只把 `opts.timeout` 用于前置/事后检查，`JLinkGdbServerBackend::set_timeout` 仅更新 `rsp_timeout`，`spawn_and_wait_ready` 仍使用写死的 10s `ready_timeout`。现 `daemon connect` 计算剩余预算并透传 `set_timeout`，J-Link/OpenOCD 后端同步更新 `ready_timeout` 与 `rsp_timeout`，`JLinkGDBServerCL.exe` 启动等待与 `-timeout` 均取预算内合理值；单测可注入毫秒级短超时。
- **快速失败原因透传**：对 `Could not select J-Link...` 快速退出场景补充单测，返回 `PROBE_NOT_FOUND`（exit 2，`retryable=true`）并在 `message` 中原样透传 `Could not select J-Link with specified S/N (...)` 与阶段提示，不再误报通用 `TIMEOUT`。
- **`doctor` 表述与 `--probe-open`**：工具检查项更名为 `jlink_gdb_server_binary` / `jlink_exe_binary` / `openocd_binary`，detail 明确仅表示二进制/工具可用性，不暗示探针硬件或目标已连通；显式 `doctor --backend jlink-gdb-server` 不再输出误导性的 `connect` Pass，改为 `probe_open` Warn（默认未探测）。新增可选 `doctor --probe-open`（默认关闭）：仅在 `--backend jlink-gdb-server`（或 `auto`）时以受 `--timeout` 约束的独立子进程启动一次 `JLinkGDBServerCL.exe` 探测（透传 `-noreset`），结束时强制清理进程树（绝不泄漏），失败返回结构化 JSON 与对应退出码（如 `PROBE_CONNECT_TIMEOUT`/`TARGET_CONNECT_TIMEOUT` exit 3、`PROBE_NOT_FOUND` exit 2）。
