# EmbedPilot 实现方式调研：对 Agent 用 CLI 还是 MCP

> 日期：2026-12-21
> **问题**：EmbedPilot 把调试能力交给 AI Agent，主入口做成 **CLI** 还是 **MCP server**？（对应 `07` 第五节待拍板第 3 条"主推的 Agent 入口"）
> **结论（2026-12-21 已由主人拍板）**：不二选一。**一个核心 daemon，两张皮：CLI 为主入口、MCP 做薄适配、Skills 做 SOP 层。** P0 首发 `embedpilot` CLI + Skill，不区分客户端（客户端中立）；MCP 薄壳（`embedpilot mcp serve`）压到 P1，复用同一套 daemon RPC。

---

## 〇、一句话结论

> **对"本机有 shell、连着本地探针"的编码 Agent（Claude Code / Codex / Cursor / Copilot agent），CLI 更省上下文、可组合、天然面向文件；对"没有 shell 或要远程/云接入"的客户端，MCP 不可替代。** 嵌入式调试的硬件在本地、输出大、操作长、会话要一致——这些恰好是 CLI 的强项；而 MCP 的价值在跨客户端触达和结构化工具面。所以两者是分工，不是替代。

---

## 一、2026 年的行业共识：从"协议之争"回到"分层"

2026 年 1–3 月出现"CLI 更好，MCP 已死"的争论（Peter Steinberger："Every MCP would be better as a CLI"；Eric Holmes《MCP is dead. Long live the CLI》，2026-02-28；Perplexity CTO 称内部转向 API/CLI）。到年中口径稳定为"**MCP 没死，只是被放错了位置**"：各客户端用「按需加载」压掉 MCP 最大的上下文成本，然后把选择交回给场景。

**官方建议（一手来源）**

| 来源 | 说法 |
|---|---|
| Claude Code 最佳实践（官方文档） | "告诉 Claude Code 在与外部服务交互时使用 CLI 工具，如 `gh`、`aws`、`gcloud`、`sentry-cli`。CLI 工具是与外部服务交互**最省上下文空间**的方式"；没见过的 CLI，让它看 `--help` 就够；"**对于没有 CLI 的系统，可以使用 MCP**" |
| Anthropic《Building agents that reach production systems with MCP》（2026-04） | 成熟集成**三者都提供**：API 作基础、CLI 给本地优先环境、MCP 给云上/无 shell agent；"随着生产 agent 迁往云端，MCP 成为关键层" |
| Anthropic 工程博客：Tool Search Tool（2025-11）、Code execution with MCP（2025-11） | 工具定义撑爆上下文（5 个服务器 58 个工具 ≈ 55K token；见过 134K）；Tool Search 把启动开销从 ~77K 降到 ~8.7K（-85%）；代码执行模式把结果按需读，不当中间产物反复过模型 |
| Cursor《Dynamic context discovery》（2026-01） | 把 MCP 工具描述同步成文件按需读，A/B 测试 token 降 46.9%；长输出一律落文件再读 |
| OpenAI Codex（0.143.0，2026-07 起） | MCP 工具**默认走 tool search**（先搜再用）；自身主循环仍是 AGENTS.md + 本地 shell |
| GitHub Copilot / VS Code | agent mode 单请求最多 128 个工具；Copilot Studio 建议工具数 **25–30 个**以内 |
| MCP 规范 2026-07-28 | 改为**无状态核心**：取消 initialize 握手与 `Mcp-Session-Id`；跨调用状态要由工具**显式发句柄**让模型带着走；列表结果可缓存；新增 Tasks / MCP Apps / 企业授权等扩展 |

**社区筛选标准（可操作）**

1. **agent 运行位置**：与工具共享本机（有 shell、有文件系统）→ CLI；云端/无容器/移动端/Web → MCP。
2. **操作对象**：文件、进程、文本流 → CLI；账户、事件、结构化资源 → MCP。
3. **身份模型**：个人本机凭证 → CLI；逐用户 OAuth / 组织权限 → MCP。
4. **治理**：要按工具审计、限流、撤销 → MCP网关。

**证据要打折**：ScaleKit 的"CLI 100% vs MCP 72%"来自 5 个只读任务、25 次运行（其中 7 次 TCP 超时，且它自己卖 MCP 网关）；Zechner 同一工具双向各跑 30 次得"MCP vs CLI truly is a wash"。**没有通用赢家，只有场景匹配。**

---

## 二、嵌入式调试生态现状（结合 `01`–`06` 文档）

| 产品 | 对 Agent 的暴露方式 | 值得注意的做法 |
|---|---|---|
| MicroKeen MKLink（直接对标） | **Skill + CLI + MCP + Web GUI**，51 个 MCP 工具 | 官方原话："**Skill 告诉 AI 怎么用工具，CLI 和 MCP 负责执行，Web GUI 把结果展示给你**"；设备端连续采集（AI 只说"采 5 秒"，设备采样、存文件、AI 只读摘要） |
| esparagus（ESP32 烧录器，独立开源） | **CLI / Agent Skill / MCP server** 三种接入 | 面向程序的接口设计：NDJSON 事件流、机器可读报告、**稳定退出码**、expect 式串口监视 |
| embedded-debugger-mcp（Rust） | MCP Server + CLI + Skill（双后端 probe-rs/OpenOCD，24 工具） | 单一二进制多入口 |
| SEGGER | SDK / CLI / Automation Socket / MCP + Skills；自己做"连接层"、不自研模型 | 不在产品里绑死 Agent，把能力做成多入口 |
| TRACE32（Lauterbach） | MCP（t32mcp 仅 4 个核心工具 / t32chat）+ DAP + RAG + Skills；另有"一切皆可脚本"路线 | MCP 走**少工具**而非常规泄漏 ERP 级工具清单 |
| TI CCStudio | 2 个 MCP server，但**构建不走 MCP**——写进指引让 agent 用 shell | 承认 shell 对编译/烧录这类长命令更顺手 |
| winIDEA（TASKING） | MCP Server + AI-ready SDK 文档 + Skills；工具"针对 token 效率优化" | token 效率已经是卖点 |
| Silicon Labs Simplicity AI SDK | **5 个 MCP server + Skills + CLI**（工具定位器找 slc、Commander 等 CLI） | MCP 与 CLI 并行 |
| AixProbe（开源远程调试器） | MCP + Web GUI + CLI | 远程那一段靠 MCP |
| Saleae / PPK2 / bench-mcp | 全是 MCP（Saleae 官方 Streamable HTTP `127.0.0.1:10530`） | 仪器侧 MCP 化已经铺开 |

**现状判断**：2026 年的嵌入式竞品几乎人人都有 MCP，但做得最"顺手"的几个都是 **MCP + CLI + Skill** 组合；几乎没谁只用 MCP 或只用 CLI。**单纯"有 MCP"已经不构成优势，token 效率、稳定性、会话一致性和 Skill 里的领域知识才是。**

---

## 三、逐项对比：嵌入式调试的九个约束

| 约束 | CLI | MCP | 对 EmbedPilot 的含义 |
|---|---|---|---|
| **1. 硬件在本机** | 天然本机执行，能直接访问 USB / 串口 / 文件 | 本地 stdio MCP 也本机；远程 MCP 需要转发/中继 | 主场景一定是本机 agent → CLI 与本地 MCP 都行；远程/云是后话 |
| **2. 单探针独占、GUI 共享** | CLI 每次是新进程，**必须经 daemon 持有探针** | MCP server 虽常驻，但 GUI 也要用探针，**还是要仲裁层** | 不论哪张皮，都要**本地 daemon：探针单拥有者 + 租约**。这是真正的地基 |
| **3. 会话与停止代次（stop id）** | 用 `--session`/环境变量 + 每次返回 stop id，模型带着走 | 2026-07-28 规范已取消传输层会话，**明确要求发句柄（handle）让模型传回** | 两种接口都要求**显式会话句柄**——同一套会话模型 |
| **4. 长操作与流式**（`wait_for_stop`、RTT 日志、采 5 秒变量、烧录校验） | 命令可阻塞/后台，输出进文件，agent `tail`、等退出码 | 一次工具调用长时间阻塞；中间输出要过模型上下文，否则得发文件资源 | CLI 更自然；MCP 必须配"返回摘要 + 产物文件路径" |
| **5. 大/二进制输出**（内存 dump、trace 缓冲、采样数组、逻辑分析仪抓取） | `--output <file>` + 重定向，管道 `jq`/`grep` 过滤 | 结果直接回模型会撑爆上下文（Anthropic 和 Cursor 都改走落文件） | 两种接口都要**"大结果必落盘，只回摘要+路径+证据包"**；CLI 转文件零成本 |
| **6. 批处理与组合**（回归测试、复验脚本、多寄存器对比） | shell 管道、脚本、退出码，天然可组合 | 每次调用一次模型推理；代码编排（Code Mode/Programmatic tool calling）仍是实验性 | CLI 明显占优，P2 的回归测试/Run History 会重度依赖 |
| **7. 上下文/token 成本**（EmbedPilot 六层能力轻松 40–60+ 工具） | 模型按需 `--help`，只付用到命令的 token；靠 Skill 渐进披露 | 现代客户端默认 tool search 已缓解，但工具越多、名字越相近越易选错（Anthropic 报告主要失败是选错工具/参数） | CLI 对"工具面大"更宽容；若做 MCP 必须**按意图收窄工具数（~10–15 个）** |
| **8. 安装与跨客户端** | 装一个二进制 + 装 Skill（拷目录），**任何有 shell 的 Agent 通用** | 每个客户端写一份配置（Claude Code `mcp add`、Codex `config.toml`、Cursor/Copilot `mcp.json`…）；无 shell 的客户端只能用 MCP | CLI 首发安装体验最简单；MCP 是触达 Copilot Chat、Claude Desktop、Web/云端客户端与远程实验台的唯一路 |
| **9. 安全治理**（签字限位、确认、白名单、审计） | 限位与确认**必须做在 daemon/核心里**；命令行权限规则只能按前缀粗粒度匹配 | 客户端能按 `mcp__embedpilot__*` 做工具级 allow/deny，有结构化审计 | `06` 结论 5 已定：**只有强制在调用路径上的限位才挡得住 Agent**——所以治理做在核心层，两种皮自动享受；MCP 额外多一层客户端侧工具级权限 |

---

## 四、建议方案：一个核心、两张皮、一层 Skill

```
        Agent（Claude Code / Codex / Cursor / Copilot / 云端）
          │ 主：shell 调 CLI                    │ 备：MCP 工具调用
          ▼                                     ▼
   embedpilot CLI（--json / 退出码 / 落盘）   embedpilot mcp serve（~12–15 个意图级工具）
          └──────────────┬──────────────────────┘
                         ▼
             本地 daemon（单实例，Unix socket / localhost）
   探针仲裁（单拥有者+租约）· 会话/stop id · 证据包 · 安全限位 · 产物文件
          │                         │
   后端适配器（probe-rs / OpenOCD / J-Link SDK / 仪器…）   Web GUI（同一 RPC）
```

**1）CLI（主入口，P0 必须）**——面向 Agent 的命令行，按"给程序用"设计：
- 子命令按用户意图组织：`doctor`（一键自检）、`connect`、`build`/`flash`、`run`/`halt`/`step`、`state`（寄存器/内存/栈/变量/SVD 外设）、`diagnose`（故障解码+排序假设）、`rtt`/`logs`、`sample`（变量采集）、`break`（断点/观察点）等。
- `--json` 输出机器可读结果；**稳定退出码**分层（0 成功 / 1 用法错 / 2 调试器或目标错误 / 3 超时 / 4 被安全策略拒绝…），错误带**机器可读分类 + 安全恢复动作**（`06` 背调里的 McuBuddy 做法）。
- **默认大结果落盘**：返回 `{summary, evidence_id, file}`，不把内存 dump / 采样数组塞进对话。
- 长操作 `--events ndjson` 流式事件 + `--timeout`；`--session <id>` 或环境变量 `EMBEDPILOT_SESSION` 显式传会话句柄，每个结果带 `stop_id`。
- `--help` 写全（Agent 靠它自学）；另配 `--dry-run` / 确认参数供安全门使用。
- 自动拉起/连接 daemon，用户无需手动起服务。

**2）MCP（薄适配，P1）**——同一二进制的子命令 `embedpilot mcp serve`（stdio 本地，后续可 Streamable HTTP 供远程/云）：
- 工具**按意图收窄到 ~12–15 个**（如 `embedpilot_selfcheck`、`embedpilot_flash`、`embedpilot_run_control`、`embedpilot_get_state`、`embedpilot_diagnose_fault`、`embedpilot_read_logs`、`embedpilot_sample_variables`…），**不是** 子命令 1:1 铺开成 50+ 工具。
- 每个工具返回**证据包 + 摘要 + 产物文件路径**，错误结构同 CLI；显式 `session`/`stop_id` 参数（符合 2026-07-28 无状态规范）。
- 定位：服务无 shell / 图形客户端 / 远程实验台 / 未来云端 Agent；以及给"工具级权限"留接口。
- 不做的事：不另起一套业务逻辑、不绕过 daemon 直连探针。

**3）Skills（SOP 层，P0 必须）**：`skills/embedpilot/SKILL.md` + 参考文档
- 内容：完整闭环怎么走（编译→烧录→确认运行→观察→定位→修复→复验）、何时用哪个命令、RTT 丢数据/断点不命中/超时怎么处理、安全确认怎么配合、变量曲线怎么从符号文件选变量。
- 安装：`embedpilot skill install`（一条命令写入客户端的 skills 目录）——即 `07` 里"一句话安装（MKLink Skill 模式）"。
- 与 CLI/MCP 组合而非替代：Skill 告诉 AI 怎么用工具，CLI 和 MCP 负责执行，Web GUI 展示结果。

**4）SDK/库**：Rust 核心库独立可用（后端适配器、单元测试、未来 Python/TS 绑定），三种入口都是它的薄封装。

**实施顺序（已拍板）**
- P0：daemon（仲裁/会话/证据包/安全门）+ 后端适配器 + **CLI** + **Skill** + Web GUI。用 CLI + Skill 先验证"零人肉 relay 四类任务"。
- P1：把 daemon RPC 暴露为 `embedpilot mcp serve`（工作量小，只是映射），补远程/HTTP 以触达无 shell / 远程 / 云端客户端。

**反模式（明确避开）**
- 一个子命令/API 端点对应一个 MCP 工具（51 工具式铺开）→ 选错工具 + 上下文膨胀。
- 大结果直接作为工具返回值 / 终端 stdout 灌进对话。
- 把安全限位、会话一致性做在 CLI 或 MCP 任意一层里 → 应统一做在 daemon/核心，两个入口共用。
- CLI 与 MCP 各自直连探针 → 抢探针、丢会话；必须单拥有者 daemon。

---

## 五、已拍板（2026-12-21）

1. **路线**：采纳 **CLI 主入口 + MCP 薄适配 + Skills**。
2. **MCP 薄壳时点**：**压到 P1**；P0 只做 CLI + Skill，先跑通闭环。
3. **首发客户端**：**不区分**——客户端中立，凡是有 shell 的 Agent（Claude Code / Codex / Cursor / Copilot agent 等）统一走 CLI + Skill，不为单个客户端做特化。
4. 以上已同步写入 `07_EmbedPilot_产品定义与落地规划.md` 第三节架构、第四节 P0/P1 与第五节决策 #3。

---

## 六、来源

**外部（2026-12-21 检索）**
- Claude Code 最佳实践（官方文档，CLI 工具 / MCP / Hooks 章节）：https://code.claude.com/docs/zh-CN/best-practices
- Anthropic《Building agents that reach production systems with MCP》（2026-04-22）：https://claude.com/de/blog/building-agents-that-reach-production-systems-with-mcp
- Anthropic Engineering《Introducing advanced tool use for Claude》（Tool Search Tool 等，2025-11-24）：https://www.anthropic.com/engineering/advanced-tool-use
- Anthropic Engineering《Code execution with MCP》（2025-11-04）：https://www.anthropic.com/engineering/code-execution-with-mcp
- Cursor《Dynamic context discovery》（2026-01）：https://cursor.com/blog/dynamic-context-discovery
- MCP 规范 2026-07-28 发布说明：https://blog.modelcontextprotocol.io/posts/2026-07-28/
- OpenAI Codex MCP 文档：https://developers.openai.com/codex/mcp
- 社区汇编《MCP or a CLI?》（Bitsy Wiki，含 Holmes/Steinberger/Zechner/ScaleKit 之争与日期）：https://wiki.bitsy.services/wiki/ai/mcp/mcp-or-cli
- Claude Code 手册《MCP, CLI or Skill?》（场景选型表）：https://joeyyu23.github.io/claude-code-handbook/en/book2-advanced/11-mcp-cli-or-skill

**内部**
- `docs/01` 行业趋势与 MCP 事实标准；`docs/03` 工具能力矩阵；`docs/04` MKLink 四件套与 esparagus；`docs/05` 市面全景；`docs/06` 逐项背调（安全治理三档）；`docs/07` 产品定义与路线；`docs/08`/`09` 探针与调试器接入设计。
