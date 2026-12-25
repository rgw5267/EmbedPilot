//! Stable machine-readable error model and CLI exit code mapping.
//!
//! Every failure surfaced to an Agent must be representable as [`ErrorInfo`]:
//!
//! ```json
//! {
//!   "code": "TARGET_VOLTAGE_LOW",
//!   "category": "probe",
//!   "message": "target voltage is too low (0.0V)",
//!   "retryable": false,
//!   "next_action": "check target power supply and SWD wiring",
//!   "requires_confirmation": false
//! }
//! ```

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{SessionId, StopId};
use crate::safety::SafetyLevel;

/// Stable error code constants. Add new codes freely; never change the meaning
/// of an existing code (evolvable contract).
pub mod codes {
    pub const BACKEND_UNIMPLEMENTED: &str = "BACKEND_UNIMPLEMENTED";
    pub const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";
    pub const TIMEOUT: &str = "TIMEOUT";
    pub const PROBE_CONNECT_TIMEOUT: &str = "PROBE_CONNECT_TIMEOUT";
    pub const TARGET_CONNECT_TIMEOUT: &str = "TARGET_CONNECT_TIMEOUT";
    pub const SAFETY_DENIED: &str = "SAFETY_DENIED";
    pub const CONFIRMATION_REQUIRED: &str = "CONFIRMATION_REQUIRED";
    pub const NOT_CONNECTED: &str = "NOT_CONNECTED";
    pub const TARGET_RUNNING: &str = "TARGET_RUNNING";
    pub const MEMORY_OUT_OF_RANGE: &str = "MEMORY_OUT_OF_RANGE";
    pub const UNSUPPORTED_CAPABILITY: &str = "UNSUPPORTED_CAPABILITY";
    pub const FLASH_TARGET_CFG_REQUIRED: &str = "FLASH_TARGET_CFG_REQUIRED";
    pub const BREAKPOINT_LIMIT: &str = "BREAKPOINT_LIMIT";
    pub const BREAKPOINT_NOT_FOUND: &str = "BREAKPOINT_NOT_FOUND";
    pub const PROBE_BUSY: &str = "PROBE_BUSY";
    pub const LEASE_REQUIRED: &str = "LEASE_REQUIRED";
    pub const SESSION_NOT_FOUND: &str = "SESSION_NOT_FOUND";
    pub const SESSION_REQUIRED: &str = "SESSION_REQUIRED";
    pub const STALE_STOP_ID: &str = "STALE_STOP_ID";
    pub const INTERNAL_ERROR: &str = "INTERNAL_ERROR";
    pub const TOOL_NOT_FOUND: &str = "TOOL_NOT_FOUND";
    pub const DRIVER_MISMATCH: &str = "DRIVER_MISMATCH";
    pub const GDB_RSP_ERROR: &str = "GDB_RSP_ERROR";
    pub const GDB_SERVER_EXITED: &str = "GDB_SERVER_EXITED";
    pub const PROBE_NOT_FOUND: &str = "PROBE_NOT_FOUND";
    pub const FLASH_VERIFY_FAILED: &str = "FLASH_VERIFY_FAILED";
    pub const DAEMON_UNAVAILABLE: &str = "DAEMON_UNAVAILABLE";
    pub const PROTOCOL_ERROR: &str = "PROTOCOL_ERROR";
    pub const TARGET_VOLTAGE_LOW: &str = "TARGET_VOLTAGE_LOW";
    pub const TARGET_NOT_SUPPORTED: &str = "TARGET_NOT_SUPPORTED";
    pub const RESET_PC_INVALID: &str = "RESET_PC_INVALID";
    pub const RESUME_NOT_RUNNING: &str = "RESUME_NOT_RUNNING";
    pub const PROBE_ERROR: &str = "PROBE_ERROR";
    pub const INVALID_FIRMWARE: &str = "INVALID_FIRMWARE";
    pub const DWARF_PARSE_ERROR: &str = "DWARF_PARSE_ERROR";
    pub const MIXED_STOP_STATE: &str = "MIXED_STOP_STATE";
    pub const SVD_NOT_FOUND: &str = "SVD_NOT_FOUND";
    pub const SVD_PARSE_ERROR: &str = "SVD_PARSE_ERROR";
    pub const PERIPHERAL_NOT_FOUND: &str = "PERIPHERAL_NOT_FOUND";
    pub const REGISTER_NOT_FOUND: &str = "REGISTER_NOT_FOUND";
    pub const SYMBOL_NOT_FOUND: &str = "SYMBOL_NOT_FOUND";
    pub const RTT_CONTROL_BLOCK_NOT_FOUND: &str = "RTT_CONTROL_BLOCK_NOT_FOUND";
    pub const RTT_DOWN_FULL: &str = "RTT_DOWN_FULL";
    pub const SERIAL_PORT_BUSY: &str = "SERIAL_PORT_BUSY";
    pub const SERIAL_PORT_ERROR: &str = "SERIAL_PORT_ERROR";
    pub const TASK_NOT_FOUND: &str = "TASK_NOT_FOUND";
    pub const RECOVERY_EXHAUSTED: &str = "RECOVERY_EXHAUSTED";
    pub const FLASH_RANGE_INVALID: &str = "FLASH_RANGE_INVALID";
}

/// Default guidance for unimplemented skeleton/placeholder paths.
pub const M0_NEXT_ACTION: &str = "M1 已提供 fake / probe-rs / jlink-gdb-server / openocd 后端；无硬件请使用 --backend fake，M2+ 能力见 --help";

/// Error classification used to derive process exit codes and grouping for Agents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    /// CLI usage or argument error.
    Usage,
    /// Probe / backend / transport error.
    Probe,
    /// Target-side error (memory bounds, running state, stale stop generation...).
    Target,
    /// Operation exceeded its time budget.
    Timeout,
    /// Operation rejected by the safety policy or awaiting confirmation.
    Safety,
}

impl ErrorCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Probe => "probe",
            Self::Target => "target",
            Self::Timeout => "timeout",
            Self::Safety => "safety",
        }
    }

    pub const fn exit_code(self) -> ExitCode {
        ExitCode::from_category(self)
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Process exit codes fixed by the EmbedPilot contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ExitCode {
    /// Success.
    Success = 0,
    /// Usage / argument error.
    Usage = 1,
    /// Probe or target error (includes `BACKEND_UNIMPLEMENTED`).
    ProbeOrTarget = 2,
    /// Timeout.
    Timeout = 3,
    /// Rejected by safety policy or confirmation required.
    Safety = 4,
}

impl ExitCode {
    pub const fn from_category(category: ErrorCategory) -> Self {
        match category {
            ErrorCategory::Usage => Self::Usage,
            ErrorCategory::Probe | ErrorCategory::Target => Self::ProbeOrTarget,
            ErrorCategory::Timeout => Self::Timeout,
            ErrorCategory::Safety => Self::Safety,
        }
    }

    pub const fn from_error(error: &ErrorInfo) -> Self {
        Self::from_category(error.category)
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Machine-readable error payload returned by the daemon facade and CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub code: String,
    pub category: ErrorCategory,
    pub message: String,
    pub retryable: bool,
    pub next_action: String,
    pub requires_confirmation: bool,
    /// Optional extra diagnostic fields flattened at top-level JSON (empty for standard errors,
    /// so the default serialized field set stays unchanged).
    #[serde(
        default,
        flatten,
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub details: std::collections::BTreeMap<String, serde_json::Value>,
}

impl ErrorInfo {
    pub fn new(
        code: impl Into<String>,
        category: ErrorCategory,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            category,
            message: message.into(),
            retryable: false,
            next_action: String::new(),
            requires_confirmation: false,
            details: std::collections::BTreeMap::new(),
        }
    }

    /// Attach an extra top-level JSON diagnostic field (e.g. `swd_speed_attempts`).
    #[must_use]
    pub fn with_detail(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        if let Ok(v) = serde_json::to_value(value) {
            self.details.insert(key.into(), v);
        }
        self
    }

    #[must_use]
    pub fn retryable(mut self, value: bool) -> Self {
        self.retryable = value;
        self
    }

    #[must_use]
    pub fn next_action(mut self, value: impl Into<String>) -> Self {
        self.next_action = value.into();
        self
    }

    #[must_use]
    pub fn requires_confirmation(mut self, value: bool) -> Self {
        self.requires_confirmation = value;
        self
    }

    pub fn exit_code(&self) -> ExitCode {
        ExitCode::from_error(self)
    }

    /// Structured error for an M1+ backend path that is not available in M0.
    pub fn backend_unimplemented(backend: &str) -> Self {
        let message = match backend {
            "auto" => {
                "未指定可用后端：M0 骨架仅内置 fake 后端，真实探针自动探测将在 M1 提供".to_owned()
            }
            "fake" => "fake 后端未注册或不可用".to_owned(),
            "probe-rs" => "probe-rs 真实硬件后端尚未实现（计划里程碑：M1）".to_owned(),
            "jlink-gdb-server" => "J-Link GDB Server 后端尚未实现（计划里程碑：M1）".to_owned(),
            "openocd" => "OpenOCD 后备后端尚未实现（计划里程碑：M1）".to_owned(),
            other => format!("后端 `{other}` 尚未实现"),
        };
        Self::new(codes::BACKEND_UNIMPLEMENTED, ErrorCategory::Probe, message)
            .next_action(M0_NEXT_ACTION)
    }

    /// Structured error for a P0 command that is only a placeholder in the
    /// current milestone.
    pub fn feature_unimplemented(feature: &str, milestone: &str) -> Self {
        Self::new(
            codes::BACKEND_UNIMPLEMENTED,
            ErrorCategory::Probe,
            format!("`{feature}` 尚未实现（计划里程碑：{milestone}）"),
        )
        .next_action(format!(
            "当前里程碑可直接使用已接通命令（可加 --backend fake 无硬件体验），或等待 {milestone} 提供 {feature}"
        ))
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(codes::INVALID_ARGUMENT, ErrorCategory::Usage, message)
            .next_action("运行 `embedpilot --help` 或 `<command> --help` 查看用法")
    }

    pub fn invalid_argument_with_next(message: impl Into<String>, next: impl Into<String>) -> Self {
        Self::new(codes::INVALID_ARGUMENT, ErrorCategory::Usage, message).next_action(next)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(codes::TIMEOUT, ErrorCategory::Timeout, message)
            .retryable(true)
            .next_action("daemon 已执行有界自动恢复（最多 1 次探测 + 1 次重连）；若持续失败请检查探针供电/USB 接线，不要写外层重试循环")
    }

    /// Structured timeout while opening/selecting a USB debug probe (e.g.
    /// `JLinkGDBServerCL.exe` stuck before `J-Link is connected`).
    pub fn probe_connect_timeout(
        message: impl Into<String>,
        next_action: impl Into<String>,
    ) -> Self {
        Self::new(
            codes::PROBE_CONNECT_TIMEOUT,
            ErrorCategory::Timeout,
            message,
        )
        .retryable(true)
        .next_action(next_action)
    }

    /// Structured timeout after the probe is connected but while connecting to
    /// the target board (SWD/power/wiring stage).
    pub fn target_connect_timeout(
        message: impl Into<String>,
        next_action: impl Into<String>,
    ) -> Self {
        Self::new(
            codes::TARGET_CONNECT_TIMEOUT,
            ErrorCategory::Timeout,
            message,
        )
        .retryable(true)
        .next_action(next_action)
    }

    pub fn unsupported_capability(capability: &str) -> Self {
        Self::new(
            codes::UNSUPPORTED_CAPABILITY,
            ErrorCategory::Probe,
            format!("当前后端不支持能力 `{capability}`"),
        )
        .next_action(
            "运行 `embedpilot doctor --backend fake --json` 查看能力位图，或改用支持该能力的探针",
        )
    }

    pub fn not_connected() -> Self {
        Self::new(
            codes::NOT_CONNECTED,
            ErrorCategory::Probe,
            "目标会话尚未连接",
        )
        .next_action("先执行 `embedpilot connect --backend <backend>` 建立会话与探针租约")
    }

    pub fn target_running() -> Self {
        Self::new(
            codes::TARGET_RUNNING,
            ErrorCategory::Target,
            "目标正在运行，无法读取稳定的寄存器现场",
        )
        .retryable(true)
        .next_action("先执行 `embedpilot halt` 让目标停止后重试")
    }

    pub fn memory_out_of_range(address: u32, length: usize, detail: &str) -> Self {
        Self::new(
            codes::MEMORY_OUT_OF_RANGE,
            ErrorCategory::Target,
            format!("内存访问越界：address=0x{address:08X}, length={length}（{detail}）"),
        )
        .next_action(
            "检查地址与长度是否完整落在合法 Flash/SRAM 区间内（参考 doctor 输出的 target 字段）",
        )
    }

    pub fn breakpoint_limit(limit: usize) -> Self {
        Self::new(
            codes::BREAKPOINT_LIMIT,
            ErrorCategory::Target,
            format!("硬件断点数量已达上限（{limit} 个）"),
        )
        .next_action("先用 `embedpilot break clear --address <ADDR>` 清除一个旧断点")
    }

    pub fn breakpoint_not_found(address: u32) -> Self {
        Self::new(
            codes::BREAKPOINT_NOT_FOUND,
            ErrorCategory::Target,
            format!("断点不存在：0x{address:08X}"),
        )
        .next_action("先用 `embedpilot break list --json` 查看已设置的断点")
    }

    pub fn probe_busy(probe_key: &str) -> Self {
        Self::new(
            codes::PROBE_BUSY,
            ErrorCategory::Probe,
            format!("探针 `{probe_key}` 正被另一会话持有租约"),
        )
        .retryable(true)
        .next_action("等待对方释放租约、用 --session 复用现有会话，或稍后重试")
    }

    pub fn session_not_found(session_id: &SessionId) -> Self {
        Self::new(
            codes::SESSION_NOT_FOUND,
            ErrorCategory::Usage,
            format!("会话不存在：{session_id}"),
        )
        .next_action("确认 --session / EMBEDPILOT_SESSION 的值，或重新执行 connect 建立会话")
    }

    pub fn session_required() -> Self {
        Self::new(
            codes::SESSION_REQUIRED,
            ErrorCategory::Usage,
            "存在多个活跃会话，必须显式指定 --session <ID>",
        )
        .next_action(
            "从 connect/state 输出中取 session_id，并通过 --session 或 EMBEDPILOT_SESSION 传入",
        )
    }

    pub fn stale_stop_id(expected: StopId, actual: StopId) -> Self {
        Self::new(
            codes::STALE_STOP_ID,
            ErrorCategory::Target,
            format!(
                "目标状态在抓取期间发生变化：expected stop_id={expected}, actual stop_id={actual}"
            ),
        )
        .retryable(true)
        .next_action("目标已运行或复位，旧现场已失效；重新执行命令以获取同一 stop_id 下的证据")
    }

    pub fn confirmation_required(action: &str, level: SafetyLevel) -> Self {
        Self::new(
            codes::CONFIRMATION_REQUIRED,
            ErrorCategory::Safety,
            format!("动作 `{action}` 属 {level}，需要防呆显式确认后执行"),
        )
        .requires_confirmation(true)
        .next_action(
            "先用 --dry-run 查看计划动作与安全分类；确认属于任务预期的操作后，L2 补加 --confirm（全片擦除另需 --confirm-chip-erase）重试",
        )
    }

    pub fn safety_denied(action: &str, level: SafetyLevel) -> Self {
        Self::new(
            codes::SAFETY_DENIED,
            ErrorCategory::Safety,
            format!(
                "动作 `{action}` 属 {level}（{}），被默认安全策略拒绝",
                level.label()
            ),
        )
        .next_action(
            "先用 --dry-run 预览计划动作与安全分类；L3 Flash 烧录/范围擦除需显式 --confirm-flash，全片擦除需同时加 --confirm-flash --confirm-chip-erase，L4 始终禁用",
        )
    }

    pub fn flash_range_invalid(address: u32, length: u64, detail: impl Into<String>) -> Self {
        Self::new(
            codes::FLASH_RANGE_INVALID,
            ErrorCategory::Target,
            format!("Flash 擦写范围越界：address=0x{address:08X}, length={length}（{}）", detail.into()),
        )
        .next_action(
            "检查固件烧录起始地址与文件大小（或 erase --address/--length）是否完整落在目标 Flash 区间内（参考 doctor 输出的 target.flash_base / flash_size）",
        )
    }

    pub fn recovery_exhausted() -> Self {
        Self::new(
            codes::RECOVERY_EXHAUSTED,
            ErrorCategory::Probe,
            "探针/GDB 会话自动恢复已达上限，已冻结后续目标访问以防重试风暴",
        )
        .retryable(false)
        .next_action(
            "自动恢复已达上限，请检查目标供电与 SWD 接线，必要时物理拔插 J-Link USB 后执行 disconnect 再重新 connect",
        )
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(codes::INTERNAL_ERROR, ErrorCategory::Probe, message)
            .next_action("这是内部错误；请保留 --json 输出并报告给维护者")
    }

    pub fn tool_not_found(tool: &str, install_hint: impl Into<String>) -> Self {
        Self::new(
            codes::TOOL_NOT_FOUND,
            ErrorCategory::Probe,
            format!("找不到外部工具 `{tool}`"),
        )
        .next_action(install_hint)
    }

    pub fn driver_mismatch(message: impl Into<String>, next_action: impl Into<String>) -> Self {
        Self::new(codes::DRIVER_MISMATCH, ErrorCategory::Probe, message).next_action(next_action)
    }

    pub fn gdb_rsp(message: impl Into<String>) -> Self {
        Self::new(codes::GDB_RSP_ERROR, ErrorCategory::Probe, message).next_action(
            "检查 GDB Server 日志文件与目标连接；必要时执行一次 disconnect 后重新 connect",
        )
    }

    pub fn gdb_server_exited(message: impl Into<String>) -> Self {
        Self::new(codes::GDB_SERVER_EXITED, ErrorCategory::Probe, message)
            .retryable(true)
            .next_action(
                "查看 GDB Server 日志文件；执行 `embedpilot disconnect` 释放租约后重新 `connect`",
            )
    }

    pub fn probe_not_found(message: impl Into<String>, next_action: impl Into<String>) -> Self {
        Self::new(codes::PROBE_NOT_FOUND, ErrorCategory::Probe, message)
            .retryable(true)
            .next_action(next_action)
    }

    pub fn flash_verify_failed(message: impl Into<String>) -> Self {
        Self::new(codes::FLASH_VERIFY_FAILED, ErrorCategory::Target, message)
            .next_action("确认写入文件、起始地址与目标器件匹配；检查日志与供电后重试")
    }

    pub fn daemon_unavailable(message: impl Into<String>, next_action: impl Into<String>) -> Self {
        Self::new(codes::DAEMON_UNAVAILABLE, ErrorCategory::Probe, message)
            .retryable(true)
            .next_action(next_action)
    }

    pub fn protocol_error(message: impl Into<String>) -> Self {
        Self::new(codes::PROTOCOL_ERROR, ErrorCategory::Probe, message)
            .retryable(true)
            .next_action("确认本地 CLI 与 daemon 版本一致，并重启 daemon")
    }

    /// Structured error for an invalid or unparseable ELF/AXF firmware image.
    pub fn invalid_firmware(message: impl Into<String>, next_action: impl Into<String>) -> Self {
        Self::new(codes::INVALID_FIRMWARE, ErrorCategory::Target, message).next_action(next_action)
    }

    /// Structured error for malformed/truncated DWARF debug info.
    pub fn dwarf_parse_error(message: impl Into<String>, next_action: impl Into<String>) -> Self {
        Self::new(codes::DWARF_PARSE_ERROR, ErrorCategory::Target, message).next_action(next_action)
    }

    /// Structured error when `stop_id` / run state changed during a snapshot.
    pub fn mixed_stop_state(
        before: StopId,
        after: StopId,
        run_state_changed: bool,
        detail: &str,
    ) -> Self {
        let state_note = if run_state_changed {
            "（目标运行状态也发生变化）"
        } else {
            ""
        };
        Self::new(
            codes::MIXED_STOP_STATE,
            ErrorCategory::Target,
            format!(
                "混合状态被拒绝：抓取期间目标状态变化 stop_id_before={before}, stop_id_after={after}{state_note}；{detail}"
            ),
        )
        .retryable(true)
        .next_action("目标已运行或复位，本次快照不返回；重新 halt 后再次执行命令获取同一 stop_id 下的证据")
    }

    pub fn svd_not_found(message: impl Into<String>, next_action: impl Into<String>) -> Self {
        Self::new(codes::SVD_NOT_FOUND, ErrorCategory::Target, message).next_action(next_action)
    }

    pub fn svd_parse_error(message: impl Into<String>) -> Self {
        Self::new(codes::SVD_PARSE_ERROR, ErrorCategory::Target, message)
            .next_action("确认文件是合法的 CMSIS-SVD XML，或重新从官方 CMSIS-Pack 获取")
    }

    pub fn peripheral_not_found(peripheral: &str) -> Self {
        Self::new(
            codes::PERIPHERAL_NOT_FOUND,
            ErrorCategory::Target,
            format!("SVD 中找不到外设 `{peripheral}`"),
        )
        .next_action("运行 `embedpilot svd list --json` 查看可用外设名称")
    }

    pub fn register_not_found(peripheral: &str, register: &str) -> Self {
        Self::new(
            codes::REGISTER_NOT_FOUND,
            ErrorCategory::Target,
            format!("外设 `{peripheral}` 中找不到寄存器 `{register}`"),
        )
        .next_action(format!(
            "运行 `embedpilot svd get --peripheral {peripheral} --json` 查看寄存器列表"
        ))
    }

    pub fn symbol_not_found(symbol: &str) -> Self {
        Self::new(
            codes::SYMBOL_NOT_FOUND,
            ErrorCategory::Target,
            format!("ELF 符号表中找不到符号 `{symbol}`"),
        )
        .next_action("确认 --elf 与当前烧录固件一致，或运行 `embedpilot symbol --elf <FILE> --address <ADDR> --json` 反查最近符号")
    }

    pub fn rtt_control_block_not_found(detail: impl Into<String>) -> Self {
        Self::new(
            codes::RTT_CONTROL_BLOCK_NOT_FOUND,
            ErrorCategory::Target,
            format!("未能在目标 RAM 中找到有效的 SEGGER RTT 控制块：{}", detail.into()),
        )
        .next_action(
            "确认目标固件已链接 SEGGER RTT（或兼容控制块）且符号未被 --gc-sections 回收、固件已完成初始化、RAM 地址可读；若控制块不在扫描区可用 --cb-address <ADDR> 显式指定",
        )
    }

    pub fn serial_port_busy(port: &str, holder: &str) -> Self {
        Self::new(
            codes::SERIAL_PORT_BUSY,
            ErrorCategory::Probe,
            format!("串口 `{port}` 已被占用（单端口拥有者限制），当前持有方：{holder}"),
        )
        .retryable(true)
        .next_action(
            "等待持有该串口的 serial capture/write 任务结束、执行对应 stop/disconnect 释放租约，或更换正确的目标串口（注意 COM3 常为 J-Link VCOM，目标串口如 CH340 COM6）",
        )
    }

    pub fn serial_port_error(message: impl Into<String>) -> Self {
        Self::new(codes::SERIAL_PORT_ERROR, ErrorCategory::Probe, message)
            .retryable(true)
            .next_action(
                "用 `embedpilot serial list --json` 确认目标串口名（区分 USB 转串口与调试器 VCOM）、波特率与驱动连接状态",
            )
    }

    pub fn swo_unsupported() -> Self {
        Self::new(
            codes::UNSUPPORTED_CAPABILITY,
            ErrorCategory::Probe,
            "当前探针或目标无可用 SWO/ITM 通道（swo_itm=false），请改用 RTT 或 UART",
        )
        .next_action(
            "使用 `embedpilot rtt read` / `rtt stream`（主机侧读 SRAM RTT）或 `embedpilot serial capture --port <COM>`（如 CH340 COM6）替代 SWO",
        )
    }
}

impl fmt::Display for ErrorInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "error[{} / {}]: {}",
            self.code, self.category, self.message
        )
    }
}

impl std::error::Error for ErrorInfo {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_info_json_field_set_is_stable() {
        let err = ErrorInfo::new("TARGET_VOLTAGE_LOW", ErrorCategory::Probe, "vtref 0.0V")
            .retryable(false)
            .next_action("check target power");
        let value = serde_json::to_value(&err).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "category",
                "code",
                "message",
                "next_action",
                "requires_confirmation",
                "retryable"
            ]
        );
        assert_eq!(value["category"], "probe");
        assert_eq!(value["code"], "TARGET_VOLTAGE_LOW");
        assert_eq!(value["retryable"], false);
        assert_eq!(value["requires_confirmation"], false);
    }

    #[test]
    fn category_exit_code_mapping_is_fixed() {
        assert_eq!(ExitCode::from_category(ErrorCategory::Usage).as_i32(), 1);
        assert_eq!(ExitCode::from_category(ErrorCategory::Probe).as_i32(), 2);
        assert_eq!(ExitCode::from_category(ErrorCategory::Target).as_i32(), 2);
        assert_eq!(ExitCode::from_category(ErrorCategory::Timeout).as_i32(), 3);
        assert_eq!(ExitCode::from_category(ErrorCategory::Safety).as_i32(), 4);
        assert_eq!(ExitCode::Success.as_i32(), 0);
    }

    #[test]
    fn backend_unimplemented_contract() {
        let err = ErrorInfo::backend_unimplemented("probe-rs");
        assert_eq!(err.code, "BACKEND_UNIMPLEMENTED");
        assert_eq!(err.category, ErrorCategory::Probe);
        assert_eq!(err.exit_code(), ExitCode::ProbeOrTarget);
        assert_eq!(err.exit_code().as_i32(), 2);
        assert!(err.next_action.contains("--backend fake"));
        assert!(!err.retryable);
        assert!(!err.requires_confirmation);
    }

    #[test]
    fn timeout_and_safety_contracts() {
        let timeout = ErrorInfo::timeout("simulated timeout");
        assert_eq!(timeout.category, ErrorCategory::Timeout);
        assert_eq!(timeout.exit_code().as_i32(), 3);
        assert!(timeout.retryable);

        let probe_timeout =
            ErrorInfo::probe_connect_timeout("[阶段 = 连接 J-Link USB 探针] timeout", "check USB");
        assert_eq!(probe_timeout.code, codes::PROBE_CONNECT_TIMEOUT);
        assert_eq!(probe_timeout.category, ErrorCategory::Timeout);
        assert_eq!(probe_timeout.exit_code().as_i32(), 3);
        assert!(probe_timeout.retryable);

        let target_timeout = ErrorInfo::target_connect_timeout(
            "[阶段 = 连接目标板（SWD/供电/接线）] timeout",
            "check SWD",
        );
        assert_eq!(target_timeout.code, codes::TARGET_CONNECT_TIMEOUT);
        assert_eq!(target_timeout.category, ErrorCategory::Timeout);
        assert_eq!(target_timeout.exit_code().as_i32(), 3);
        assert!(target_timeout.retryable);

        let confirm = ErrorInfo::confirmation_required("write-memory", SafetyLevel::L2);
        assert_eq!(confirm.category, ErrorCategory::Safety);
        assert_eq!(confirm.exit_code().as_i32(), 4);
        assert!(confirm.requires_confirmation);

        let denied = ErrorInfo::safety_denied("flash-program", SafetyLevel::L3);
        assert_eq!(denied.category, ErrorCategory::Safety);
        assert_eq!(denied.exit_code().as_i32(), 4);
        assert!(!denied.requires_confirmation);
    }
}
