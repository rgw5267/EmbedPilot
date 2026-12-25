# EmbedPilot P0 安全防呆边界与纪律（Safety Reference）

## 1. 核心定位：防呆而非防恶意绕过

本机 Agent 本身拥有 shell 权限，可以绕过 daemon 直接运行 `JLink.exe` 或串口工具。因此 P0（M4 精简拍板）的安全定位是：
**防手滑误操作、防失控重试风暴、全程留审计证据**。

- **明确不做**：参数哈希绑定确认令牌、签字 TOML 限位文件、SHA-256 锁定白名单、交互式审批弹窗（这些留到 P1 面向无 shell/远程 MCP 或接入大功率仪器时再实现）。
- `--confirm`、`--confirm-flash`、`--confirm-chip-erase` 都是**防呆显式确认开关**（不是安全授权令牌），由 daemon 在调用后端前统一检查，不靠模型自觉。

## 2. L0–L4 五级分类与退出码映射

退出码固定：`0` 成功、`1` 用法/纯参数格式错误（`INVALID_ARGUMENT`）、`2` 探针或目标错误、`3` 超时（`TIMEOUT` 等）、`4` 被安全策略拒绝或需要确认（`category="safety"`，`SAFETY_DENIED` / `CONFIRMATION_REQUIRED`）。

| 级别 | 含义与典型命令 | 默认策略 | 确认标志 |
|---|---|---|---|
| L0 | 只读：`read-mem`、`state`、`diagnose`、`periph`、`svd list/get`、`symbol`（离线/在线）、`serial list/capture`、`rtt read/stream`、`sample`（运行期只读内存）、`audit list`、`doctor` | 直接放行（受只读范围合法性约束） | 无需确认 |
| L1 | 改变执行状态 / 会话生命周期：`connect`、`disconnect`、`halt`、`run`、`step`、`reset`、`break set/clear` | 会话持有探针租约时放行，写审计日志 | 无需确认 |
| L2 | 运行时状态写入：`write-mem`（RAM / 受控外设窗口）、`serial write`（串口激励注入）、`rtt write`（写 RTT Down 环形缓冲并推进 WrOff） | 未确认返回 `CONFIRMATION_REQUIRED`（exit 4） | `--confirm` |
| L3 | 持久破坏性：Flash 烧录（`flash`）、范围擦除（`erase --address --length`）、全片擦除（`erase --all`） | 默认拒绝 `SAFETY_DENIED`（exit 4） | `--confirm-flash`；全片擦除另需 `--confirm-chip-erase` |
| L4 | 宿主逃逸：任意 GDB 透传、原始探针透传、Host Shell | **始终禁用** `SAFETY_DENIED`（exit 4），无 CLI 放行开关 | 无 |

## 3. 如何处理 `exit=4` 的 JSON 错误

`exit 4` 的 JSON 包含 `code`（`CONFIRMATION_REQUIRED` 或 `SAFETY_DENIED`）、`category="safety"`、`requires_confirmation`（布尔）与 `next_action`。
Agent 处理分两类，**不要无脑自动补 flag，也不要该闭环时反复问人**：

1. **属于当前用户已明确授权的正常开发任务**（例如用户让你“改 bug 并烧录验证”，你执行 `flash --file app.bin` 忘了 `--confirm-flash`，或写 RAM 断点变量忘了 `--confirm`）：
   - 直接补上对应的防呆 flag（`--confirm-flash` 或 `--confirm`）继续执行闭环，**不需要停下来问用户**。
2. **属于高风险、越权或不可逆动作**：
   - `erase --all`（全片擦除）：只有在用户**明确要求全片擦除**且确认目标板/区域无误时，才补 `--confirm-flash --confirm-chip-erase`；用户只要求烧录 app 而 app 区擦除不够时，不得擅自升级到 `erase --all`。
   - `requires_confirmation=false` 的 L4 拒绝（`SAFETY_DENIED`）：**绝不尝试绕过**，L4 在 P0 永久禁用。
   - 触及 Bootloader、校准区、用户参数区或外部运动/供电执行机构时：先停下来向用户说明风险并征得明确同意。

## 4. 范围与参数硬校验规则（后端调用前拦截，绝不钳位）

所有校验都在 daemon 执行任何后端写/擦/烧之前完成，失败绝不修改目标内存或 Flash：

- **`write-mem`**（L2，`--confirm`）：
  - 只允许完整落在 **SRAM**（`TargetInfo.ram_base .. ram_base + ram_size`，GD32F303VE 为 `0x20000000..0x20010000`）或 **受控外设寄存器窗口** `0x40000000..0x40100000` 内，不允许跨段。
  - Flash（`0x08000000` 起）、SCS（`0xE000_EDxx`）及任何其它总线地址一律返回 `MEMORY_OUT_OF_RANGE`（`category="target"`，`exit=2`）。Flash 内容只能走 `flash` 命令烧录。
  - 长度必须 `> 0` 且 `address + length` 不溢出；单次 `--data` 解码后字节长度上限 **64KiB（65536 字节）**，超出返回 `INVALID_ARGUMENT`（`exit=1`）。`--data` 为空或奇数长度 hex 也在解析/入口拒绝。
  - 写入成功后 daemon 自动做**写后回读比对**（`verified` 字段）。
- **`flash --file <FILE>`**（L3，`--confirm-flash`）：
  - 空文件返回 `INVALID_ARGUMENT`（exit 1）。
  - `.bin`：`address .. address + file_size` 必须在目标 Flash 内（默认 `0x08000000..0x08080000`，512KB）。
  - `.hex`：解析 Intel HEX 记录，所有数据段必须完整落在 Flash 内（缺 EOF、校验和错返回 `INVALID_FIRMWARE` exit 2）。
  - `.elf`：解析所有非空 `PT_LOAD` 段（优先 `p_paddr` 回退 `p_vaddr`），每段都必须在 Flash 内；RAM-only 加载段会被判为 Flash 范围越界。
  - 任一地址越界返回 `FLASH_RANGE_INVALID`（`category="target"`，`exit=2`），绝不交给 `JLink.exe` 再指望它兜底。
- **`erase --address <ADDR> --length <BYTES>`**（L3，`--confirm-flash`）：
  - `length > 0`（`0` 返回 `INVALID_ARGUMENT` exit 1）；区间不溢出且完整落在目标 Flash 内，长度不超过 Flash 总容量。
  - 越界返回 `FLASH_RANGE_INVALID`（`exit=2`），不做截断。
  - 内部路径覆盖审查：
  - `rtt read` / `rtt stream` 内部 `RdOff` 回写只写入已验证在目标 RAM 内且 4 字节对齐的 `Up[ch].RdOff` 描述符地址，消费游标语义无需 `--confirm`。
  - `rtt write`（L2，`--confirm`）：严格校验 CB 在目标 RAM、`channel < MaxNumDownBuffers`、`SizeOfBuffer` 在 `16..=65536` 且 `pBuffer..pBuffer+SizeOfBuffer` 在目标 RAM 内；按 `free = SizeOfBuffer - used - 1` 预留 1 字节判满，满则返回 `RTT_DOWN_FULL`（exit 2，`retryable=true`，`WrOff` 不变，绝不覆盖未读字节）；先写数据段再单独 4 字节对齐提交 `WrOff`。单次上限 16 KiB。审计记录 `method=rtt_write`、`safety_level=L2` 与 `confirmed`。
  - `sample` 只读采样已验证落在目标 SRAM 内的标量变量地址（拒绝 MMIO 副作用读）。
  - `diagnose` / `state` / `periph` 纯只读；`serial write` 维持 `--confirm` 防外部激励注入。

## 5. 有界恢复纪律（daemon 强制执行，Agent 不要叠加外层循环）

- **触发统计的错误**：后端传输超时（`TIMEOUT` exit 3）/ `GDB_SERVER_EXITED` / 连接断开类 `GDB_RSP_ERROR`。参数格式错、安全拒绝、内存越界、`SYMBOL_NOT_FOUND` 等用户目标级错误**绝不计入**探针断连计数，也不会触发重连。
- **自动恢复上限（同一轮故障事件）**：
  1. 至多 **1 次**轻量状态探测（短超时读 RAM 起始 4 字节，判断是否仍同步）；
  2. 至多 **1 次**受控重连（关闭旧后端连接 → 用原会话参数重新 `connect`，保留 `session_id` 与租约）；
  3. 仅对幂等非写操作（如 `read-mem`、状态读取）在重连成功后至多 **1 次**重试；`flash` / `erase` 等持久写**绝不自动重放**。
- **冻结状态 `needs_manual_recovery = true`**：
  - 触发条件：重连失败、重连后的单次重试又失败、或刚恢复成功紧接着又发生传输故障。
  - 效果：后续对该会话的所有目标读/写/运行命令**立即返回 `RECOVERY_EXHAUSTED`**（`code="RECOVERY_EXHAUSTED"`, `category="probe"`, `exit=2`, `retryable=false`），**零后端 I/O、零新 GDB Server 拉起**。`daemon status`、`audit list` 等本地只读查询不受影响。
  - `next_action`：检查目标供电与 SWD 接线，必要时物理拔插 J-Link USB。
- **显式解锁路径**：
  - 执行 `disconnect`（即使在冻结/断连状态也必定完成清理并释放租约），然后重新 `connect`；或直接用新会话执行 `connect`（daemon 会做有界重连并清除失败计数与 `needs_manual_recovery`）。
  - Agent 在收到 `RECOVERY_EXHAUSTED` 后**最多只做一次 `disconnect` → 新 `connect`**；再失败就停下来请用户物理处理 USB/供电。

## 6. 审计日志与 `audit list`

- **位置与优先级**：daemon 参数 `--audit-dir`（全局 CLI 参数，自动拉起 daemon 时透传）> 环境变量 `EMBEDPILOT_AUDIT_DIR` > 系统本地数据目录（Windows `%LOCALAPPDATA%\EmbedPilot\audit`，Linux `$XDG_DATA_HOME/EmbedPilot/audit` 或 `~/.local/share/EmbedPilot/audit`，macOS `~/Library/Application Support/EmbedPilot/audit`）。
- **文件**：单文件追加 `audit.jsonl`（每行一个 UTF-8 JSON，Mutex 串行化写入防交叉；超过 10MiB 简单轮换为 `audit.jsonl.1`）。审计写入失败**不影响调试命令**（stderr 输出一次 warning 并在查询 `warnings` 中返回）。
- **记录范围**：所有经 daemon 的 RPC（除 `ping/status/task_wait/shutdown` 等高频内部轮询外），**包括被安全门拒绝的请求**。
- **每条记录字段**：
  `ts`（RFC3339 UTC 字符串）、`ts_ms`（Unix 毫秒）、`request_id`、`session_id`、`method`（RPC 方法名，如 `write_mem`、`erase`、`flash`）、`safety_level`（`L0`–`L4`）、`confirmed`（是否带 `--confirm`）、`confirm_flash`（是否带 `--confirm-flash`）、`confirm_chip_erase`、`args_summary`（关键参数摘要；写内存 hex 只记 `data_len` 与前 16 字节 `data_prefix_hex`，绝不整段记录）、`outcome`（`"ok"` 或错误码如 `"CONFIRMATION_REQUIRED"`）、`exit_code`、`duration_ms`、`probe_serial`（可空）、`backend`。
- **查询命令**：
  ```bash
  embedpilot audit list --json
  embedpilot audit list --session bench1 --limit 20 --json
  embedpilot audit list --safety-level L3 --limit 100 --json
  ```
  返回 `{ audit_dir, file, count, entries, warnings }`；`entries` 按时间正序（旧→新）排列最后 N 条匹配记录（`--limit` 默认 50，最大 1000）；无审计文件或空文件返回 `count=0, entries=[]` 且 exit 0。
