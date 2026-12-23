//! CLI parsing, dispatch through the daemon facade and output rendering.

use std::ffi::{OsStr, OsString};
use std::io::Write;

use clap::Parser;
use ep_core::{BackendKind, ErrorInfo, ExitCode, SessionId};
use ep_daemon::{Action, CallOptions, Daemon, PlanReport};
use serde::Serialize;
use serde_json::Value;

use crate::args::{
    BreakCommand, Cli, Commands, EraseArgs, RttCommand, SerialCommand, SkillCommand, SvdCommand,
};

/// Run `embedpilot` with explicit arguments and output writers.
///
/// Returns the process exit code (`0` success, `1` usage, `2` probe/target,
/// `3` timeout, `4` safety). This function never panics on parse errors; under
/// `--json` every error is emitted as a single valid JSON object on `stdout`.
pub fn run_with_args<I, T>(args: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let raw: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let json_requested = raw
        .iter()
        .any(|arg| arg.as_os_str() == OsStr::new("--json"));

    match Cli::try_parse_from(raw) {
        Ok(cli) => execute(cli, stdout, stderr),
        Err(error) => handle_clap_error(error, json_requested, stdout, stderr),
    }
}

fn handle_clap_error(
    error: clap::Error,
    json_requested: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    use clap::error::ErrorKind;
    match error.kind() {
        ErrorKind::DisplayHelp
        | ErrorKind::DisplayVersion
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            let rendered = error.render().to_string();
            let _ = write!(stdout, "{rendered}");
            ExitCode::Success.as_i32()
        }
        _ => {
            let rendered = error.render().to_string();
            if json_requested {
                let info = ErrorInfo::invalid_argument(rendered.trim().to_owned());
                let _ = write_json(stdout, &info);
            } else {
                let _ = write!(stderr, "{rendered}");
            }
            ExitCode::Usage.as_i32()
        }
    }
}

fn execute(cli: Cli, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let json = cli.global.json;
    let backend: BackendKind = cli.global.backend.into();
    let session_id = match parse_session(cli.global.session.as_deref()) {
        Ok(id) => id,
        Err(err) => return emit_error(&err, json, stdout, stderr),
    };
    let opts = CallOptions::with_timeout_secs(cli.global.timeout).session(session_id.clone());
    let mut daemon = Daemon::new();

    if cli.global.dry_run {
        if let Some((command, action_result)) = dry_run_action(&cli.command) {
            return match action_result {
                Ok(action) => {
                    let plan = daemon.plan(backend, command, action, session_id.as_ref());
                    emit_plan(&plan, json, stdout, stderr)
                }
                Err(err) => emit_error(&err, json, stdout, stderr),
            };
        }
    }

    match cli.command {
        Commands::Doctor => finish(
            "doctor",
            daemon.doctor(backend, &opts),
            json,
            stdout,
            stderr,
        ),
        Commands::Connect => finish(
            "connect",
            daemon.connect(backend, &opts),
            json,
            stdout,
            stderr,
        ),
        Commands::Disconnect => finish(
            "disconnect",
            daemon.disconnect(backend, &opts),
            json,
            stdout,
            stderr,
        ),
        Commands::Flash(args) => {
            let length = file_length_u32(&args.file);
            let result = daemon.flash_program(backend, args.file, args.address, length, &opts);
            finish_status("flash", result, json, stdout, stderr)
        }
        Commands::Erase(args) => {
            let action = match erase_action(&args) {
                Ok(action) => action,
                Err(err) => return emit_error(&err, json, stdout, stderr),
            };
            let result = match action {
                Action::ChipErase => daemon.chip_erase(backend, &opts),
                Action::FlashErase { address, length } => {
                    daemon.flash_erase(backend, address, length, &opts)
                }
                _ => unreachable!("erase_action only produces erase actions"),
            };
            finish_status("erase", result, json, stdout, stderr)
        }
        Commands::Run => finish("run", daemon.resume(backend, &opts), json, stdout, stderr),
        Commands::Halt => finish("halt", daemon.halt(backend, &opts), json, stdout, stderr),
        Commands::Step(args) => finish(
            "step",
            daemon.step(backend, args.count, &opts),
            json,
            stdout,
            stderr,
        ),
        Commands::Reset => finish("reset", daemon.reset(backend, &opts), json, stdout, stderr),
        Commands::State => finish("state", daemon.state(backend, &opts), json, stdout, stderr),
        Commands::Diagnose => finish(
            "diagnose",
            daemon.diagnose(backend, &opts),
            json,
            stdout,
            stderr,
        ),
        Commands::ReadMem(args) => {
            let length = usize::try_from(args.length).unwrap_or(usize::MAX);
            finish(
                "read-mem",
                daemon.read_memory(backend, args.address, length, &opts),
                json,
                stdout,
                stderr,
            )
        }
        Commands::WriteMem(args) => finish(
            "write-mem",
            daemon.write_memory(backend, args.address, &args.data.0, &opts),
            json,
            stdout,
            stderr,
        ),
        Commands::Svd(sub) => {
            let feature = match sub.command {
                SvdCommand::List(_) => "svd list",
                SvdCommand::Get(_) => "svd get",
            };
            let err = daemon.feature_unimplemented(feature, "M2");
            emit_error(&err, json, stdout, stderr)
        }
        Commands::Periph(_args) => {
            let err = daemon.feature_unimplemented("periph", "M2");
            emit_error(&err, json, stdout, stderr)
        }
        Commands::Rtt(sub) => {
            let feature = match sub.command {
                RttCommand::Read(_) => "rtt read",
                RttCommand::Stream(_) => "rtt stream",
            };
            let err = daemon.feature_unimplemented(feature, "M3");
            emit_error(&err, json, stdout, stderr)
        }
        Commands::Serial(sub) => {
            let feature = match sub.command {
                SerialCommand::List => "serial list",
                SerialCommand::Capture(_) => "serial capture",
            };
            let err = daemon.feature_unimplemented(feature, "M3");
            emit_error(&err, json, stdout, stderr)
        }
        Commands::Sample(_args) => {
            let err = daemon.feature_unimplemented("sample", "M3");
            emit_error(&err, json, stdout, stderr)
        }
        Commands::Break(sub) => match sub.command {
            BreakCommand::Set(args) => finish(
                "break set",
                daemon.set_breakpoint(backend, args.address, &opts),
                json,
                stdout,
                stderr,
            ),
            BreakCommand::Clear(args) => finish(
                "break clear",
                daemon.clear_breakpoint(backend, args.address, &opts),
                json,
                stdout,
                stderr,
            ),
            BreakCommand::List => finish(
                "break list",
                daemon.list_breakpoints(backend, &opts),
                json,
                stdout,
                stderr,
            ),
        },
        Commands::Skill(sub) => {
            let feature = match sub.command {
                SkillCommand::Install(_) => "skill install",
            };
            let err = daemon.feature_unimplemented(feature, "M4");
            emit_error(&err, json, stdout, stderr)
        }
    }
}

fn parse_session(raw: Option<&str>) -> Result<Option<SessionId>, ErrorInfo> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(ErrorInfo::invalid_argument_with_next(
                    "--session / EMBEDPILOT_SESSION 不能为空字符串",
                    "省略 --session 让程序自动生成会话 ID，或传入非空 ID",
                ))
            } else {
                Ok(Some(SessionId::new(trimmed)))
            }
        }
    }
}

fn file_length_u32(path: &str) -> u32 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| u32::try_from(meta.len()).ok())
        .unwrap_or(0)
}

fn erase_action(args: &EraseArgs) -> Result<Action, ErrorInfo> {
    if args.all {
        return Ok(Action::ChipErase);
    }
    match (args.address, args.length) {
        (Some(address), Some(length)) => {
            let length_u32 = u32::try_from(length)
                .map_err(|_| ErrorInfo::invalid_argument("erase --length 超出 32 位范围"))?;
            Ok(Action::FlashErase {
                address,
                length: length_u32,
            })
        }
        _ => Err(ErrorInfo::invalid_argument_with_next(
            "erase 需要 --all，或同时提供 --address <ADDR> 与 --length <BYTES>",
            "示例：embedpilot erase --backend fake --all --dry-run --json",
        )),
    }
}

fn dry_run_action(command: &Commands) -> Option<(&'static str, Result<Action, ErrorInfo>)> {
    match command {
        Commands::Connect => Some(("connect", Ok(Action::Connect))),
        Commands::Disconnect => Some(("disconnect", Ok(Action::Disconnect))),
        Commands::Halt => Some(("halt", Ok(Action::Halt))),
        Commands::Run => Some(("run", Ok(Action::Resume))),
        Commands::Step(_) => Some(("step", Ok(Action::Step))),
        Commands::Reset => Some(("reset", Ok(Action::Reset))),
        Commands::WriteMem(args) => Some((
            "write-mem",
            Ok(Action::WriteMemory {
                address: args.address,
                length: u32::try_from(args.data.0.len()).unwrap_or(u32::MAX),
            }),
        )),
        Commands::Flash(args) => {
            let length = file_length_u32(&args.file);
            Some((
                "flash",
                Ok(Action::FlashProgram {
                    file: args.file.clone(),
                    address: args.address,
                    length,
                }),
            ))
        }
        Commands::Erase(args) => Some(("erase", erase_action(args))),
        Commands::Break(sub) => match &sub.command {
            BreakCommand::Set(args) => Some((
                "break set",
                Ok(Action::SetBreakpoint {
                    address: args.address,
                }),
            )),
            BreakCommand::Clear(args) => Some((
                "break clear",
                Ok(Action::ClearBreakpoint {
                    address: args.address,
                }),
            )),
            BreakCommand::List => None,
        },
        _ => None,
    }
}

fn finish<T: Serialize>(
    command: &str,
    result: Result<T, ErrorInfo>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match result {
        Ok(report) => match serde_json::to_value(&report) {
            Ok(value) => {
                if json {
                    if let Err(message) = write_json(stdout, &value) {
                        let _ = writeln!(stderr, "输出序列化失败：{message}");
                        return ExitCode::Usage.as_i32();
                    }
                } else {
                    render_human(command, &value, stdout);
                }
                ExitCode::Success.as_i32()
            }
            Err(err) => emit_error(
                &ErrorInfo::internal(format!("序列化输出失败：{err}")),
                json,
                stdout,
                stderr,
            ),
        },
        Err(err) => emit_error(&err, json, stdout, stderr),
    }
}

fn finish_status(
    command: &str,
    result: Result<(), ErrorInfo>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match result {
        Ok(()) => finish(
            command,
            Ok(serde_json::json!({ "status": "ok", "command": command })),
            json,
            stdout,
            stderr,
        ),
        Err(err) => emit_error(&err, json, stdout, stderr),
    }
}

fn emit_plan(plan: &PlanReport, json: bool, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    match serde_json::to_value(plan) {
        Ok(value) => {
            if json {
                if let Err(message) = write_json(stdout, &value) {
                    let _ = writeln!(stderr, "输出序列化失败：{message}");
                    return ExitCode::Usage.as_i32();
                }
            } else {
                render_plan(plan, stdout);
            }
            ExitCode::Success.as_i32()
        }
        Err(err) => emit_error(
            &ErrorInfo::internal(format!("序列化计划失败：{err}")),
            json,
            stdout,
            stderr,
        ),
    }
}

fn emit_error(err: &ErrorInfo, json: bool, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    if json {
        let _ = write_json(stdout, err);
    } else {
        let _ = writeln!(
            stderr,
            "error[{} / {}]: {}",
            err.code, err.category, err.message
        );
        if !err.next_action.is_empty() {
            let _ = writeln!(stderr, "next_action: {}", err.next_action);
        }
        if err.requires_confirmation {
            let _ = writeln!(stderr, "requires_confirmation: true");
        }
    }
    err.exit_code().as_i32()
}

fn write_json<T: Serialize>(out: &mut dyn Write, value: &T) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|err| err.to_string())?;
    writeln!(out, "{text}").map_err(|err| err.to_string())
}

fn render_plan(plan: &PlanReport, out: &mut dyn Write) {
    let _ = writeln!(out, "dry-run 计划：{}", plan.command);
    let action_json = serde_json::to_string(&plan.action).unwrap_or_else(|_| "{}".to_owned());
    let _ = writeln!(out, "  action: {} {}", plan.action.name(), action_json);
    let _ = writeln!(
        out,
        "  safety: {} / {} (requires_confirmation={})",
        plan.safety.level, plan.safety.decision, plan.safety.requires_confirmation
    );
    let _ = writeln!(out, "  reason: {}", plan.safety.reason);
    if let Some(target) = &plan.target {
        let _ = writeln!(
            out,
            "  target: {} (flash {}KiB@0x{:08X}, sram {}KiB@0x{:08X})",
            target.part,
            target.flash_size / 1024,
            target.flash_base,
            target.ram_size / 1024,
            target.ram_base
        );
    }
    if let Some(session) = &plan.session_id {
        let _ = writeln!(out, "  session_id: {session}");
    }
    let _ = writeln!(out, "  note: {}", plan.note);
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("-")
}

fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn format_hex_addr(value: Option<u64>) -> String {
    value
        .map(|addr| format!("0x{addr:08X}"))
        .unwrap_or_else(|| "-".to_owned())
}

fn format_breakpoints(value: &Value) -> String {
    value
        .get("breakpoints")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_u64)
                .map(|addr| format!("0x{addr:08X}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn render_human(command: &str, value: &Value, out: &mut dyn Write) {
    match command {
        "doctor" => {
            let backend = &value["backend"];
            let target = &value["target"];
            let evidence = &value["evidence"];
            let _ = writeln!(out, "EmbedPilot doctor: 成功");
            let _ = writeln!(
                out,
                "  backend: {} ({}) serial={}",
                str_field(backend, "name"),
                str_field(backend, "implementation"),
                backend["serial"].as_str().unwrap_or("-")
            );
            let _ = writeln!(
                out,
                "  target: {} {} | flash {}KiB@{} sram {}KiB@{}",
                str_field(target, "part"),
                str_field(target, "cpu"),
                u64_field(target, "flash_size").unwrap_or(0) / 1024,
                format_hex_addr(u64_field(target, "flash_base")),
                u64_field(target, "ram_size").unwrap_or(0) / 1024,
                format_hex_addr(u64_field(target, "ram_base"))
            );
            if let Some(checks) = value["checks"].as_array() {
                for check in checks {
                    let _ = writeln!(
                        out,
                        "  [{}] {}: {}",
                        str_field(check, "status"),
                        str_field(check, "name"),
                        str_field(check, "detail")
                    );
                }
            }
            let _ = writeln!(
                out,
                "  evidence_id={} session_id={} stop_id={} confidence={}",
                str_field(evidence, "evidence_id"),
                str_field(evidence, "session_id"),
                u64_field(value, "stop_id").unwrap_or(0),
                str_field(evidence, "confidence")
            );
        }
        "connect" => {
            let _ = writeln!(
                out,
                "connect 成功：session_id={} stop_id={} backend={}",
                str_field(value, "session_id"),
                u64_field(value, "stop_id").unwrap_or(0),
                str_field(&value["backend"], "name")
            );
            let _ = writeln!(
                out,
                "  target={} probe_serial={} lease_id={}",
                str_field(&value["target"], "part"),
                value["probe_serial"].as_str().unwrap_or("-"),
                str_field(&value["lease"], "lease_id")
            );
        }
        "disconnect" => {
            let _ = writeln!(
                out,
                "disconnect：session_id={} disconnected={} stop_id={}",
                str_field(value, "session_id"),
                value["disconnected"].as_bool().unwrap_or(false),
                u64_field(value, "stop_id").unwrap_or(0)
            );
        }
        "halt" | "run" | "step" | "reset" => {
            let _ = writeln!(
                out,
                "{}：session_id={} state={} stop_id={} stop_reason={} pc={}",
                command,
                str_field(value, "session_id"),
                str_field(value, "state"),
                u64_field(value, "stop_id").unwrap_or(0),
                value["stop_reason"].as_str().unwrap_or("-"),
                format_hex_addr(u64_field(value, "pc"))
            );
        }
        "state" => {
            let _ = writeln!(
                out,
                "state：session_id={} state={} stop_id={} stop_reason={}",
                str_field(value, "session_id"),
                str_field(value, "state"),
                u64_field(value, "stop_id").unwrap_or(0),
                value["stop_reason"].as_str().unwrap_or("-")
            );
            if let Some(regs) = value["registers"].as_object() {
                let pc = regs.get("pc").and_then(Value::as_u64);
                let sp = regs.get("sp").and_then(Value::as_u64);
                let lr = regs.get("lr").and_then(Value::as_u64);
                let _ = writeln!(
                    out,
                    "  registers: pc={} sp={} lr={}",
                    format_hex_addr(pc),
                    format_hex_addr(sp),
                    format_hex_addr(lr)
                );
            }
            let fault = &value["fault_registers"];
            if fault.is_object() {
                let _ = writeln!(
                    out,
                    "  fault_registers: cfsr=0x{:08X} hfsr=0x{:08X} bfar=0x{:08X}",
                    u64_field(fault, "cfsr").unwrap_or(0),
                    u64_field(fault, "hfsr").unwrap_or(0),
                    u64_field(fault, "bfar").unwrap_or(0)
                );
            }
            let breakpoints = format_breakpoints(value);
            let _ = writeln!(out, "  breakpoints: [{}]", breakpoints);
        }
        "diagnose" => {
            let fault = &value["fault_registers"];
            let _ = writeln!(
                out,
                "diagnose：session_id={} state={} stop_id={} fault_detected={}",
                str_field(value, "session_id"),
                str_field(value, "state"),
                u64_field(value, "stop_id").unwrap_or(0),
                value["fault_detected"].as_bool().unwrap_or(false)
            );
            let _ = writeln!(
                out,
                "  fault_registers: cfsr=0x{:08X} hfsr=0x{:08X} dfsr=0x{:08X} mmfar=0x{:08X} bfar=0x{:08X}",
                u64_field(fault, "cfsr").unwrap_or(0),
                u64_field(fault, "hfsr").unwrap_or(0),
                u64_field(fault, "dfsr").unwrap_or(0),
                u64_field(fault, "mmfar").unwrap_or(0),
                u64_field(fault, "bfar").unwrap_or(0)
            );
            let frame = if value["exception_frame"].is_null() {
                "none"
            } else {
                "present"
            };
            let _ = writeln!(
                out,
                "  pc={} exception_frame={}",
                format_hex_addr(u64_field(value, "pc")),
                frame
            );
            let _ = writeln!(out, "  note: {}", str_field(value, "note"));
        }
        "read-mem" => {
            let _ = writeln!(
                out,
                "read-mem：address={} length={} stop_id={}",
                format_hex_addr(u64_field(value, "address")),
                u64_field(value, "length").unwrap_or(0),
                u64_field(value, "stop_id").unwrap_or(0)
            );
            if let Some(hex) = value["data_hex"].as_str() {
                let _ = writeln!(out, "  data_hex: {hex}");
            }
            if let Some(artifact) = value["artifact"].as_object() {
                let _ = writeln!(
                    out,
                    "  artifact: {} (artifact_id={})",
                    str_field(&value["artifact"], "file"),
                    str_field(&value["artifact"], "artifact_id")
                );
                let _ = writeln!(
                    out,
                    "  summary: {}",
                    str_field(&value["artifact"], "summary")
                );
                let _ = writeln!(
                    out,
                    "  artifact keys: {}",
                    artifact.keys().cloned().collect::<Vec<_>>().join(",")
                );
            }
        }
        "write-mem" => {
            let _ = writeln!(
                out,
                "write-mem：address={} bytes_written={} verified={} stop_id={}",
                format_hex_addr(u64_field(value, "address")),
                u64_field(value, "bytes_written").unwrap_or(0),
                value["verified"].as_bool().unwrap_or(false),
                u64_field(value, "stop_id").unwrap_or(0)
            );
        }
        "break set" => {
            let _ = writeln!(
                out,
                "break set：address={} index={} stop_id={}",
                format_hex_addr(u64_field(&value["breakpoint"], "address")),
                u64_field(&value["breakpoint"], "index").unwrap_or(0),
                u64_field(value, "stop_id").unwrap_or(0)
            );
            let _ = writeln!(out, "  breakpoints: [{}]", format_breakpoints(value));
        }
        "break clear" | "break list" => {
            let _ = writeln!(
                out,
                "{}：stop_id={} breakpoints=[{}]",
                command,
                u64_field(value, "stop_id").unwrap_or(0),
                format_breakpoints(value)
            );
        }
        _ => {
            if let Ok(text) = serde_json::to_string_pretty(value) {
                let _ = writeln!(out, "{text}");
            }
        }
    }
}
