//! CLI parsing, dispatch through the resident daemon IPC client and output rendering.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::Stdio;
use std::time::{Duration, Instant};

use clap::Parser;
use ep_core::{codes, BackendKind, ErrorInfo, ExitCode, SessionId};
use ep_daemon::{
    resolve_pipe_name, Action, Daemon, DaemonClient, DaemonServerConfig, DaemonStartReport,
    DaemonStatusReport, DaemonStopReport, PeriphReadReport, PeriphRegisterValue, PlanReport,
    RpcOptions, RunningDaemonServer, SvdGetReport, SvdListReport, SymbolReport, PROTOCOL_VERSION,
};
use ep_target::{
    decode_register, find_peripheral, find_register, list_peripherals, load_elf_file,
    load_svd_file, resolve_svd_path,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::args::{
    AuditCommand, BreakCommand, Cli, Commands, DaemonCommand, EraseArgs, SkillCommand, SvdCommand,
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
    let pipe_name = resolve_pipe_name(cli.global.pipe.as_deref());
    let client = DaemonClient::new(&pipe_name);
    let no_auto = cli.global.no_auto_daemon || env_flag_enabled("EMBEDPILOT_NO_AUTO_DAEMON");
    let no_web = cli.global.no_web || env_flag_enabled("EMBEDPILOT_NO_WEB");

    let probe_open = matches!(&cli.command, Commands::Doctor(args) if args.probe_open);
    let rpc_opts = RpcOptions {
        timeout_ms: Some(cli.global.timeout.saturating_mul(1000)),
        session: session_id.clone(),
        probe: normalize_optional(cli.global.probe.clone()),
        target: normalize_optional(cli.global.target.clone()),
        attach_only: cli.global.attach_only,
        speed_khz: cli.global.speed,
        openocd_target_cfg: normalize_optional(cli.global.openocd_target_cfg.clone()),
        confirm: cli.global.confirm,
        confirm_flash: cli.global.confirm_flash,
        confirm_chip_erase: cli.global.confirm_chip_erase,
        probe_open,
        elf: normalize_optional(cli.global.elf.clone()),
        svd: normalize_optional(cli.global.svd.clone()),
        depth: Some(cli.global.depth),
        dry_run: cli.global.dry_run,
    };
    let client_timeout = Duration::from_secs(cli.global.timeout.saturating_add(30).max(10));

    // Daemon lifecycle management commands do not auto-start a daemon.
    if let Commands::Daemon(sub) = &cli.command {
        return execute_daemon(
            &client,
            &pipe_name,
            cli.global.audit_dir.as_deref(),
            no_web,
            &sub.command,
            json,
            stdout,
            stderr,
        );
    }

    // `skill install` is pure local file IO of compile-time embedded files.
    if let Commands::Skill(sub) = &cli.command {
        match &sub.command {
            SkillCommand::Install(args) => {
                let res = crate::skill_install::install_skill(args.dir.as_deref());
                return finish_value("skill install", res, json, stdout, stderr);
            }
        }
    }

    // `pack import/list` 是纯本地 Pack/缓存操作，不连接或拉起 daemon。
    if let Commands::Pack(sub) = &cli.command {
        use crate::args::PackCommand;
        let res = match &sub.command {
            PackCommand::Import(args) => ep_probe::import_pack(
                std::path::Path::new(&args.pack),
                args.target.as_deref(),
                args.dir.as_deref().map(std::path::Path::new),
            )
            .and_then(|r| to_json_value(&r)),
            PackCommand::List(args) => {
                ep_probe::list_imported_targets(args.dir.as_deref().map(std::path::Path::new))
                    .and_then(|r| to_json_value(&r))
            }
        };
        let label = match &sub.command {
            PackCommand::Import(_) => "pack import",
            PackCommand::List(_) => "pack list",
        };
        return finish_value(label, res, json, stdout, stderr);
    }

    // `setup` 是纯本地环境检查/配置，绝不连接或拉起 daemon。
    if let Commands::Setup(args) = &cli.command {
        let res = crate::setup::run_setup(args);
        return finish_value("setup", res, json, stdout, stderr);
    }

    // Offline commands never require the daemon or probe.
    match &cli.command {
        Commands::Svd(_) => {
            return match svd_command_value(&cli) {
                Ok((command, value)) => finish_value(command, Ok(value), json, stdout, stderr),
                Err(err) => emit_error(&err, json, stdout, stderr),
            };
        }
        Commands::Symbol(args) if session_id.is_none() => {
            let result = symbol_offline_value(&cli, args);
            return finish_value("symbol", result, json, stdout, stderr);
        }
        Commands::Periph(args) if args.raw_value.is_some() => {
            let result = periph_raw_offline_value(&cli, args);
            return finish_value("periph", result, json, stdout, stderr);
        }
        _ => {}
    }

    // `serial write --dry-run` never opens a port or touches the target:
    // compute payload locally and emit the L2 plan summary directly.
    if let Commands::Serial(serial_sub) = &cli.command {
        if let crate::args::SerialCommand::Write(wargs) = &serial_sub.command {
            if cli.global.dry_run {
                let bytes = if wargs.hex {
                    match ep_daemon::parse_hex_data(&wargs.data) {
                        Ok(b) => b,
                        Err(err) => return emit_error(&err, json, stdout, stderr),
                    }
                } else {
                    wargs.data.as_bytes().to_vec()
                };
                let value = json!({
                    "dry_run": true,
                    "bytes_written": bytes.len(),
                    "port": wargs.port.trim(),
                    "baud": wargs.baud,
                    "capture_ms": wargs.capture_ms,
                    "warnings": [
                        format!("dry-run：计划以 {} 8N1 向串口写入 {} 字节（L2 激励注入，正式执行需 --confirm），未打开串口、未发送数据", wargs.baud, bytes.len())
                    ]
                });
                return finish_value("serial write", Ok(value), json, stdout, stderr);
            }
        }
    }

    if let Commands::Audit(sub) = &cli.command {
        return execute_audit(
            &client, &cli, sub, &pipe_name, no_auto, no_web, json, stdout, stderr,
        );
    }

    if let Commands::Web(args) = &cli.command {
        return execute_web(
            &client,
            &pipe_name,
            no_auto,
            cli.global.audit_dir.as_deref(),
            args.open,
            json,
            stdout,
            stderr,
        );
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
            if let Err(err) = ensure_daemon(
                &client,
                &pipe_name,
                no_auto,
                cli.global.audit_dir.as_deref(),
                no_web,
            ) {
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

    if let Err(err) = validate_m3_local(&cli) {
        return emit_error(&err, json, stdout, stderr);
    }

    if let Err(err) = ensure_daemon(
        &client,
        &pipe_name,
        no_auto,
        cli.global.audit_dir.as_deref(),
        no_web,
    ) {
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
        Commands::Rtos(sub) => match &sub.command {
            crate::args::RtosCommand::Tasks(targs) => {
                let mut opts_with_elf = rpc_opts.clone();
                if targs.elf.is_some() {
                    opts_with_elf.elf = normalize_optional(targs.elf.clone());
                }
                (
                    "rtos tasks",
                    client.request(
                        "rtos_tasks",
                        json!({
                            "backend": backend,
                            "halt": targs.halt,
                            "rtos": targs.rtos,
                            "opts": opts_with_elf,
                        }),
                        client_timeout,
                    ),
                )
            }
        },
        Commands::Core(sub) => match &sub.command {
            crate::args::CoreCommand::Dump(cargs) => {
                if cargs.address.is_some() ^ cargs.length.is_some() {
                    return emit_error(
                        &ErrorInfo::invalid_argument(
                            "core dump 指定 --address 时必须同时指定 --length",
                        ),
                        json,
                        stdout,
                        stderr,
                    );
                }
                let mut opts_with_elf = rpc_opts.clone();
                if cargs.elf.is_some() {
                    opts_with_elf.elf = normalize_optional(cargs.elf.clone());
                }
                (
                    "core dump",
                    client.request(
                        "core_dump",
                        json!({
                            "backend": backend,
                            "address": cargs.address,
                            "length": cargs.length,
                            "all_sram": cargs.all_sram,
                            "include_flash": cargs.include_flash,
                            "halt": cargs.halt,
                            "out": normalize_optional(cargs.out.clone()),
                            "opts": opts_with_elf,
                        }),
                        client_timeout,
                    ),
                )
            }
        },
        Commands::Symbol(args) => (
            "symbol",
            client.request(
                "symbol",
                json!({
                    "backend": backend,
                    "name": args.name,
                    "address": args.address,
                    "opts": rpc_opts,
                }),
                client_timeout,
            ),
        ),
        Commands::Periph(args) => (
            "periph",
            client.request(
                "periph_read",
                json!({
                    "backend": backend,
                    "peripheral": args.peripheral,
                    "register": args.register,
                    "opts": rpc_opts,
                }),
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
        Commands::Rtt(_) | Commands::Serial(_) | Commands::Sample(_) => {
            return execute_m3_command(
                &client,
                &cli,
                backend,
                &rpc_opts,
                &session_id,
                client_timeout,
                json,
                stdout,
                stderr,
            );
        }
        Commands::Daemon(_)
        | Commands::Svd(_)
        | Commands::Skill(_)
        | Commands::Pack(_)
        | Commands::Setup(_)
        | Commands::Audit(_)
        | Commands::Web(_) => {
            unreachable!("handled above")
        }
    };

    finish_value(display_command, result, json, stdout, stderr)
}

#[allow(clippy::too_many_arguments)]
fn execute_web(
    client: &DaemonClient,
    pipe_name: &str,
    no_auto: bool,
    audit_dir: Option<&str>,
    open_browser: bool,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if let Err(err) = ensure_daemon(client, pipe_name, no_auto, audit_dir, false) {
        return emit_error(&err, json, stdout, stderr);
    }
    let res = client.request(
        "web_info",
        json!({ "start": true }),
        Duration::from_secs(10),
    );
    match res {
        Ok(value) => {
            // Keep `web` JSON concise and stable: { running, url, listen, port } (+ token for scripts).
            let running = value
                .get("running")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let url = value.get("url").cloned().unwrap_or(Value::Null);
            let listen = value.get("listen").cloned().unwrap_or(json!("127.0.0.1"));
            let port = value.get("port").cloned().unwrap_or(Value::Null);
            let token = value.get("token").cloned();
            let mut clean = json!({
                "running": running,
                "url": url,
                "listen": listen,
                "port": port,
            });
            if let (Some(obj), Some(tok)) = (clean.as_object_mut(), token) {
                obj.insert("token".to_owned(), tok);
            }
            if open_browser {
                if let Some(url_str) = url.as_str() {
                    if let Err(warn) = open_url_in_browser(url_str) {
                        let _ = writeln!(
                            stderr,
                            "warning: 无法自动打开默认浏览器：{warn}；请手动复制 URL：{url_str}"
                        );
                    }
                }
            }
            if json {
                finish_value("web", Ok(clean), true, stdout, stderr)
            } else if let Some(url_str) = url.as_str() {
                let _ = writeln!(stdout, "{url_str}");
                ExitCode::Success.as_i32()
            } else {
                emit_error(
                    &ErrorInfo::daemon_unavailable(
                        format!("daemon Web GUI 服务未运行（{pipe_name}）"),
                        "确认启动 daemon 时未设置 EMBEDPILOT_NO_WEB=1，或执行 `embedpilot daemon stop` 后重试",
                    ),
                    false,
                    stdout,
                    stderr,
                )
            }
        }
        Err(err) => emit_error(&err, json, stdout, stderr),
    }
}

fn open_url_in_browser(url: &str) -> Result<(), String> {
    // URLs from our daemon are strictly http://127.0.0.1:<port>/#token=<hex>.
    if !url.starts_with("http://127.0.0.1:")
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(format!("拒绝打开非预期格式的 URL：`{url}`"));
    }
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/c", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("调用 cmd /c start 失败：{e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("cmd /c start 退出码 {:?}", status.code()))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("调用 open 失败：{e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("open 退出码 {:?}", status.code()))
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let status = Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("调用 xdg-open 失败：{e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("xdg-open 退出码 {:?}", status.code()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_audit(
    client: &DaemonClient,
    cli: &Cli,
    sub: &crate::args::AuditArgs,
    pipe_name: &str,
    no_auto: bool,
    no_web: bool,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if let Err(err) = ensure_daemon(
        client,
        pipe_name,
        no_auto,
        cli.global.audit_dir.as_deref(),
        no_web,
    ) {
        return emit_error(&err, json, stdout, stderr);
    }
    match &sub.command {
        AuditCommand::List(args) => {
            if let Some(lvl) = args.safety_level.as_deref() {
                let upper = lvl.trim().to_ascii_uppercase();
                if !matches!(upper.as_str(), "L0" | "L1" | "L2" | "L3" | "L4") {
                    let err = ErrorInfo::invalid_argument(format!(
                        "无效 --safety-level `{lvl}`（仅支持 L0 | L1 | L2 | L3 | L4）"
                    ));
                    return emit_error(&err, json, stdout, stderr);
                }
            }
            let limit = args.limit.min(1000);
            let res = client.request(
                "audit_list",
                json!({
                    "session": args.session,
                    "limit": limit,
                    "safety_level": args.safety_level,
                }),
                Duration::from_secs(15),
            );
            finish_value("audit list", res, json, stdout, stderr)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_daemon(
    client: &DaemonClient,
    pipe_name: &str,
    audit_dir: Option<&str>,
    no_web: bool,
    command: &DaemonCommand,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    match command {
        DaemonCommand::Run => {
            let mut daemon = Daemon::new().with_web_enabled(!no_web);
            if let Some(dir) = audit_dir.map(str::trim).filter(|s| !s.is_empty()) {
                daemon = daemon.with_audit_dir(PathBuf::from(dir));
            }
            let config = DaemonServerConfig {
                pipe_name: pipe_name.to_owned(),
                daemon,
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
            if let Err(err) = spawn_daemon_background(pipe_name, audit_dir, no_web) {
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

fn spawn_daemon_background(
    pipe_name: &str,
    audit_dir: Option<&str>,
    no_web: bool,
) -> Result<(), ErrorInfo> {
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
        let spawn_with_flags = |flags: u32| {
            let mut launch = Launch::new(&exe);
            launch.args(["--pipe", pipe_name, "daemon", "run"]);
            launch.env("EMBEDPILOT_NO_AUTO_DAEMON", "1");
            if no_web {
                launch.args(["--no-web"]);
            }
            if let Some(dir) = audit_dir.map(str::trim).filter(|s| !s.is_empty()) {
                launch.env("EMBEDPILOT_AUDIT_DIR", dir);
            }
            launch.stdin(&null);
            launch.stdout(&null);
            if let Some(file) = &log_file {
                launch.stderr(file);
            } else {
                launch.stderr(&null);
            }
            launch.creation_flags(flags);
            launch.spawn()
        };
        // CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NO_WINDOW:
        // escape the caller's KILL_ON_JOB_CLOSE job (e.g. Antigravity per-command
        // shell sandbox) so closing the job handle does not reap the daemon.
        const BREAKAWAY_FLAGS: u32 = 0x0100_0000 | 0x0800_0000 | 0x0000_0008;
        // DETACHED_PROCESS | CREATE_NO_WINDOW
        const FALLBACK_FLAGS: u32 = 0x0800_0008;
        // If the caller's job policy forbids breakaway (e.g. ERROR_ACCESS_DENIED),
        // retry once with plain detached flags so the daemon still starts.
        let child = match spawn_with_flags(BREAKAWAY_FLAGS) {
            Ok(child) => child,
            Err(_) => spawn_with_flags(FALLBACK_FLAGS).map_err(|err| {
                ErrorInfo::daemon_unavailable(
                    format!("无法启动后台 daemon：{err}"),
                    "检查可执行文件权限后重试，或手动运行 `embedpilot daemon run` 查看错误",
                )
            })?,
        };
        // Detach: closing the process handle does not terminate the daemon.
        drop(child);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut command = Command::new(&exe);
        if let Some(dir) = audit_dir.map(str::trim).filter(|s| !s.is_empty()) {
            command.env("EMBEDPILOT_AUDIT_DIR", dir);
        }
        command.arg("--pipe").arg(pipe_name);
        if no_web {
            command.arg("--no-web");
        }
        command.arg("daemon").arg("run");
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

fn ensure_daemon(
    client: &DaemonClient,
    pipe_name: &str,
    no_auto: bool,
    audit_dir: Option<&str>,
    no_web: bool,
) -> Result<(), ErrorInfo> {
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
    spawn_daemon_background(pipe_name, audit_dir, no_web)?;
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

fn unimplemented_feature(_command: &Commands) -> Option<(&'static str, &'static str)> {
    None
}

fn validate_m3_local(cli: &Cli) -> Result<(), ErrorInfo> {
    use regex::Regex;
    match &cli.command {
        Commands::Rtt(sub) => match &sub.command {
            crate::args::RttCommand::Read(args) => {
                if args.max_bytes == 0 {
                    return Err(ErrorInfo::invalid_argument(
                        "rtt read --max-bytes 必须 >= 1",
                    ));
                }
                if let Some(pat) = &args.regex {
                    Regex::new(pat).map_err(|err| {
                        ErrorInfo::invalid_argument(format!("非法正则表达式 `{pat}`：{err}"))
                            .next_action("使用 Rust `regex` 线性时间语法（非 PCRE）")
                    })?;
                }
            }
            crate::args::RttCommand::Stream(args) => {
                if args.duration == 0 || args.interval_ms == 0 || args.max_bytes == 0 {
                    return Err(ErrorInfo::invalid_argument(
                        "rtt stream 的 --duration、--interval-ms、--max-bytes 均须 > 0",
                    ));
                }
                if let Some(pat) = &args.regex {
                    Regex::new(pat).map_err(|err| {
                        ErrorInfo::invalid_argument(format!("非法正则表达式 `{pat}`：{err}"))
                    })?;
                }
            }
            crate::args::RttCommand::Write(args) => {
                let bytes_len = if let Some(hex_str) = &args.hex {
                    let p = ep_daemon::RttWriteParams {
                        channel: Some(args.channel),
                        data: None,
                        hex: Some(hex_str.clone()),
                        read_ms: Some(args.read_ms),
                        read_channel: Some(args.read_channel),
                        cb_address: args.cb_address,
                    };
                    ep_daemon::m3_ops::parse_rtt_write_payload(&p)?.len()
                } else {
                    let p = ep_daemon::RttWriteParams {
                        channel: Some(args.channel),
                        data: args.data.clone(),
                        hex: None,
                        read_ms: Some(args.read_ms),
                        read_channel: Some(args.read_channel),
                        cb_address: args.cb_address,
                    };
                    ep_daemon::m3_ops::parse_rtt_write_payload(&p)?.len()
                };
                let _ = bytes_len;
                if !cli.global.dry_run && !cli.global.confirm {
                    return Err(ErrorInfo::confirmation_required(
                        "rtt-write",
                        ep_daemon::SafetyLevel::L2,
                    ));
                }
            }
            crate::args::RttCommand::Stop => {}
        },
        Commands::Serial(sub) => match &sub.command {
            crate::args::SerialCommand::List | crate::args::SerialCommand::Stop => {}
            crate::args::SerialCommand::Capture(args) => {
                if args.duration == 0 || args.duration > 300 {
                    return Err(ErrorInfo::invalid_argument(
                        "serial capture --duration 须在 1..=300 秒之间",
                    ));
                }
                if args.baud == 0 {
                    return Err(ErrorInfo::invalid_argument("串口波特率 --baud 必须 > 0"));
                }
                if let Some(pat) = &args.until {
                    Regex::new(pat).map_err(|err| {
                        ErrorInfo::invalid_argument(format!("非法 --until 正则 `{pat}`：{err}"))
                    })?;
                }
            }
            crate::args::SerialCommand::Write(args) => {
                if args.hex {
                    ep_daemon::parse_hex_data(&args.data)?;
                }
                if !cli.global.dry_run && !cli.global.confirm {
                    return Err(ErrorInfo::confirmation_required(
                        "serial-write",
                        ep_daemon::SafetyLevel::L2,
                    ));
                }
            }
        },
        Commands::Sample(sub) => {
            if let Some(crate::args::SampleCommand::Stop) = &sub.command {
                return Ok(());
            }
            let symbols = sub.symbols.as_ref().ok_or_else(|| {
                ErrorInfo::invalid_argument_with_next(
                    "sample 需要 --symbols <SYM1,SYM2,...>（或用 `sample stop` 停止采样）",
                    "示例：embedpilot sample --symbols g_wave,g_tick_count --elf build/m3_fixture.axf --json",
                )
            })?;
            if symbols.is_empty()
                || symbols.len() > 32
                || symbols.iter().any(|s| s.trim().is_empty())
            {
                return Err(ErrorInfo::invalid_argument(
                    "sample --symbols 须为 1..=32 个非空变量名",
                ));
            }
            if sub.duration == 0 || sub.duration > 300 {
                return Err(ErrorInfo::invalid_argument(
                    "sample --duration 须在 1..=300 秒之间",
                ));
            }
            if sub.period_ms == 0 || sub.period_ms > 60_000 || sub.period_ms > sub.duration * 1000 {
                return Err(ErrorInfo::invalid_argument(
                    "sample --period-ms 须在 1..=60000 之间且不大于 duration*1000",
                ));
            }
            let has_elf = cli
                .global
                .elf
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty());
            // If session already configured elf_path at connect, daemon knows it;
            // when explicit --session is provided, let daemon check session elf_path.
            // If neither --elf nor --session / unique session info, daemon returns structured exit 1.
            let _ = has_elf;
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn execute_m3_command(
    client: &DaemonClient,
    cli: &Cli,
    backend: BackendKind,
    rpc_opts: &RpcOptions,
    session_id: &Option<SessionId>,
    client_timeout: Duration,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let ndjson = cli.global.events.as_deref() == Some("ndjson");

    let mut wait_bg_task = |task_id: &str,
                            kind_hint: &str,
                            budget: Duration|
     -> Result<Value, ErrorInfo> {
        let started = Instant::now();
        let mut last_progress = Instant::now();
        loop {
            let rem = budget.saturating_sub(started.elapsed());
            let rpc_budget = rem.min(Duration::from_millis(500));
            let status = client.request(
                "task_wait",
                json!({ "task_id": task_id, "timeout_ms": rpc_budget.as_millis() as u64 }),
                rpc_budget.saturating_add(Duration::from_secs(5)),
            )?;
            let state = status.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "completed" || state == "cancelled" {
                return Ok(status.get("result").cloned().unwrap_or(Value::Null));
            }
            if state == "failed" {
                if let Some(err_val) = status.get("error") {
                    if let Ok(err) = serde_json::from_value::<ErrorInfo>(err_val.clone()) {
                        return Err(err);
                    }
                }
                return Err(ErrorInfo::internal(format!("后台任务 {kind_hint} 失败")));
            }
            if ndjson && last_progress.elapsed() >= Duration::from_millis(500) {
                let mut ev = json!({
                    "event": "progress",
                    "task_id": task_id,
                    "kind": kind_hint,
                    "samples": status.get("samples").cloned().unwrap_or(Value::from(0)),
                    "bytes_collected": status.get("bytes_collected").cloned().unwrap_or(Value::from(0)),
                });
                if let Ok(line) = serde_json::to_string(&ev) {
                    let _ = writeln!(stdout, "{line}");
                    let _ = stdout.flush();
                }
                ev = json!({});
                let _ = ev;
                last_progress = Instant::now();
            }
            if started.elapsed() > budget {
                // Attempt best-effort cancel of this session's task kind.
                let stop_method = match kind_hint {
                    "rtt_stream" => "rtt_stop",
                    "serial_capture" => "serial_stop",
                    _ => "sample_stop",
                };
                let _ = client.request(
                    stop_method,
                    json!({ "backend": backend, "opts": rpc_opts }),
                    Duration::from_secs(5),
                );
                return Err(ErrorInfo::timeout(format!(
                    "等待后台任务 {kind_hint}（task_id={task_id}）完成超过预算"
                )));
            }
        }
    };

    let result: Result<Value, ErrorInfo> = match &cli.command {
        Commands::Rtt(sub) => match &sub.command {
            crate::args::RttCommand::Read(args) => {
                let rtt = json!({
                    "channel": args.channel,
                    "max_bytes": args.max_bytes,
                    "regex": args.regex,
                    "format": args.format,
                    "cb_address": args.cb_address,
                });
                client.request(
                    "rtt_read",
                    json!({ "backend": backend, "rtt": rtt, "opts": rpc_opts }),
                    client_timeout,
                )
            }
            crate::args::RttCommand::Stream(args) => {
                let rtt = json!({
                    "channel": args.channel,
                    "max_bytes": args.max_bytes,
                    "duration": args.duration,
                    "interval_ms": args.interval_ms,
                    "regex": args.regex,
                    "cb_address": args.cb_address,
                });
                match client.request(
                    "rtt_stream_start",
                    json!({ "backend": backend, "rtt": rtt, "opts": rpc_opts }),
                    client_timeout,
                ) {
                    Ok(st) => {
                        let task_id = st
                            .get("task_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let budget = Duration::from_secs(
                            args.duration.saturating_add(cli.global.timeout).max(15),
                        );
                        wait_bg_task(&task_id, "rtt_stream", budget)
                    }
                    Err(err) => Err(err),
                }
            }
            crate::args::RttCommand::Write(args) => {
                let rtt_write = json!({
                    "channel": args.channel,
                    "data": args.data,
                    "hex": args.hex,
                    "read_ms": args.read_ms,
                    "read_channel": args.read_channel,
                    "cb_address": args.cb_address,
                });
                let mut ro = rpc_opts.clone();
                ro.dry_run = cli.global.dry_run;
                client.request(
                    "rtt_write",
                    json!({ "backend": backend, "rtt_write": rtt_write, "opts": ro }),
                    client_timeout,
                )
            }
            crate::args::RttCommand::Stop => client.request(
                "rtt_stop",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        },
        Commands::Serial(sub) => match &sub.command {
            crate::args::SerialCommand::List => {
                client.request("serial_list", json!({}), client_timeout)
            }
            crate::args::SerialCommand::Capture(args) => {
                let serial = json!({
                    "port": args.port,
                    "baud": args.baud,
                    "duration": args.duration,
                    "until": args.until,
                    "max_bytes": args.max_bytes,
                    "ignore_first_ms": args.ignore_first_ms,
                });
                match client.request(
                    "serial_capture_start",
                    json!({ "backend": backend, "serial": serial, "opts": rpc_opts }),
                    client_timeout,
                ) {
                    Ok(st) => {
                        let task_id = st
                            .get("task_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let budget = Duration::from_secs(
                            args.duration.saturating_add(cli.global.timeout).max(15),
                        );
                        wait_bg_task(&task_id, "serial_capture", budget)
                    }
                    Err(err) => Err(err),
                }
            }
            crate::args::SerialCommand::Write(args) => {
                let serial = json!({
                    "port": args.port,
                    "baud": args.baud,
                    "data": args.data,
                    "hex": args.hex,
                    "capture_ms": args.capture_ms,
                    "ignore_first_ms": args.ignore_first_ms,
                });
                let mut ro = rpc_opts.clone();
                ro.dry_run = cli.global.dry_run;
                client.request(
                    "serial_write",
                    json!({ "backend": backend, "serial": serial, "opts": ro }),
                    client_timeout,
                )
            }
            crate::args::SerialCommand::Stop => client.request(
                "serial_stop",
                json!({ "backend": backend, "opts": rpc_opts }),
                client_timeout,
            ),
        },
        Commands::Sample(sub) => {
            if let Some(crate::args::SampleCommand::Stop) = &sub.command {
                client.request(
                    "sample_stop",
                    json!({ "backend": backend, "opts": rpc_opts }),
                    client_timeout,
                )
            } else {
                let sample_json = json!({
                    "symbols": sub.symbols,
                    "duration": sub.duration,
                    "period_ms": sub.period_ms,
                    "output": sub.output,
                    "max_samples": sub.max_samples,
                });

                match client.request(
                    "sample_start",
                    json!({ "backend": backend, "sample": sample_json, "opts": rpc_opts }),
                    client_timeout,
                ) {
                    Ok(st) => {
                        let task_id = st
                            .get("task_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let budget = Duration::from_secs(
                            sub.duration.saturating_add(cli.global.timeout).max(15),
                        );
                        wait_bg_task(&task_id, "sample", budget)
                    }
                    Err(err) => Err(err),
                }
            }
        }
        _ => unreachable!("execute_m3_command called for non-M3"),
    };

    let cmd_name = match &cli.command {
        Commands::Rtt(sub) => match sub.command {
            crate::args::RttCommand::Read(_) => "rtt read",
            crate::args::RttCommand::Stream(_) => "rtt stream",
            crate::args::RttCommand::Write(_) => "rtt write",
            crate::args::RttCommand::Stop => "rtt stop",
        },
        Commands::Serial(sub) => match sub.command {
            crate::args::SerialCommand::List => "serial list",
            crate::args::SerialCommand::Capture(_) => "serial capture",
            crate::args::SerialCommand::Write(_) => "serial write",
            crate::args::SerialCommand::Stop => "serial stop",
        },
        Commands::Sample(sub) => match sub.command {
            Some(crate::args::SampleCommand::Stop) => "sample stop",
            None => "sample",
        },
        _ => "m3",
    };
    let _ = session_id;
    if ndjson {
        return match result {
            Ok(value) => match serde_json::to_string(&value) {
                Ok(line) => {
                    let _ = writeln!(stdout, "{line}");
                    ExitCode::Success.as_i32()
                }
                Err(err) => emit_error(&ErrorInfo::internal(err.to_string()), json, stdout, stderr),
            },
            Err(err) => emit_error(&err, json, stdout, stderr),
        };
    }
    finish_value(cmd_name, result, json, stdout, stderr)
}

fn resolve_cli_svd(cli: &Cli, explicit_file: Option<&str>) -> Result<PathBuf, ErrorInfo> {
    let candidate = explicit_file
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cli.global
                .svd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let part = cli.global.target.as_deref();
    resolve_svd_path(candidate.map(Path::new), part)
}

fn display_svd_path(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

fn to_json_value<T: Serialize>(value: &T) -> Result<Value, ErrorInfo> {
    serde_json::to_value(value).map_err(|err| ErrorInfo::internal(format!("序列化输出失败：{err}")))
}

fn svd_command_value(cli: &Cli) -> Result<(&'static str, Value), ErrorInfo> {
    let Commands::Svd(sub) = &cli.command else {
        unreachable!("called only for Commands::Svd");
    };
    let (command, file) = match &sub.command {
        SvdCommand::List(args) => ("svd list", args.file.as_deref()),
        SvdCommand::Get(args) => ("svd get", args.file.as_deref()),
    };
    let path = resolve_cli_svd(cli, file)?;
    let device = load_svd_file(&path)?;
    let svd_file = display_svd_path(&path);
    match &sub.command {
        SvdCommand::List(args) => {
            let peripherals = list_peripherals(&device, args.filter.as_deref());
            let report = SvdListReport {
                svd_file,
                device_name: device.name.clone(),
                filter: args.filter.clone(),
                peripheral_count: peripherals.len(),
                peripherals,
            };
            Ok((command, to_json_value(&report)?))
        }
        SvdCommand::Get(args) => {
            let Some(periph) = find_peripheral(&device, &args.peripheral) else {
                return Err(ErrorInfo::peripheral_not_found(&args.peripheral));
            };
            let register = if let Some(reg_name) = &args.register {
                let Some(reg) = find_register(periph, reg_name) else {
                    return Err(ErrorInfo::register_not_found(&periph.name, reg_name));
                };
                Some(reg.clone())
            } else {
                None
            };
            let report = SvdGetReport {
                svd_file,
                device_name: device.name.clone(),
                peripheral: periph.clone(),
                register,
            };
            Ok((command, to_json_value(&report)?))
        }
    }
}

fn symbol_offline_value(cli: &Cli, args: &crate::args::SymbolArgs) -> Result<Value, ErrorInfo> {
    let Some(raw_elf) = cli
        .global
        .elf
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(ErrorInfo::invalid_argument_with_next(
            "离线 symbol 查询需要 --elf <FILE>",
            "示例：embedpilot symbol --elf build/app.axf --name main --json",
        ));
    };
    match (&args.name, args.address) {
        (Some(_), Some(_)) | (None, None) => {
            return Err(ErrorInfo::invalid_argument_with_next(
                "symbol 必须且只能指定 --name <SYMBOL> 或 --address <HEX> 之一",
                "示例：embedpilot symbol --elf build/app.axf --name main --json",
            ));
        }
        _ => {}
    }
    let elf = load_elf_file(Path::new(raw_elf))?;
    let (query, symbol, resolution) = if let Some(name) = &args.name {
        let Some(sym) = elf.find_symbol(name).cloned() else {
            return Err(ErrorInfo::symbol_not_found(name));
        };
        let resolution = elf.resolve_address(sym.address & !1);
        (format!("name:{name}"), Some(sym), resolution)
    } else {
        let addr = args.address.unwrap_or(0);
        let resolution = elf.resolve_address(addr);
        (
            format!("address:0x{addr:08X}"),
            resolution.symbol.clone(),
            resolution,
        )
    };
    let warnings = resolution.warnings.clone();
    let inline_frames = resolution
        .location
        .as_ref()
        .map(|loc| loc.inline_frames.clone())
        .unwrap_or_default();
    let report_address = match &args.name {
        Some(_) => symbol.as_ref().map(|s| s.address),
        None => args.address,
    };
    let report = SymbolReport {
        elf_path: elf.image_info().path.display().to_string(),
        query,
        name: args.name.clone(),
        address: report_address,
        symbol,
        symbol_offset: Some(resolution.symbol_offset),
        function: resolution.function.clone(),
        location: resolution.location.clone(),
        line_info_available: resolution.line_info_available,
        inline_frames,
        warnings,
        session_id: None,
        stop_id: None,
        elf_check: None,
    };
    to_json_value(&report)
}

fn periph_raw_offline_value(cli: &Cli, args: &crate::args::PeriphArgs) -> Result<Value, ErrorInfo> {
    let Some(raw) = args.raw_value else {
        return Err(ErrorInfo::invalid_argument("缺少 --raw-value"));
    };
    let Some(register_name) = args
        .register
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(ErrorInfo::invalid_argument_with_next(
            "使用 --raw-value 离线解码时必须同时指定 --register <NAME>",
            "示例：embedpilot periph --svd GD32F30x_HD.svd --peripheral GPIOD --register CTL0 --raw-value 0x44444444 --json",
        ));
    };
    let path = resolve_cli_svd(cli, None)?;
    let device = load_svd_file(&path)?;
    let Some(periph) = find_peripheral(&device, &args.peripheral) else {
        return Err(ErrorInfo::peripheral_not_found(&args.peripheral));
    };
    let Some(reg) = find_register(periph, register_name) else {
        return Err(ErrorInfo::register_not_found(&periph.name, register_name));
    };
    let address = periph.base_address.wrapping_add(reg.address_offset);
    let decoded = decode_register(reg, raw);
    let value = PeriphRegisterValue {
        name: reg.name.clone(),
        address,
        address_offset: reg.address_offset,
        raw_value: Some(raw),
        raw_hex: Some(format!("0x{raw:08X}")),
        decoded: Some(decoded),
        read_error: None,
    };
    let report = PeriphReadReport {
        session_id: None,
        stop_id: None,
        svd_file: display_svd_path(&path),
        peripheral: periph.name.clone(),
        base_address: periph.base_address,
        registers: vec![value],
        warnings: Vec::new(),
        evidence: None,
    };
    to_json_value(&report)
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
        "setup" => {
            let mode = if value["dry_run"].as_bool().unwrap_or(true) {
                "预览 dry-run（未做任何写入；加 --apply 才生效）"
            } else {
                "已执行 --apply"
            };
            let _ = writeln!(out, "EmbedPilot setup：{mode}");
            let _ = writeln!(out, "  current_exe: {}", str_field(value, "current_exe"));
            let _ = writeln!(out, "  exe_dir: {}", str_field(value, "exe_dir"));
            let _ = writeln!(
                out,
                "  path_already_configured: {}",
                value["path_already_configured"].as_bool().unwrap_or(false)
            );
            if let Some(actions) = value["actions"].as_array() {
                for action in actions {
                    let _ = writeln!(
                        out,
                        "  [{}] {}: {}",
                        str_field(action, "status"),
                        str_field(action, "kind"),
                        str_field(action, "detail")
                    );
                }
            }
            if let Some(tools) = value["environment_tools"].as_object() {
                let found = |k: &str| {
                    tools
                        .get(k)
                        .and_then(|v| v["found"].as_bool())
                        .unwrap_or(false)
                };
                let _ = writeln!(
                    out,
                    "  tools(found): jlink_gdb_server={} jlink_exe={} openocd={}",
                    found("jlink_gdb_server"),
                    found("jlink_exe"),
                    found("openocd")
                );
            }
            if let Some(hint) = value["svd_hint"].as_str() {
                let _ = writeln!(out, "  提示: {hint}");
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings {
                    if let Some(text) = w.as_str() {
                        let _ = writeln!(out, "  warning: {text}");
                    }
                }
            }
        }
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
                "state：session_id={} state={} run_state={} stop_id={} stop_reason={}",
                str_field(value, "session_id"),
                str_field(value, "state"),
                str_field(value, "run_state"),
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
            if value["pc_resolution"].is_object() {
                let res = &value["pc_resolution"];
                if res["location"].is_object() {
                    let loc = &res["location"];
                    let _ = writeln!(
                        out,
                        "  source: {}:{} function={}",
                        str_field(loc, "file"),
                        u64_field(loc, "line").unwrap_or(0),
                        res["function"].as_str().unwrap_or("-")
                    );
                }
            }
            if let Some(locals) = value["locals"].as_array() {
                if !locals.is_empty() {
                    let _ = writeln!(out, "  locals: {} 个", locals.len());
                }
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
            let breakpoints = format_breakpoints(value);
            let _ = writeln!(out, "  breakpoints: [{}]", breakpoints);
        }
        "diagnose" => {
            let fault = &value["fault_registers"];
            let _ = writeln!(
                out,
                "diagnose：session_id={} state={} stop_id={} fault_detected={} active_fault={}",
                str_field(value, "session_id"),
                str_field(value, "state"),
                u64_field(value, "stop_id").unwrap_or(0),
                value["fault_detected"].as_bool().unwrap_or(false),
                value["active_fault"].as_bool().unwrap_or(false)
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
            if let Some(hypotheses) = value["diagnosis"]["hypotheses"].as_array() {
                for (i, hyp) in hypotheses.iter().enumerate() {
                    let _ = writeln!(
                        out,
                        "  hypothesis[{}]: {} (confidence={}) {}",
                        i,
                        str_field(hyp, "code"),
                        str_field(hyp, "confidence"),
                        str_field(hyp, "summary")
                    );
                    if let Some(action) = hyp["next_action"]["command"].as_str() {
                        let _ = writeln!(out, "    next: {action}");
                    }
                }
            }
            if let Some(rtos) = value["diagnosis"].get("rtos").filter(|r| r.is_object()) {
                if rtos["detected"].as_bool().unwrap_or(false) {
                    let ft_name = rtos["fault_task"]["name"].as_str().unwrap_or("<未匹配>");
                    let _ = writeln!(
                        out,
                        "  rtos: kernel={} fault_task={} match={} confidence={}",
                        str_field(rtos, "kernel"),
                        ft_name,
                        str_field(rtos, "match_method"),
                        str_field(rtos, "confidence")
                    );
                }
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
        }
        "rtos tasks" => {
            let _ = writeln!(
                out,
                "rtos tasks：session_id={} stop_id={} kernel={} rtos_kind={} detected={} task_count={}",
                str_field(value, "session_id"),
                u64_field(value, "stop_id").unwrap_or(0),
                str_field(value, "kernel"),
                value["rtos_kind"].as_str().unwrap_or("null"),
                value["detected"].as_bool().unwrap_or(false),
                u64_field(value, "task_count").unwrap_or(0)
            );
            if let Some(tasks) = value["tasks"].as_array() {
                for t in tasks {
                    let _ = writeln!(
                        out,
                        "  task {} state={} prio={} stack=[0x{:08X},0x{:08X}) sp=0x{:08X} free={} bytes",
                        str_field(t, "name"),
                        str_field(t, "state"),
                        u64_field(t, "priority").unwrap_or(0),
                        u64_field(t, "stack_base").unwrap_or(0),
                        u64_field(t, "stack_top").unwrap_or(0),
                        u64_field(t, "stack_pointer").unwrap_or(0),
                        t["stack_free_bytes"]
                            .as_u64()
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "null".to_owned())
                    );
                }
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
        }
        "core dump" => {
            let _ = writeln!(
                out,
                "core dump：file={} manifest={} size_bytes={} stop_id={} segments={}",
                str_field(value, "file"),
                str_field(value, "manifest_file"),
                u64_field(value, "size_bytes").unwrap_or(0),
                u64_field(value, "stop_id").unwrap_or(0),
                u64_field(value, "segments_count").unwrap_or(0)
            );
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
        }
        "symbol" => {
            let _ = writeln!(
                out,
                "symbol：query={} elf={}",
                str_field(value, "query"),
                str_field(value, "elf_path")
            );
            if value["symbol"].is_object() {
                let sym = &value["symbol"];
                let _ = writeln!(
                    out,
                    "  symbol: {} @ {} (+0x{:X})",
                    str_field(sym, "name"),
                    format_hex_addr(sym["address"].as_u64()),
                    u64_field(value, "symbol_offset").unwrap_or(0)
                );
            }
            if value["location"].is_object() {
                let loc = &value["location"];
                let _ = writeln!(
                    out,
                    "  location: {}:{} function={}",
                    str_field(loc, "file"),
                    u64_field(loc, "line").unwrap_or(0),
                    value["function"].as_str().unwrap_or("-")
                );
            }
            let _ = writeln!(
                out,
                "  line_info_available={}",
                value["line_info_available"].as_bool().unwrap_or(false)
            );
            if let Some(inline) = value["inline_frames"].as_array() {
                for frame in inline {
                    let _ = writeln!(
                        out,
                        "  inline: {} {}:{}",
                        frame["function"].as_str().unwrap_or("-"),
                        str_field(frame, "file"),
                        u64_field(frame, "line").unwrap_or(0)
                    );
                }
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
        }
        "svd list" => {
            let _ = writeln!(
                out,
                "svd list：device={} svd={} peripherals={}",
                str_field(value, "device_name"),
                str_field(value, "svd_file"),
                u64_field(value, "peripheral_count").unwrap_or(0)
            );
            if let Some(peripherals) = value["peripherals"].as_array() {
                for p in peripherals {
                    let _ = writeln!(
                        out,
                        "  {:<12} {} regs={} {}",
                        str_field(p, "name"),
                        format_hex_addr(u64_field(p, "base_address")),
                        u64_field(p, "register_count").unwrap_or(0),
                        p["description"].as_str().unwrap_or("")
                    );
                }
            }
        }
        "svd get" => {
            let peripheral = &value["peripheral"];
            let _ = writeln!(
                out,
                "svd get：device={} peripheral={} base={} regs={}",
                str_field(value, "device_name"),
                str_field(peripheral, "name"),
                format_hex_addr(u64_field(peripheral, "base_address")),
                peripheral["registers"]
                    .as_array()
                    .map(Vec::len)
                    .unwrap_or(0)
            );
            if value["register"].is_object() {
                let reg = &value["register"];
                let _ = writeln!(
                    out,
                    "  register: {} offset={} size={} bits fields={}",
                    str_field(reg, "name"),
                    format_hex_addr(u64_field(reg, "address_offset")),
                    u64_field(reg, "size_bits").unwrap_or(0),
                    reg["fields"].as_array().map(Vec::len).unwrap_or(0)
                );
                if let Some(fields) = reg["fields"].as_array() {
                    for f in fields {
                        let _ = writeln!(
                            out,
                            "    field {} bitOffset={} bitWidth={}",
                            str_field(f, "name"),
                            u64_field(f, "bit_offset").unwrap_or(0),
                            u64_field(f, "bit_width").unwrap_or(0)
                        );
                    }
                }
            } else if let Some(regs) = peripheral["registers"].as_array() {
                for reg in regs {
                    let _ = writeln!(
                        out,
                        "  {:<12} offset={} fields={}",
                        str_field(reg, "name"),
                        format_hex_addr(u64_field(reg, "address_offset")),
                        reg["fields"].as_array().map(Vec::len).unwrap_or(0)
                    );
                }
            }
        }
        "periph" => {
            let _ = writeln!(
                out,
                "periph：peripheral={} base={} svd={} stop_id={}",
                str_field(value, "peripheral"),
                format_hex_addr(u64_field(value, "base_address")),
                str_field(value, "svd_file"),
                value["stop_id"]
                    .as_u64()
                    .map_or_else(|| "-".to_owned(), |s| s.to_string())
            );
            if let Some(registers) = value["registers"].as_array() {
                for reg in registers {
                    let raw = reg["raw_hex"].as_str().unwrap_or("-");
                    let _ = writeln!(
                        out,
                        "  {} @{} = {}",
                        str_field(reg, "name"),
                        format_hex_addr(u64_field(reg, "address")),
                        raw
                    );
                    if let Some(fields) = reg["decoded"]["fields"].as_array() {
                        for f in fields {
                            let enum_name = f["enum_name"].as_str().unwrap_or("-");
                            let _ = writeln!(
                                out,
                                "    {}[{}..{}]={} ({})",
                                str_field(f, "name"),
                                u64_field(f, "bit_offset").unwrap_or(0),
                                u64_field(f, "bit_width").unwrap_or(0),
                                u64_field(f, "value").unwrap_or(0),
                                enum_name
                            );
                        }
                    }
                    if let Some(err) = reg["read_error"].as_str() {
                        let _ = writeln!(out, "    read_error: {err}");
                    }
                }
            }
            if let Some(warnings) = value["warnings"].as_array() {
                for w in warnings.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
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
        "rtt read" => {
            let _ = writeln!(
                out,
                "rtt read：channel={} cb={} mode={} bytes_read={} overflow_suspected={}",
                value.get("channel").and_then(Value::as_u64).unwrap_or(0),
                value
                    .get("cb_address")
                    .and_then(Value::as_u64)
                    .map(|a| format!("0x{a:08X}"))
                    .unwrap_or_else(|| "-".to_owned()),
                str_field(value, "rtt_mode"),
                value.get("bytes_read").and_then(Value::as_u64).unwrap_or(0),
                value
                    .get("overflow_suspected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            );
            if let Some(mc) = value.get("matched_count").and_then(Value::as_u64) {
                let _ = writeln!(out, "  matched_count: {mc}");
            }
            let _ = writeln!(out, "  file: {}", str_field(value, "file"));
            if let Some(p) = value.get("text_preview").and_then(Value::as_str) {
                let _ = writeln!(out, "  preview:\n{p}");
            }
            if let Some(ws) = value.get("warnings").and_then(Value::as_array) {
                for w in ws.iter().filter_map(Value::as_str) {
                    let _ = writeln!(out, "  warning: {w}");
                }
            }
        }
        "rtt stream" | "serial capture" | "sample" => {
            if let Ok(text) = serde_json::to_string_pretty(value) {
                let _ = writeln!(out, "{text}");
            }
        }
        "rtt stop" | "serial stop" | "sample stop" => {
            let _ = writeln!(
                out,
                "{}：stopped_count={}",
                command,
                value
                    .get("stopped_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            );
        }
        "serial list" => {
            let _ = writeln!(
                out,
                "serial list：count={}（注意区分 USB 转串口如 CH340 与调试器 VCOM）",
                value.get("count").and_then(Value::as_u64).unwrap_or(0)
            );
            if let Some(ports) = value.get("ports").and_then(Value::as_array) {
                for p in ports {
                    let _ = writeln!(
                        out,
                        "  {} ({})",
                        str_field(p, "name"),
                        p.get("description").and_then(Value::as_str).unwrap_or("-")
                    );
                }
            }
        }
        "serial write" => {
            let _ = writeln!(
                out,
                "serial write：port={} baud={} bytes_written={} dry_run={} reply_bytes={:?}",
                str_field(value, "port"),
                value.get("baud").and_then(Value::as_u64).unwrap_or(0),
                value
                    .get("bytes_written")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                value
                    .get("dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                value.get("reply_bytes").and_then(Value::as_u64)
            );
            if let Some(rp) = value.get("reply_preview").and_then(Value::as_str) {
                let _ = writeln!(out, "  reply_preview:\n{rp}");
            }
        }
        _ => {
            if let Ok(text) = serde_json::to_string_pretty(value) {
                let _ = writeln!(out, "{text}");
            }
        }
    }
}
