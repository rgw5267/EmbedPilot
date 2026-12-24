//! CLI parsing, dispatch through the resident daemon IPC client and output rendering.

use std::ffi::{OsStr, OsString};
use std::io::Write;
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Parser;
use ep_core::{codes, BackendKind, ErrorInfo, ExitCode, SessionId};
use ep_daemon::{
    resolve_pipe_name, Action, Daemon, DaemonClient, DaemonServerConfig, DaemonStartReport,
    DaemonStatusReport, DaemonStopReport, PlanReport, RpcOptions, RunningDaemonServer,
    PROTOCOL_VERSION,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::args::{BreakCommand, Cli, Commands, DaemonCommand, EraseArgs};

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
    let pipe_name = resolve_pipe_name(cli.global.pipe.as_deref());
    let client = DaemonClient::new(&pipe_name);
    let no_auto = cli.global.no_auto_daemon || env_flag_enabled("EMBEDPILOT_NO_AUTO_DAEMON");

    let probe_open = matches!(&cli.command, Commands::Doctor(args) if args.probe_open);
    let rpc_opts = RpcOptions {
        timeout_ms: Some(cli.global.timeout.saturating_mul(1000)),
        session: session_id.clone(),
        probe: normalize_optional(cli.global.probe.clone()),
        target: normalize_optional(cli.global.target.clone()),
        attach_only: cli.global.attach_only,
        confirm: cli.global.confirm,
        confirm_flash: cli.global.confirm_flash,
        probe_open,
    };
    let client_timeout = Duration::from_secs(cli.global.timeout.saturating_add(30).max(10));

    // Daemon lifecycle management commands do not auto-start a daemon.
    if let Commands::Daemon(sub) = &cli.command {
        return execute_daemon(&client, &pipe_name, &sub.command, json, stdout, stderr);
    }

    // Commands scheduled for later milestones stay unimplemented placeholders.
    if let Some((feature, milestone)) = unimplemented_feature(&cli.command) {
        return emit_error(
            &ErrorInfo::feature_unimplemented(feature, milestone),
            json,
            stdout,
            stderr,
        );
    }

    // Dry-run sends the plan request through the daemon (no target access).
    if cli.global.dry_run {
        if let Some((command, action_result)) = dry_run_action(&cli.command) {
            let action = match action_result {
                Ok(action) => action,
                Err(err) => return emit_error(&err, json, stdout, stderr),
            };
            if let Err(err) = ensure_daemon(&client, &pipe_name, no_auto) {
                return emit_error(&err, json, stdout, stderr);
            }
            let params = json!({
                "backend": backend,
                "command": command,
                "action": action,
                "session": session_id,
            });
            return match client.request("plan", params, client_timeout) {
                Ok(value) => match serde_json::from_value::<PlanReport>(value) {
                    Ok(plan) => emit_plan(&plan, json, stdout, stderr),
                    Err(err) => emit_error(
                        &ErrorInfo::protocol_error(format!("解析 plan 响应失败：{err}")),
                        json,
                        stdout,
                        stderr,
                    ),
                },
                Err(err) => emit_error(&err, json, stdout, stderr),
            };
        }
    }

    // Validate erase arguments locally before touching the daemon.
    if let Commands::Erase(args) = &cli.command {
        if let Err(err) = erase_action(args) {
            return emit_error(&err, json, stdout, stderr);
        }
    }

    if let Err(err) = ensure_daemon(&client, &pipe_name, no_auto) {
        return emit_error(&err, json, stdout, stderr);
    }

    let (display_command, result) = match &cli.command {
        Commands::Doctor(_) => (
            "doctor",
            client.request(
                "doctor",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Connect => (
            "connect",
            client.request(
                "connect",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Disconnect => (
            "disconnect",
            client.request(
                "disconnect",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Flash(args) => {
            let length = file_length_u32(&args.file);
            (
                "flash",
                client.request(
                    "flash",
                    json!({
                        "backend": backend,
                        "file": args.file,
                        "address": args.address,
                        "length": length,
                        "opts": rpc_opts,
                    }),
                    client_timeout,
                ),
            )
        }
        Commands::Erase(args) => {
            let params = match erase_action(args) {
                Ok(Action::ChipErase) => json!({
                    "backend": backend,
                    "chip_erase": true,
                    "address": null,
                    "length": null,
                    "opts": rpc_opts,
                }),
                Ok(Action::FlashErase { address, length }) => json!({
                    "backend": backend,
                    "chip_erase": false,
                    "address": address,
                    "length": length,
                    "opts": rpc_opts,
                }),
                Ok(_) => unreachable!("erase_action only produces erase actions"),
                Err(err) => return emit_error(&err, json, stdout, stderr),
            };
            ("erase", client.request("erase", params, client_timeout))
        }
        Commands::Run => (
            "run",
            client.request(
                "run",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Halt => (
            "halt",
            client.request(
                "halt",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Step(args) => (
            "step",
            client.request(
                "step",
                json!({ "backend": backend, "count": args.count, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Reset => (
            "reset",
            client.request(
                "reset",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::State => (
            "state",
            client.request(
                "state",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::Diagnose => (
            "diagnose",
            client.request(
                "diagnose",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        ),
        Commands::ReadMem(args) => (
            "read-mem",
            client.request(
                "read_mem",
                json!({
                    "backend": backend,
                    "address": args.address,
                    "length": args.length,
                    "opts": rpc_opts,
                }),
                client_timeout,
            ),
        ),
        Commands::WriteMem(args) => (
            "write-mem",
            client.request(
                "write_mem",
                json!({
                    "backend": backend,
                    "address": args.address,
                    "data": args.data.0,
                    "opts": rpc_opts,
                }),
                client_timeout,
            ),
        ),
        Commands::Break(sub) => match &sub.command {
            BreakCommand::Set(args) => (
                "break set",
                client.request(
                    "break_set",
                    json!({
                        "backend": backend,
                        "address": args.address,
                        "opts": rpc_opts,
                    }),
                    client_timeout,
                ),
            ),
            BreakCommand::Clear(args) => (
                "break clear",
                client.request(
                    "break_clear",
                    json!({
                        "backend": backend,
                        "address": args.address,
                        "opts": rpc_opts,
                    }),
                    client_timeout,
                ),
            ),
            BreakCommand::List => (
                "break list",
                client.request(
                    "break_list",
                    json!({ "backend": backend, "opts": rpc_opts }),
                    client_timeout,
                ),
            ),
        },
        Commands::Daemon(_)
        | Commands::Svd(_)
        | Commands::Periph(_)
        | Commands::Rtt(_)
        | Commands::Serial(_)
        | Commands::Sample(_)
        | Commands::Skill(_) => unreachable!("handled above"),
    };

    finish_value(display_command, result, json, stdout, stderr)
}

fn execute_daemon(
    client: &DaemonClient,
    pipe_name: &str,
    command: &DaemonCommand,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match command {
        DaemonCommand::Run => {
            let config = DaemonServerConfig {
                pipe_name: pipe_name.to_owned(),
                daemon: Daemon::new(),
            };
            match RunningDaemonServer::start(config) {
                Ok(server) => {
                    server.wait();
                    ExitCode::Success.as_i32()
                }
                Err(err) => emit_error(&err, json, stdout, stderr),
            }
        }
        DaemonCommand::Start => {
            if let Ok(status) = client.status() {
                if status.running {
                    let report = DaemonStartReport {
                        endpoint: status.endpoint,
                        pid: status.pid,
                        started: false,
                        already_running: true,
                    };
                    return emit_serializable_value(
                        "daemon start",
                        Ok(report),
                        json,
                        stdout,
                        stderr,
                    );
                }
            }
            if let Err(err) = spawn_daemon_background(pipe_name) {
                return emit_error(&err, json, stdout, stderr);
            }
            match wait_for_daemon(client, Duration::from_secs(8)) {
                Ok(status) => {
                    let report = DaemonStartReport {
                        endpoint: status.endpoint,
                        pid: status.pid,
                        started: true,
                        already_running: false,
                    };
                    emit_serializable_value("daemon start", Ok(report), json, stdout, stderr)
                }
                Err(err) => emit_error(&err, json, stdout, stderr),
            }
        }
        DaemonCommand::Status => match client.status() {
            Ok(status) => {
                emit_serializable_value("daemon status", Ok(status), json, stdout, stderr)
            }
            Err(err) if err.code == codes::DAEMON_UNAVAILABLE => {
                let report = DaemonStatusReport {
                    running: false,
                    pid: None,
                    endpoint: client.endpoint(),
                    protocol_version: PROTOCOL_VERSION,
                    uptime_ms: 0,
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                    active_sessions: Vec::new(),
                    active_leases: Vec::new(),
                    safety_policy_defaults: Daemon::new().safety_policy_summary(),
                };
                emit_serializable_value("daemon status", Ok(report), json, stdout, stderr)
            }
            Err(err) => emit_error(&err, json, stdout, stderr),
        },
        DaemonCommand::Stop => match client.shutdown() {
            Ok(_) => {
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline && client.is_running() {
                    std::thread::sleep(Duration::from_millis(30));
                }
                let report = DaemonStopReport {
                    endpoint: client.endpoint(),
                    stopped: true,
                    was_running: true,
                };
                emit_serializable_value("daemon stop", Ok(report), json, stdout, stderr)
            }
            Err(err) if err.code == codes::DAEMON_UNAVAILABLE => {
                let report = DaemonStopReport {
                    endpoint: client.endpoint(),
                    stopped: false,
                    was_running: false,
                };
                emit_serializable_value("daemon stop", Ok(report), json, stdout, stderr)
            }
            Err(err) => emit_error(&err, json, stdout, stderr),
        },
    }
}

fn spawn_daemon_background(pipe_name: &str) -> Result<(), ErrorInfo> {
    let exe = std::env::current_exe().map_err(|err| {
        ErrorInfo::daemon_unavailable(
            format!("无法定位当前 embedpilot 可执行文件：{err}"),
            "使用绝对路径调用 embedpilot，或手动执行 `embedpilot daemon start`",
        )
    })?;
    let log_dir = std::env::temp_dir().join("embedpilot").join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("daemon.log");
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok();

    #[cfg(windows)]
    {
        // `std::process::Command` inherits every inheritable handle on Windows,
        // which would leak the CLI caller's captured stdout/stderr pipes into
        // the detached daemon and block callers reading until EOF. `win-custody`
        // passes an explicit `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (only NUL +
        // optional log file) without any `unsafe` in this crate.
        use win_custody::{null_device, Launch};

        let null = null_device().map_err(|err| {
            ErrorInfo::daemon_unavailable(
                format!("无法打开 NUL 设备用于后台 daemon 标准流：{err}"),
                "重试或手动运行 `embedpilot daemon run`",
            )
        })?;
        let mut launch = Launch::new(&exe);
        launch.args(["--pipe", pipe_name, "daemon", "run"]);
        launch.env("EMBEDPILOT_NO_AUTO_DAEMON", "1");
        launch.stdin(&null);
        launch.stdout(&null);
        if let Some(file) = &log_file {
            launch.stderr(file);
        } else {
            launch.stderr(&null);
        }
        // DETACHED_PROCESS | CREATE_NO_WINDOW
        launch.creation_flags(0x0800_0008);
        let child = launch.spawn().map_err(|err| {
            ErrorInfo::daemon_unavailable(
                format!("无法启动后台 daemon：{err}"),
                "检查可执行文件权限后重试，或手动运行 `embedpilot daemon run` 查看错误",
            )
        })?;
        // Detach: closing the process handle does not terminate the daemon.
        drop(child);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(&exe);
        command
            .arg("--pipe")
            .arg(pipe_name)
            .arg("daemon")
            .arg("run");
        command.stdin(Stdio::null()).stdout(Stdio::null());
        if let Some(file) = log_file {
            command.stderr(Stdio::from(file));
        } else {
            command.stderr(Stdio::null());
        }
        command.process_group(0);
        command.env("EMBEDPILOT_NO_AUTO_DAEMON", "1");
        let child = command.spawn().map_err(|err| {
            ErrorInfo::daemon_unavailable(
                format!("无法启动后台 daemon：{err}"),
                "检查可执行文件权限后重试，或手动运行 `embedpilot daemon run` 查看错误",
            )
        })?;
        drop(child);
    }

    Ok(())
}

fn ensure_daemon(client: &DaemonClient, pipe_name: &str, no_auto: bool) -> Result<(), ErrorInfo> {
    if client
        .request("ping", json!({}), Duration::from_millis(500))
        .is_ok()
    {
        return Ok(());
    }
    if no_auto {
        return Err(ErrorInfo::daemon_unavailable(
            format!(
                "daemon 未运行（{}），且已通过 --no-auto-daemon / EMBEDPILOT_NO_AUTO_DAEMON 禁用自动拉起",
                client.endpoint()
            ),
            "先执行 `embedpilot daemon start`（可用 --pipe 指定端点），或去掉 --no-auto-daemon",
        ));
    }
    spawn_daemon_background(pipe_name)?;
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if client
            .request("ping", json!({}), Duration::from_millis(500))
            .is_ok()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ErrorInfo::daemon_unavailable(
                format!("daemon 未在 6 秒内就绪（{}）", client.endpoint()),
                "执行 `embedpilot daemon run` 查看前台错误日志，或检查 --pipe / EMBEDPILOT_DAEMON_PIPE",
            ));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn wait_for_daemon(
    client: &DaemonClient,
    timeout: Duration,
) -> Result<DaemonStatusReport, ErrorInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        if client
            .request("ping", json!({}), Duration::from_millis(300))
            .is_ok()
        {
            return client.status();
        }
        if Instant::now() >= deadline {
            return Err(ErrorInfo::daemon_unavailable(
                format!(
                    "daemon 未在 {} ms 内就绪（{}）",
                    timeout.as_millis(),
                    client.endpoint()
                ),
                "执行 `embedpilot daemon run` 查看前台错误日志",
            ));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn env_flag_enabled(key: &str) -> bool {
    std::env::var(key)
        .map(|value| {
            let v = value.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "yes"
        })
        .unwrap_or(false)
}

fn normalize_optional(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn unimplemented_feature(command: &Commands) -> Option<(&'static str, &'static str)> {
    match command {
        Commands::Svd(sub) => Some((
            match &sub.command {
                crate::args::SvdCommand::List(_) => "svd list",
                crate::args::SvdCommand::Get(_) => "svd get",
            },
            "M2",
        )),
        Commands::Periph(_) => Some(("periph", "M2")),
        Commands::Rtt(sub) => Some((
            match &sub.command {
                crate::args::RttCommand::Read(_) => "rtt read",
                crate::args::RttCommand::Stream(_) => "rtt stream",
            },
            "M3",
        )),
        Commands::Serial(sub) => Some((
            match &sub.command {
                crate::args::SerialCommand::List => "serial list",
                crate::args::SerialCommand::Capture(_) => "serial capture",
            },
            "M3",
        )),
        Commands::Sample(_) => Some(("sample", "M3")),
        Commands::Skill(sub) => Some((
            match &sub.command {
                crate::args::SkillCommand::Install(_) => "skill install",
            },
            "M4",
        )),
        _ => None,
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

fn finish_value(
    command: &str,
    result: Result<Value, ErrorInfo>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match result {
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
        Err(err) => emit_error(&err, json, stdout, stderr),
    }
}

fn emit_serializable_value<T: Serialize>(
    command: &str,
    result: Result<T, ErrorInfo>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match result {
        Ok(value) => match serde_json::to_value(&value) {
            Ok(value) => finish_value(command, Ok(value), json, stdout, stderr),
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
            if let Some(env) = value["environment"].as_object() {
                let probe_rs = &env["probe_rs"];
                let _ = writeln!(
                    out,
                    "  environment: probe-rs={} probes={} jlink_gdb_bin={} openocd_bin={} winusb_auto_switch={}",
                    str_field(probe_rs, "probe_rs_version"),
                    u64_field(probe_rs, "count").unwrap_or(0),
                    env["jlink_gdb_server"]["found"].as_bool().unwrap_or(false),
                    env["openocd"]["found"].as_bool().unwrap_or(false),
                    env["driver_guidance"]["winusb_auto_switch"]
                        .as_bool()
                        .unwrap_or(false)
                );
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
                "  target={} probe_serial={} lease_id={} attach_only={}",
                str_field(&value["target"], "part"),
                value["probe_serial"].as_str().unwrap_or("-"),
                str_field(&value["lease"], "lease_id"),
                value["attach_only"].as_bool().unwrap_or(false)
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
        "flash" => {
            let _ = writeln!(
                out,
                "flash：session_id={} stop_id={} file={} address={} bytes_written={} verified={}",
                str_field(value, "session_id"),
                u64_field(value, "stop_id").unwrap_or(0),
                str_field(value, "file"),
                format_hex_addr(u64_field(value, "address")),
                u64_field(value, "bytes_written").unwrap_or(0),
                value["verified"].as_bool().unwrap_or(false)
            );
        }
        "erase" => {
            let _ = writeln!(
                out,
                "erase：session_id={} stop_id={} chip_erase={} address={} length={} verified={}",
                str_field(value, "session_id"),
                u64_field(value, "stop_id").unwrap_or(0),
                value["chip_erase"].as_bool().unwrap_or(false),
                format_hex_addr(u64_field(value, "address")),
                u64_field(value, "length").unwrap_or(0),
                value["verified"].as_bool().unwrap_or(false)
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
        "daemon start" => {
            let _ = writeln!(
                out,
                "daemon start：endpoint={} pid={} started={} already_running={}",
                str_field(value, "endpoint"),
                value["pid"]
                    .as_u64()
                    .map_or_else(|| "-".to_owned(), |p| p.to_string()),
                value["started"].as_bool().unwrap_or(false),
                value["already_running"].as_bool().unwrap_or(false)
            );
        }
        "daemon status" => {
            let _ = writeln!(
                out,
                "daemon status：running={} pid={} endpoint={} uptime_ms={}",
                value["running"].as_bool().unwrap_or(false),
                value["pid"]
                    .as_u64()
                    .map_or_else(|| "-".to_owned(), |p| p.to_string()),
                str_field(value, "endpoint"),
                u64_field(value, "uptime_ms").unwrap_or(0)
            );
            if let Some(sessions) = value["active_sessions"].as_array() {
                let _ = writeln!(out, "  active_sessions: {}", sessions.len());
            }
            if let Some(leases) = value["active_leases"].as_array() {
                let _ = writeln!(out, "  active_leases: {}", leases.len());
            }
        }
        "daemon stop" => {
            let _ = writeln!(
                out,
                "daemon stop：endpoint={} was_running={} stopped={}",
                str_field(value, "endpoint"),
                value["was_running"].as_bool().unwrap_or(false),
                value["stopped"].as_bool().unwrap_or(false)
            );
        }
        _ => {
            if let Ok(text) = serde_json::to_string_pretty(value) {
                let _ = writeln!(out, "{text}");
            }
        }
    }
}
