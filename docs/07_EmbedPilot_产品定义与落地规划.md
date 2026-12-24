# EmbedPilot 产品定义与落地规划（综合好用路线）

> 日期：2026-11-26
> **定位（已确认）**：不做差异化切口，做**综合、好用**的 AI 嵌入式调试工具——把已验证的能力做全、做顺手。
> 依据：`01`–`06` 全部调研与逐项背调。本文把背调结论转成产品规格，而非竞争分析。

---

## 〇、一句话定义

> **EmbedPilot = 给 AI 一整套能动手的调试工具，让用户用一句话完成"编译→烧录→运行→观察→定位→修复→复验"的闭环，并在网页上看到证据。**

- 对手不是某一个工具，而是**当前"AI 写代码、人肉 relay 硬件结果"的工作方式**。
- 成功标准不是"我们和别人不一样"，而是 **"用了 EmbedPilot，这件事从头到尾不用我手动传话"**。

---

## 一、"综合"：能力清单（照背调做全）

能力范围按 `06` 的背调结果定，目标是**让用户不需要再装第二个工具**。

### 1.1 必须覆盖的六层能力

| 层 | 能力 | 参考最佳实践（背调来源） |
|---|---|---|
| **L1 内核调试** | 断点（硬件/软件/条件/观察点）、运行控制（halt/run/step/reset，含超时自愈与复位后 PC 校验）、寄存器/内存读写、调用栈/帧变量 | Arm CMSIS DA（超时自愈、复位校验）、McuBuddy（观察点/条件）、stm32-gdb-mcp（debug_until） |
| **L2 符号与语义** | ELF/DWARF/MAP/AXF 解析、源码行映射、**SVD 外设位域解码与纯查询**（不碰目标也能查寄存器定义） | Arm `lookup_register`/`read_peripheral_register`、AURIX 从地址级→符号级 |
| **L3 故障定位** | Cortex-M + RISC-V Trap 故障寄存器逐位解码、异常栈帧、故障 PC→源码、**排序假设 + 下一步该调哪个工具** | Arm `diagnose_fault`（排序假设）、MKLink（addr2line 源码定位）、jlink-mcp `diagnose_crash` |
| **L4 观测** | RTT/SWO/UART 日志（含正则过滤、Zephyr log 解析）、串口、SystemView 事件流、RTOS 任务/队列/栈（FreeRTOS/RTX/ThreadX/Zephyr）、周期计数、**指令级 trace 的呈现**（对接外部 J-Trace/Lauterbach 或后续自研） | SEGGER SystemView/Ozone、Arm `get_threads`、jlink-mcp RTT |
| **L5 数据与仪器** | 实时变量采样与曲线（**从符号文件选变量，不写串口打包代码**）、逻辑分析仪协议解码、示波器、功耗仪、电源/万用表、I²C/SPI/UART/Modbus | MKLink SuperWatch（PikaPython 设备端采集）、Saleae 官方 MCP、PPK2 MCP、bench-mcp |
| **L6 现场与测试** | 部署后 core dump + trace 告警接入、固件版本健康度、**回归测试 Run History（版本化留存）** | Memfault MCP、Percepio DevAlert、BootLoop Run History（7 年） |

### 1.2 跨层一致性（综合工具的关键，不是某个单点能力）

- **会话与停止代次（stop id）**：每条证据（栈、变量、寄存器、RTT）都带同一 stop id，杜绝"栈来自 stop #41、变量来自 #42，拼起来是错的"。
- **统一工具语义**：不论后端是 J-Link / OpenOCD / probe-rs / Keil / 原厂 MCP，对 AI 暴露一致的工具名与参数；版本漂移由适配层吸收（背调发现 jlink-mcp 同一 README 里工具数 31/45/48 三个数字）。
- **统一证据包**：故障、变量、trace、测量结果用同一种结构返回，附来源、时间戳、置信度。

---

## 二、"好用"：把背调里的坑全部填掉

背调最有价值的部分不是"谁有什么功能"，而是**实测出来的问题**。这些正是"好用"的定义。

| 痛点（有证据） | EmbedPilot 的做法 |
|---|---|
| 状态一致性（混合 stop 代次） | 证据强制携带 stop id；`wait_for_stop` 风格工具；会话/端口单拥有者 |
| RTT 默认 non-blocking 丢数据 → agent 自信但错误 | 采集前检查控制块与缓冲区状态（参考 jlink-mcp `rtt_status` 的 WrOff/RdOff delta）；把丢数据作为显式告警返回给 AI |
| 工具往返多、原始文本塞满上下文 | **高频重复操作下沉到设备端**（MKLink PikaPython 模式）：AI 说"采 5 秒"→ 设备采样 → 存文件 → AI 只读摘要/片段 |
| 构建/烧录慢拖垮迭代 | 增量构建 + 并行；把构建速度当"迭代频率上限"来优化（GD32 实测 500 文件约 1 分钟的价值） |
| 安全靠 prompt 劝告没用 | 强制在调用路径上的限位：签字限位文件 + 拒绝而非钳位 + 操作确认 + 逃逸接口单独门控（bench-mcp / PPK2 / McuBuddy 模式） |
| 断点不命中（ISR 被 --gc-sections 回收、改了代码没重编） | 工具链自动检查：优化等级、链接脚本、符号是否匹配当前 ELF；给出可点击的修复建议（MRS 的坑） |
| 上手要配一堆东西 | 一键自检（探针/目标/符号/权限/端口占用），一句话安装（MKLink Skill 模式） |
| AI 改了设计外的东西（Nordic 演示里自行加按钮/LED） | 改动范围白名单 + 生成 diff 让人 review 后才落地 |
| 现场调用/网络外泄 | 本地优先；云能力 OAuth + 只读 + 项目作用域 |

---

## 三、架构：聚合，不重造

"综合"的正确实现方式是**聚合已验证的后端**，而不是把每个功能重写一遍。

```
用户一句话
   ↓
Agent（Claude Code / Copilot / Codex / Cursor，模型中立，不区分客户端）
   ↓  CLI（主入口）+ Skills（SOP 层）；MCP 薄适配（P1，同一 daemon RPC）
本地 daemon（统一语义层，EmbedPilot 核心资产）
   ├─ 探针仲裁（单拥有者 + 租约）+ 会话/停止代次管理 + 证据包 + 安全策略（自研）
   ├─ 后端适配器：
   │    ├─ 探针（纯软件多探针路线，见 08）：
   │    │    ├─ 主：probe-rs（统一 J-Link / CMSIS-DAP / ST-Link）
   │    │    ├─ 备：OpenOCD 0.12.0+（覆盖/RTOS/CMSIS-DAP SWO）
   │    │    └─ 增强：J-Link SDK（仅 J-Link：原生 RTT/SWO/ETM）
   │    │    └─ 可插拔 trait（方便接入其他探针，见 09）
   │    ├─ 仪器：Saleae Logic 2 / PicoScope / PPK2 / 台架 SCPI
   │    ├─ 现场：Memfault / Percepio
   │    └─ 仿真：Renode / QEMU（无板阶段）
   └─ 设备端采集代理（PikaPython 风格，减少往返）
   ↓
Web GUI：变量曲线 / 命令回显 / 故障现场 / RTOS 时间线 / 操作审计
```

**自研的核心资产**（这些决定"好用"）：统一语义层、会话一致性、证据包、安全策略、编排流程、Web GUI、CLI + Skills 入口、知识/Skill 库。
**直接集成的后端**：探针、仪器、现场数据源——它们已足够好，重造是浪费。

---

## 四、分阶段路线

### P0 · 可用闭环（先把"不用人肉 relay"跑通）

> **首发实机目标（2026-12-21 已定）**：**GD32F303VE**（GigaDevice GD32F303 系列，Arm Cortex-M4 @120MHz，512KB Flash / 64KB SRAM，LQFP100；Keil CMSIS Pack：GD32F30x_DFP）。架构仍按多架构与 CMSIS-Pack 器件库设计，先围绕它验证 P0。

1. 探针接入（纯软件路线；**2026-12-23 落地基线更新为双后端**：J-Link 默认官方 GDB Server 免 WinUSB + CMSIS-DAP 走 probe-rs，OpenOCD 兜底）：实现能力探测与降级（见 `08_多探针兼容设计.md` 与 `11` §〇）
2. L1 内核调试 + L2 符号/SVD + L3 故障定位（含排序假设）
3. RTT/SWO/UART 日志与正则过滤
4. 实时变量采样与曲线（**P0 就做设备端连续采集**，这是"好用"的最大杠杆）
5. 会话/停止代次 + 证据包
6. 安全防呆、有界恢复纪律与操作审计（**2026-12-24 精简拍板**：P0 保留 L0–L4 分级与显式确认防呆、地址/擦写范围硬校验、超时有限恢复纪律与 JSONL 审计日志；参数哈希令牌与签字限位 TOML 后置到 P1 MCP 开放或仪器接入阶段，理由见 `11` §3.4）
7. Web GUI 看曲线/日志/故障现场/审计
8. 一键自检与安装
9. **Agent 入口（已定，见 `10`）**：本地 daemon + `embedpilot` CLI 主入口（`--json`、分层退出码、`--help` 写全、大结果落盘回摘要+路径、`--events ndjson`、显式 `--session`/stop id）+ Skill（`embedpilot skill install`）

**验收**：给定"编译烧录→确认任务计数在走→制造 HardFault→定位到源码行"四类任务，全程零人工 relay。

### P1 · 做全
- **MCP 薄适配（已定，压到 P1，见 `10`）**：`embedpilot mcp serve`，~12–15 个意图级工具，复用 daemon RPC（含远程/无 shell 客户端）
- 完善三类探针的.trace 能力协商（SWO/RTT/ETM 降级提示）；J-Link SDK 增强分支（原生 RTT/SWO/ETM）
- RTOS 多系统（Zephyr/ThreadX/RTX，不止 FreeRTOS）
- 指令级 trace 的呈现与解释（对接 J-Trace / Lauterbach）
- 仪器接入：逻辑分析仪、示波器、功耗仪、电源
- 现场数据：Memfault / Percepio 接入
- 功耗闭环（Nordic 模式：长时采集→找极值→对比模型→修复复验）

### P2 · 做深
- 自动回归测试与 Run History（BootLoop 模式）
- 无板仿真（Renode/EmbedGym 风格，先仿真后上板）
- 主动激励（按键/触摸/DAC 模拟传感器）
- 企业能力：on-prem、审计、团队知识库

---

## 五、关键决策点（需要你拍板）

1. ~~是否自带硬件探针？~~ **已定：不做硬件，纯软件兼容三类探针**（J-Link / CMSIS-DAP / ST-Link），详见 `08_多探针兼容设计.md`。
2. ~~首发支持的芯片/架构范围？~~ **已定（2026-12-21）：P0 首发实机目标芯片 GD32F303VE（Cortex-M4 @120MHz，512KB Flash / 64KB SRAM，LQFP100）；架构保持 Cortex-M 全覆盖 + RISC-V(Xtensa) 的可扩展设计，首发围绕 GD32F303VE 验证，AURIX/AVR 等后置。**
3. ~~主推的 Agent 入口？~~ **已定（2026-12-21）：CLI 主入口 + MCP 薄适配 + Skills；不区分首发客户端（客户端中立：凡是有 shell 的 Agent 都走 CLI+Skill）。P0 只做 CLI + Skill，MCP 薄壳（`embedpilot mcp serve`）压到 P1。**详见 `10_实现方式调研_CLI与MCP.md`。
4. ~~**GUI 与调试后端的关系？**~~ **已定（2026-12-24，见 `11` M5）**：GUI 与 CLI 共用 daemon，绝不直连探针。GUI 默认只读订阅事件流与历史证据（不占探针）；GUI 发起主动操作（读现场/运行控制/采样等）经 daemon 会话互斥锁与现有探针租约规则执行——已有会话持租约时复用该会话后端串行操作，GUI 新建独立会话且探针已被占用时明确提示租约冲突（`PROBE_BUSY`/当前持有者），绝不绕过 daemon 另开 GDB Server 抢探针导致断连。

---

## 六、来源（本文结论均来自 `01`–`10`）

- `10_实现方式调研_CLI与MCP.md`：Agent 入口决策（P0 CLI+Skill、P1 MCP 薄适配、客户端中立）
- `08_多探针兼容设计.md`：三类探针能力对比、后端选型、七件事抽象（本文架构/P0 依据）
- `06_调试功能逐项背调.md`：能力矩阵、逐工具细节、实测坑、安全治理分级
- `05_市面工具全景_深度调研补充.md`：六层市场结构、原厂/国产/初创/仪器全景
- `04_EmbedPilot_同类工具与功能调研.md`：MKLink 四件套与设备端采集模式
- `03_工具能力矩阵.md`：发布时间 × 能力覆盖
- 器件资料：GigaDevice《GD32F303xx Datasheet Rev2.2》、Keil 器件页 GD32F303VE（CMSIS Pack：GD32F30x_DFP）
