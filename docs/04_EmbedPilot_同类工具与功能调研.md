# EmbedPilot 同类工具与功能调研（聚焦"AI 的硬件手"）

> 调研日期：2026-11-26
> 定位前提：EmbedPilot 要给 AI 提供访问硬件的"手"，让 `改代码 → 编译 → 烧录 → 运行 → 读证据 → 判断 → 再改` 形成闭环；解决当前 AI 只能写代码、贴 log / 读 log、判断与 relay 全靠人工的问题。
> 配套文档：`01_...现状与趋势调研.md`、`02_...发布时间与版本清单.md`、`03_...工具能力矩阵.md`

---

## 〇、一句话结论

**这个赛道已经相当拥挤，而且分成明显的层次。** 市面上已经有大量工具在给 AI 装"手"：从只做编译/烧录的工具链 MCP，到能读寄存器/断点/RTT 的探针 MCP，到能操作示波器/逻辑分析仪/电源/功耗仪的仪器 MCP，再到厂商级完整闭环 Agent。其中 **jlink-mcp 的口号就是 "Give AI hands to touch silicon"**，BugBuster 自称给 AI"电子眼睛和电子双手"——与 EmbedPilot 的定位撞得很近。真正的空白不在"有没有手"，而在**跨厂商中立、证据可信度、主动激励与仪器融合、安全边界**。

---

## 一、"手"的分层模型（竞品全景）

| 层级 | 能力 | 代表工具 |
|---|---|---|
| **L0 工具链动作** | 编译、烧录、串口、清工程、目标设置 | ESP-IDF Tools MCP、esparagus、PlatformIO MCP、PIO Agent |
| **L1 探针控制** | 寄存器/内存读写、断点、单步、复位、Flash 擦写校验、RTT/SWO/UART、HardFault 解码 | jlink-mcp、embedded-debugger-mcp、stm32-gdb-mcp、dbgprobe-mcp、McuBuddy、JLink MCP Server |
| **L2 符号级理解** | 解析 MAP/LST/ELF/DWARF，把裸地址 `0x80001234` 变成 `g_bootConfig.timeout`；SVD 位域解码 | AURIX MCP Server、winIDEA/TRACE32 符号能力、McuBuddy |
| **L3 仪器级** | 示波器、逻辑分析仪、波形发生器、电源、万用表、功耗分析、I²C/SPI/UART 总线事务 | BugBuster、Digilent Discovery MCP、dwf-mcp-server、Analog Discovery MCP |
| **L4 主动激励** | 按键/触摸注入、DAC 模拟传感器、输出电流/电压、改传感器输入、按虚拟按钮 | Espressif VibeCoding、BugBuster、LoopHIL、EmbedGym |
| **L5 完整闭环编排** | 把 L0–L4 串成自主迭代；带领域知识与执行策略 | Embedder、GD32 DevSuite、TASKING winIDEA AI Kit、Lauterbach TRACE32 AI、SEGGER 生态、NXP、AMD Ross、Silicon Labs |
| **L6 现场/云侧** | 部署后异常自动上报、core dump + trace 云端诊断 | Percepio DevAlert / Detect |

> 关键洞察：**L1 层已经高度商品化（一堆开源 MCP 都能做），L2/L3/L4 是差异化点，L5 是厂商必争之地，L6 是另一条赛道。**

---

## 二、高对标工具逐项拆解

### 2.1 jlink-mcp（Klievan）—— 口号直接撞车

- 定位原文：**"Give AI hands to touch silicon — an MCP server for SEGGER J-Link, OpenOCD and Black Magic probes. Flash, halt, step, stream RTT logs and decode ARM Cortex-M faults."**
- 时间：仓库 2026-04 建，v0.7.0 **2026-08-28**，最后提交 10-26，48 个工具，~45 stars。
- "手"的能力：
  - **工作流工具**：`start_debug_session`（一键启动 GDB server + 连 RTT + 返回启动日志）、`snapshot`（一次抓完整设备状态：寄存器、故障状态、栈 dump、RTT 输出）、`diagnose_crash`（自动读并解码 CFSR/HFSR/MMFAR/BFAR + 异常栈帧）
  - 设备发现：`list_devices`（扫探针）、`search_devices`（搜 J-Link 支持的 9800 个芯片，按型号/厂商/内核）、`set_device`、`set_serial_number`（多探针）
  - 执行控制：`halt` / `resume` / `reset`（停在复位向量）/ `step` / 断点
  - 内存寄存器：`read_memory` / `write_memory`（32 位）/ `read_registers` / `read_register`
  - **SVD 语义化**：`list_peripherals`、`read_peripheral`（读并**按位域名称解码**）、`decode_register`、`set_svd_path`
  - RTT：按 level / module / regex 过滤，去 ANSI，Zephyr log 解析
  - GDB server 管理；多后端 J-Link / OpenOCD / Black Magic Probe
  - `check_setup`：一次调用告诉 Agent 缺什么（探针软件 OK / probe 未连接 / 未设目标 / 未载 SVD）
- 分发：Claude Code plugin marketplace、VS Code 扩展、npm `npx -y jlink-mcp`、Nix flake；带 `embedded-debugging` skill 防止 Agent 瞎猜硬件。
- 安全审计提示：第三方扫描发现依赖含 5 个高危漏洞、存在未披露的网络调用（`kb.segger.com` 静态信号）、多个 `child_process` 执行面——**说明"能动手"的工具本身也需要被审计**。

### 2.2 BugBuster（开源硬件仪器）—— 概念最贴近"电子手"

- 时间：2026-08 已有公开报道；AGPL-3.0；`github.com/lollokara/BugBuster`
- 定位：**"可以交给 AI 使用的台式仪器"**，给 AI 一双"电子眼睛"和"电子双手"；**112 个 MCP 工具**。
- 硬件：ESP32-S3 主板 + 扩展 HAT：
  - 4 通道 24 位 ADC（0–12V 电压、4–20mA 电流环、电阻、RTD、PT100/1000），4.8kSPS/通道
  - **4 通道 16 位 DAC**（0–11V / ±12V / 0–25mA）——可**主动模拟传感器**给被测系统
  - 低频波形发生器 0.01–100Hz
  - 12 路电平转换 DIO（VLOGIC 1.8–5.0V），I²C/SPI/UART 路由
  - USB PD 5–20V 供电 + 可调电源轨 3–15V + 4 路电子保险丝
  - 板载 MicroPython，可脱离电脑跑测试脚本
  - **Logic Analyzer HAT**（RP2040）：4 通道 1MHz 实时流 / 单通道 125MHz 离线、硬件触发；同时是 **CMSIS-DAP v2 SWD 探针**（配 OpenOCD/pyOCD/probe-rs）+ 独立目标串口
  - **Power Profiler Pro HAT**（ESP32-P4/C6）：nA–3A 电流、四线开尔文、0–20V/2.5A 可编程电源、本地 DSP（功率/能量/电荷/RMS/Welch FFT）
- AI 工作流：读设备状态 → 自检（电源轨/保险丝）→ 配 IO → 读数/采集 → 据结果决定下一步 → 输出操作后再查故障状态 → 带测量依据的结论。预设流程：未知设备非侵入识别、单通道信号测量、SWD 烧录、自动电源循环可靠性测试。
- **安全边界做在工具层和固件层**（很值得借鉴）：
  - MUX 互斥（一个 IO 不能同时模拟+数字）
  - 输出自动启用电子保险丝
  - 电流默认上限 8mA，要 25mA 必须显式传参
  - >12V 电源必须二次确认
  - 直接操作 MUX/底层寄存器需显式声明理解风险
  - 电源轨可由配置文件锁定，AI 不能改
  - 每次驱动输出后自动查保险丝和 Power Good 并回传警告
- 边界诚实：不替代高带宽示波器（ADC 4.8kSPS、逻辑 1MHz 实时、125MHz 仅离线、波形 100Hz 上限）。

### 2.3 GD32 DevSuite AI-Assisted —— 国内厂商的"硬件直控"

- 时间：**2026-10-29** 上架 VS Code；CSDN 实测 2026-11-03。
- 内置 `mcudeva-mcp` / `mcudeva-serial-mcp` 两个 MCP Server，**9 项标准工具**：按芯片型号挂载 SDK、CMake+Ninja 构建（500 文件约 1 分钟）、固件下载、GDB 断点/单步/变量、现场抓取（寄存器/堆栈/外设）、探针与芯片自动扫描、芯片擦除/复位、串口采集。
- 亮点案例：LVGL V9.5 移植触发 HardFault，AI **自动抓寄存器→定位动态内存越界→修复验证约 10 分钟**；ADC 白屏死循环 10 分钟定位-修复-验证；8KB SRAM（GD32E235）场景固件回读逐字节校验。
- 设计取舍：外设配置走 GD32 Nexus 图形面板（`.gdc` 文件），**AI 只碰"意图层"，寄存器值由工具生成**，从源头避免引脚冲突/时钟树错误——与 BugBuster 的"安全在工具层"同思路。
- 模型中立：Cline / Copilot / Claude Code / Codex 都能接。
- 适合"Ninja 构建速度 = Agent 迭代频率上限"的洞察：一次会话跑十几次"改-编-烧-测"，每次省 30 秒就是 5 分钟。

### 2.4 AURIX MCP Server（英飞凌社区）—— 符号级闭环的范本

- 时间：社区帖 **2026-06-12**；基于 FastMCP 的 Python 服务，**19 个工具**；支持 TC2x/TC3x（TC4x 不支持）。
- 硬件 13 个：`wiggle_list/info/status`（设备/信息/状态）、`wiggle_erase/write/read`（DFlash）、`wiggle_pflash`（PFlash 整片擦写校验）、`wiggle_reg/dump/poke/search/compare`、`wiggle_reset`。
- 编译产物 6 个：`build_project`（结构化回传 errors/warnings）、`reload_parsers`、`parse_symbols`（TASKING MAP / GCC LST）、`parse_elf`（DWARF）、`lookup_symbol`（MAP+ELF 联合查）、`lookup_address`（地址反查最近符号 + MDF 地址空间翻译）。
- **质变点**：从"地址级"升到"符号级"。AI 不再读 `0x80001234 = 0xFF` 猜含义，而是读 `g_bootConfig.timeout = 255` 并知道定义在 `bootloader.c:42`、单位 ms。
- SVD 驱动不硬编码寄存器：地址/位域全部从 SVD JSON 加载；自动从 SVD 生成 8 个芯片的 RegisterDefs（~290MB、4251+ 寄存器、27971+ 字段）。
- 结构化 JSON 输出（status/code/message/fields）而非人类可读终端文本——"对 LLM 来说解析终端文字是噩梦"。
- 五个完整闭环场景：烧写+自动验证（失败自动读 Flash 状态寄存器解码 PVER/EVER/...）、DFlash 数据比对、寄存器级排查（D0BUSY/SQER 定位擦除超时）、编译→符号查询→符号级调试、改参数→编译→烧写→复位→符号级检查。

### 2.5 Espressif VibeCoding + ESP-IDF Tools MCP —— 主动激励的范本

- 时间：ESP-IDF v6.0 / Tools MCP **2026-04-28**；Documentation MCP 2026-04-08；esparagus 2026-08-01；VibeCoding 报道 2026-11-10。
- ESP-IDF Tools MCP（`idf.py mcp-server`，本地 stdio）4 工具 + 3 资源：`set_target` / `build_project` / `flash_project(port)` / `clean_project`；资源 `project://config`、`project://status`、`project://devices`。
- esparagus：Rust 写的 ESP32 烧录器，面向程序而非人类的可观测层（NDJSON 事件、机器可读报告、稳定退出码、带崩溃检测的 expect 式串口监视器），三种接入：CLI / Agent Skill / MCP server。
- **VibeCoding 的"手"最有价值的部分**：把**固件烧录、设备控制、触摸/按键输入注入、UI 标准读取、性能指标、崩溃报错信息**统一封装成可调用接口。标准循环：改代码→编译→烧录→触发运行→读日志/传感器/状态→判断→再改。
- 配套：BSP/SDK/原理图/参考工程/手册整理成 Agent 可读格式；ESP-GSP 编译期 UI 框架（JSON 描述界面→编译校验→PC 模拟器预览→再烧硬件），把试错从"烧一次等几十秒"降到改 JSON。
- 实测对比：ChatCoding 调试光敏传感器试错约 2 小时；VibeCoding（Claude Code + BSP 源码）读驱动源码 + EEPROM 识别信息，**7 分钟一次成功**——差距在信息完整度而非模型智商。
- 边界：无法消除 Bug；强时序场景（FOC、高速闭环、SLAM）仍需人把关。

### 2.6 其他 L1 开源 MCP（能力高度同质）

| 工具 | 时间 | 工具数 | 特点 |
|---|---|---|---|
| **embedded-debugger-mcp** | v0.3.0 2026-07-16 | 24 | 双后端 probe-rs/OpenOCD；`diagnose_fault`/`unwind_exception` **只给结构化证据、不下根因结论**；Flash 擦除默认禁用；真实 ESP32-S3 验证 |
| **stm32-gdb-mcp** | 2026-06 建库，10-24 提交 | 120 | GDB+OpenOCD/ST-Link/J-Link；HardFault 上下文重建与栈分析、FreeRTOS、RTT/SWO、`run_scenario` 回放、AcceptanceSpec→硅验证闭环、KiCad 网表导入；返回已解码结构化证据 |
| **dbgprobe-mcp-server** | 2026 | 16 | J-Link 优先（OpenOCD/pyOCD 计划中）；有状态、多探针多会话；工具名后端无关 |
| **McuBuddy** | 2026-08-31 | — | 探针 + Keil MDK 工程 + ELF/DWARF + CPU/内存 + SVD + UART/RTT + FreeRTOS + Flash + GDB server |
| **jlink_mcp**（cyj0920） | 2026 | 41 | Python/PyPI；8/16/32 位内存访问、SVD 位域解析、智能芯片名匹配、GDB server、插件式器件补丁 |
| **AI Debug Agent**（shjqwert） | 2026-08-31 | — | PC 侧框架：RTT 帧采集、事件持久化、故障检测、MCP bridge、streamable-http |
| **flashprobe-mcp** | 2026-08-31 | — | probe-rs + espflash 后端，烧录与监控 |
| **PlatformIO / PIO Agent** | 2026 | — | build/inspect/flash/monitor，带 policy-controlled tools；PlatformIO 另有 crash decoding、size reports |
| **Serial MCP Server** | 2026 | — | 串口列表/连接/收发 |
| **ChipLab / Chiplab MCP** | 2026 | — | 虚拟硬件上跑/构建/验证固件 + 硬件知识语料 |

### 2.7 仪器级 MCP（L3）

- **Digilent Discovery MCP Server**（`molejar/discovery_mcp`，Go + DWF SDK，MIT，44 工具）：把示波器、波形发生器、逻辑分析仪、电源、万用表、UART/SPI/I2C 暴露为 MCP 工具；支持 Analog Discovery 2/3、Digital Discovery、ADP3X50/5250；stdio / SSE / HTTP 三种传输。
- **dwf-mcp-server**（`kenosinc/dwf-mcp-server`，Python + dwfpy，Docker 化）：示波器波形捕获、AWG、逻辑分析。
- **analog-discovery-mcp-server**（`jscatena88`）：示波器、电压表、波形发生器、电源、系统监控、静态 DIO、图案发生器、逻辑分析仪、UART、SPI 主、I²C 主/嗅探、频谱/网络/阻抗分析；带 JTAG/SWD 扫描与 I²C 总线检查的硬件 smoke test。

---

## 三、关键竞争发现

1. **概念撞车已经发生**：jlink-mcp = "Give AI hands to touch silicon"；BugBuster = "电子眼睛和电子双手"。EmbedPilot 的传播需要更精确的差异化词（例如"跨生态的闭环调试编排层"）。
2. **协议开放 ≠ 生态互通**：MCP 是开放标准，但每家的 server 只连自家工具（AMD→Vivado/Vitis、Silicon Labs→Simplicity Studio、NXP→S32 DS、乐鑫→ESP-IDF）。用了谁的芯片基本只能用谁的 MCP，skill 和知识库积累迁移成本高。**"跨厂商中立"是最明显的空白。**
3. **安全边界从 prompt 下沉到工具/固件层**：BugBuster（MUX 互斥、保险丝、8mA 默认、>12V 二次确认、电源轨锁定、操作后故障检查）、Lauterbach 三档执行策略、GD32 Nexus 图形配置层、stm32-gdb-mcp 默认禁 Flash 擦除。AI Agent 操作真实硬件，安全不能靠模型"自觉"。
4. **两种证据哲学并存**：`embedded-debugger-mcp` 坚持"只给原始证据、不下根因结论"；`jlink-mcp diagnose_crash` / GD32 HardFault 自动定位则直接给结论。前者可信、后者好用——如何兼顾是可设计的差异点。
5. **符号级理解是质变点**（AURIX MCP Server 已做到）：裸地址→符号名 + SVD 位域解码 + 源码位置，让 AI 在语义层推理。
6. **L3/L4 仍分散**：仪器 MCP（BugBuster、Digilent）与探针 MCP（jlink-mcp 等）基本各做各的；把"抓波形/测功耗/改传感器"和"断点/寄存器/符号"**放进同一个闭环**的工具很少——LoopHIL、EmbedGym 是研究形态，商业产品尚未打通。
7. **顶层玩家版图**（据横评）：AMD Ross（正式发布、月度更新、气隙部署）、Silicon Labs Simplicity AI SDK（公开 beta、无线 IoT）、NXP（实验性 beta）、Embedder（商用、真机闭环最强、有隐私争议）、TASKING（早期用户、MISRA-C 合规）。
8. **构建速度是迭代频率的上限**：Agent 一次会话跑十几次循环，编译/烧录速度直接决定闭环效率（GD32 用 Ninja 并行 500 文件约 1 分钟）。

---

## 四、对 EmbedPilot 的差异化建议

| 方向 | 依据 | 可做的切入点 |
|---|---|---|
| **跨厂商 / 跨探针中立层** | 各家 MCP 只连自家工具，迁移成本高 | 统一抽象探针与芯片，屏蔽 J-Link/ST-Link/OpenOCD/probe-rs 差异，一套 skill 跨芯片复用 |
| **证据链 + 可信度** | 73% 使用者见过"会变砖"的建议；两种证据哲学并存 | 所有结论附带可回溯的证据包（寄存器位域、栈、trace、测量值），并标注置信度与未验证项 |
| **闭环编排 + 主动激励** | L3/L4 分散；EmbedGym/LoopHIL 证明主动激励才有效 | 把按键/触摸注入、DAC 模拟传感器、电源循环纳入同一编排，而不只是读 log |
| **符号级 + 源码级理解** | AURIX 已验证质变 | MAP/ELF/DWARF + SVD 位域 + 源码行，让 AI 在语义层而非地址层工作 |
| **工具层安全边界** | BugBuster/Lauterbach 已建立范式 | 危险操作分级、默认拒绝、二次确认、操作后状态回读、电源轨锁定 |
| **不绑定 Agent** | 主流都做模型中立 | MCP + Skill 双形态，兼容 Claude Code / Codex / Cursor / VS Code |

---

## 五、直接对标产品：MicroKeen MKLink（用户指定重点）

> 来源：`microkeenai.com/docs/mklink/overview/`、`mklink-vs-jlink/`、`embedded-ai/overview/`、`getting-started/skill/`、`observation/superwatch/`，以及 `skillsMP` 上的 SKILL.md 预览。
> 这是**与 EmbedPilot 定位最接近的国产产品**：硬件探针 + AI Skill + CLI + MCP + Web GUI 一体化。

### 5.1 产品形态

- **MKLink** 是 MicroKeen 推出的**调试下载器硬件**（不是纯软件），基于 DAPLink / CMSIS-DAP 体系，**不冒充 J-Link 身份**，用自有配套工具。
- 型号：**V3**（在线调试 + 独立脱机下载 + 板载存储 + 目标电压跟随 + 按键触发）；**V4**（再加显示、RS485、功率监测、更大存储、可选 Python 脱机脚本）。V4 售价 **358 元含线材**。
- 支持芯片：所有 **Arm Cortex-M**（M0/M0+/M3/M4/M7/M23/M33/M55/M85 等）+ **先楫 HPM 全系列**（HPM 走设备端 ROM API，不加载 FLM）。
- 覆盖研发→小批量→售后全生命周期：IDE 下载单步、在线/脱机烧录、RTT、SuperWatch、RTOS Trace、HardFault、串口/Modbus、YModem 升级。

### 5.2 AI 接入的四件套（最值得借鉴的架构）

> 官方原话：**"Skill 告诉 AI 怎么用工具，CLI 和 MCP 负责执行，Web GUI 把结果展示给你。"**

| 组件 | 角色 |
|---|---|
| **MKLink Skill**（`Mklink-AI-Probe`） | 告诉 AI 如何按工程选择操作方式；必须安装完整 Skill（不能只复制 SKILL.md），含 Web GUI、MCP 与全部依赖及自检 |
| **CLI** | AI 执行设备操作的一种入口（无 MCP 的客户端也能用） |
| **MCP** | AI 客户端直接调用设备工具的另一种入口 |
| **Web GUI** | 给人看曲线、发命令、查内存、手动烧录；**AI 与 GUI 共享同一工程但不能同时占用同一探针** |

安装方式：把仓库（`github.com/Aladdin-Wang/Mklink-AI-Probe` 或 Gitee）交给 AI，让其安装完整 Skill 并跑依赖导入检查、Skill 自检、MKLink 自检、`web-entry install --quick-launch`。支持 Claude Code / OpenAI 等客户端，有 Claude/Gemini 的 AGENTS.md/CLAUDE.md/GEMINI.md 配置。

### 5.3 AI 能调用的硬件能力（可直接对照 EmbedPilot）

- 编译、下载、校验、运行检查（读系统节拍与任务计数确认程序在跑）
- **RTT 命令行**：不占 UART 引脚，向板子发命令并解释返回；`capture_rtt` 的 pattern 是 1–256 字节字面子串（非正则）
- **变量/内存/寄存器**：Memory 查 RAM、外设与 Fault 寄存器；AXF/ELF 符号查找
- **SuperWatch**：从 AXF/ELF 找变量，经调试口连续读取并画曲线；四档 4/10/20/30 MHz；多通道、A/B 光标、触发、数组观察、CSV/PNG 导出。实测单变量 **193,449 次/秒**（20 秒测约 20.17 万次/秒）、4 变量 32,213 组/秒、连续 RAM 1,061.556 KiB/s。内置 **PikaPython** 把连续读取封装成**设备端采集任务**——"把这几个变量连续采 5 秒，保存数据，帮我看看周期和相位"一次交代即可。
- **HardFault / RISC-V Trap**：保存寄存器与异常栈，结合源码定位
- **RTOS Trace / SystemView**：任务、ISR、CPU 占用与时间线
- **VOFA+ / JustFloat**：第三方上位机曲线
- **脱机烧录任务**：固件+FLM+脚本部署到设备，按键/机台触发，记录固件摘要/脚本版本/器件型号/结果；多镜像按序烧 BootLoader/参数区/应用

### 5.4 关键差异化：设备端连续采集，减少 tool round-trip

官方对比表（AI 处理方式）：

| 工作方式 | AI 需要处理什么 | 数据怎样进入分析 |
|---|---|---|
| 围绕单次读内存临时编排 | 安排重复读取、解析返回值、拼接时序 | 易产生大量调用记录与原始文本 |
| **MKLink 配套连续采集** | 指定变量、周期、时长，检查结果 | 连续数据保存成文件，按需读取分析 |

> 价值：**少一些工具往返、少一些原始文本，把上下文留给问题本身**，降低编排复杂度并节省 token。这对 EmbedPilot 是直接可借鉴的架构思想——**把高频重复操作下沉到设备端，AI 只做"定义任务 + 分析结果"**。

### 5.5 安全边界（写进 Skill 的硬约束，极具参考价值）

- **人工确认**：写 Flash、写 RAM、复位、改变控制参数前，由工程师确认目标、范围和停止条件。
- **参数越界拒绝**：V4 通道 0~2，搜索窗口 0~65536 字节且不得越出已知目标 RAM；让工具拒绝越界参数，**不得改用原始命令绕过**，也不得对失败的启动循环重试。
- **传输限制**：`rtt_write` 单次最多 256 UTF-8 字节，超限不得自动拆分；文件/日志走 YMODEM/串口专用传输，禁止拆分绕过；输入不得包含或跨调用拼接探针保留串 `RTTView.stop()`。
- **超时恢复**：超时后只调用一次 `device_status`，随后结束旧会话并**只执行一次** `disconnect → connect`；任一步失败即停止并请用户重新拔插，禁止自动重试、循环 stop、`reboot_probe`。
- **符号解析**：默认内置 pyelftools；只有用户明确指定 `elf_backend=external` 才调用外部 readelf/addr2line。
- **未知 MCU**：先 `detect_mcu_profile` / `mcu-detect`，不能改成 `custom` 绕过匹配；多个内部算法候选请用户选，缺算法则停止并说明所需 Pack。
- **HPM**：只用设备端 ROM API，不找 Pack、不加载 FLM、不追加通用 SWD reset；须传 `.bin`、精确 `target_part`、`base_address` 与 `board` 或四字 `hpm_flash_cfg`。
- **供电**：`set_power_on` 每次先确认 1800/3300/5000 mV 并传 `confirm_user=True`；5000 mV 还须确认供电路径与负载耐压并传 `confirm_5v=True`。
- **加锁/解锁**：先 `security_status`，只有 `supported:true` 的精确型号才可继续；不支持必须停止，禁止改通用型号绕过白名单；加锁须提供刚校验通过的完整固件。

### 5.6 对 EmbedPilot 的直接影响

1. **定位撞车程度最高**：同样是"给 AI 装手"，且已做成"硬件 + 四件套 + Web GUI"的完整商品，价格 358 元。
2. **可借鉴的架构**：Skill（领域知识）+ CLI/MCP（执行）+ 人工可视化（GUI 看结果）三层分离；高频采样下沉设备端。
3. **可借鉴的安全设计**：把越界拒绝、二次确认、禁止绕过、超时恢复次数上限写进 Skill 硬约束，而不是只靠 prompt 劝告。
4. **可差异化点**：MKLink 绑定自家硬件与 Cortex-M/HPM；EmbedPilot 可做**跨探针中立的软件层**（兼容 J-Link/ST-Link/OpenOCD/probe-rs），不绑定特定硬件，或聚焦 MKLink 未覆盖的芯片/仪器/主动激励。

---

## 六、来源

- MicroKeen 官方文档：`microkeenai.com/docs/mklink/overview/`、`mklink-vs-jlink/`、`embedded-ai/overview/`、`embedded-ai/getting-started/skill/`、`embedded-ai/getting-started/interfaces/`、`mklink/observation/superwatch/`
- `github.com/Aladdin-Wang/Mklink-AI-Probe`（Gitee 镜像）；skillsMP / Cult of Claude 的 SKILL.md 预览
- 硅基部落《VibeCoding真机闭环：电脑Agent操控硬件》2026-11-10
- CSDN / 兆易创新《GD32 DevSuite AI-Assisted 发布公告》2026-10-29；实测 2026-11-03
- 英飞凌开发者社区《讓AI直接操作晶片：AURIX™ MCP Server 實踐》2026-06-12
- 今日头条《AI终于可以自己测电路了？看这款开源仪器BugBuster如何工作？》2026-08-16；`github.com/lollokara/BugBuster`
- 乐鑫开发者门户：ESP-IDF Tools Local MCP Server（2026-04-28）、Documentation MCP（2026-04-08）、esparagus（2026-08-01）、ESP-IDF v6.0 发布公告
- `github.com/Klievan/jlink-mcp`（v0.7.0 2026-08-28）、M8ven / Clelp / LobeHub 目录页
- `github.com/Adancurusul/embedded-debugger-mcp`、`github.com/Zeraissh/stm32-gdb-mcp`
- `github.com/molejar/discovery_mcp`、`github.com/kenosinc/dwf-mcp-server`、`github.com/jscatena88/analog-discovery-mcp-server`
- AllMCPs "Embedded System MCP servers" 分类页（62 个）、LobeHub MCP 市场
- 火龙果软件《AI 开始自己烧板子：嵌入式工具链正在被重写》（五家横评）
