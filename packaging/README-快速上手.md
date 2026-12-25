# EmbedPilot 绿色包快速上手

本压缩包为 Windows x86_64 绿色便携版，**解压即用，无需安装 Rust**。

压缩包内容：
- `embedpilot.exe`：CLI 主程序（内嵌 Web GUI 与 AI Agent Skill，单文件即可运行）。
- `README.md`：本说明。
- `docs/用户指南与实战教程.md`：从零跑通、HardFault 定位、RTT/串口、采样、五种 RTOS 实战教程。
- `examples-rtos-README.md`：五种 RTOS 自备测试固件说明（供参考）。
- `skills/embedpilot/`：AI Skill 源文件副本（便于审阅或手动拷贝；`skill install` 使用的是二进制内嵌副本，不依赖外部目录）。
- `THIRD_PARTY_LICENSES.md`：Rust 依赖与第三方 RTOS 许可证汇总。
- `LICENSE`（如有）：项目许可证（由项目 owner 在正式发布时提供）。

## 1. 可选：一条命令初始化 PATH 与 Skill

先预览（默认 dry-run 只读，不修改注册表也不写磁盘）：

```powershell
.\embedpilot.exe setup
.\embedpilot.exe setup --json
```

确认无误后真正执行（把当前目录加入用户级 `HKCU\Environment\Path` 并把 Skill 安装到已存在的客户端目录）：

```powershell
.\embedpilot.exe setup --apply --add-to-path --install-skill
```

- 用户级 PATH **不需要管理员权限**，绝不修改系统 `HKLM` PATH。
- **已打开的终端不会自动继承新 PATH，请新开一个终端**再直接运行 `embedpilot --version`。
- 只想安装 Skill 到指定目录（如某个项目的 `.claude/skills`）：

```powershell
.\embedpilot.exe skill install --dir path/to/project/.claude/skills
# 或者省略 --dir，按优先级检测已存在的客户端目录：
.\embedpilot.exe skill install
```

## 2. 探针驱动与外部工具准备（不自动切 WinUSB）

EmbedPilot **绝不会自动执行 Zadig / pnputil 或把 J-Link 驱动替换为 WinUSB**。

### J-Link 用户
请在目标电脑上自行安装 SEGGER 官方 **J-Link Software and Documentation Pack**（保留官方驱动即可）：
- `jlink-gdb-server` 后端使用官方 `JLinkGDBServerCL.exe` 提供 GDB RSP 调试服务。
- `flash` / `erase` 烧录协调使用官方 `JLink.exe`（J-Link Commander）。
- 查找顺序：环境变量 `EMBEDPILOT_JLINK_GDB_SERVER`（指向 `JLinkGDBServerCL.exe` 完整路径）或 `EMBEDPILOT_JLINK_EXE`（指向 `JLink.exe` 完整路径）→ 系统 `PATH` → 常见 SEGGER 安装目录（如 `C:\Program Files\SEGGER\` 下各版本目录）。

### CMSIS-DAP 用户（免 WinUSB）
- CMSIS-DAP v1 HID 在 Windows 上原生免 WinUSB 驱动，直接使用 `--backend probe-rs` 即可。
- 若探针缺 Flash 烧录算法，先按下一节用 `pack import` 导入厂商 CMSIS-Pack。

## 3. CMSIS-Pack 与 SVD（显式传 `--svd`，不做自动绑定）

EmbedPilot **不做 SVD 自动绑定**：请显式通过全局 `--svd <芯片.SVD>`（或 `svd list --file`）传入 SVD 路径。

如果芯片不在 probe-rs 内置目标中或缺 Flash 算法，用 `pack import` 导入厂商 DFP（`.pack` 文件或已解压目录）到本地缓存（纯本地操作，不碰硬件）：

```powershell
.\embedpilot.exe pack import path/to/GD32F30x_DFP-2.2.1.pack --target GD32F303VE --json
.\embedpilot.exe pack list --json
```
导入后 `--backend probe-rs` 会自动使用缓存的 Flash 算法，缓存目录同时会解压 SVD（路径记录在返回的 `svd_path` 或 `pack list` 输出中）。

## 4. 最常用的 8 条命令

把示例中的串号、芯片型号、`path/to/...` 换成你的实际值（J-Link 把 `--backend` 换为 `jlink-gdb-server`，CMSIS-DAP 用 `probe-rs`）：

```powershell
# 1) 主机环境与工具自检（默认不打开 USB、不启动 GDB Server）
.\embedpilot.exe doctor --json

# 2) 导入 CMSIS-Pack Flash 算法到本地缓存
.\embedpilot.exe pack import path/to/Chip_DFP.pack --target GD32F303VE --json

# 3) 建立调试会话（复位并停机在复位向量；--elf/--svd 也可在 connect 时一并传入）
.\embedpilot.exe connect --backend probe-rs --target GD32F303VE --session bench1 --elf path/to/app.axf --svd path/to/chip.svd --json

# 4) 烧录固件并校验（L3 防呆确认）
.\embedpilot.exe flash --file path/to/app.bin --confirm-flash --session bench1 --json

# 5) 运行并观察状态
.\embedpilot.exe run --session bench1 --json
.\embedpilot.exe state --session bench1 --json

# 6) 读取 RTT 日志（或 `rtt write --data "PING\n" --confirm --read-ms 600` 双向闭环）
.\embedpilot.exe rtt read --session bench1 --channel 0 --max-bytes 4096 --json

# 7) HardFault 停机定位（先 halt 再 diagnose）
.\embedpilot.exe halt --session bench1 --json
.\embedpilot.exe diagnose --session bench1 --elf path/to/app.axf --svd path/to/chip.svd --json

# 8) 断开并释放探针租约（任务结束时务必执行）
.\embedpilot.exe disconnect --session bench1 --json
```

## 5. Web GUI 与审计

```powershell
# 打印带 #token= 的回环访问地址并用默认浏览器打开（与 CLI 共享同一 daemon 会话和探针租约）
.\embedpilot.exe web --open

# 查看本机操作审计记录（L0 只读）
.\embedpilot.exe audit list --session bench1 --limit 20 --json
```

遇到异常或参数疑问，随时运行 `embedpilot <子命令> --help` 查看权威说明，或阅读 `docs/用户指南与实战教程.md` 附录故障排查速查表。
