//! Daemon operations for FreeRTOS task awareness (`rtos_tasks`) and GDB ELF core
//! export (`core_dump`), plus RTOS fault-task correlation for `diagnose`.

use std::fs;
use std::path::{Path, PathBuf};

use ep_core::{codes, BackendKind, ErrorCategory, ErrorInfo, SessionId, StopId, TargetRunState};
use ep_target::{
    correlate_fault_task, snapshot_rtos, FaultDiagnosis, FaultHypothesis, LoadedElf, NextAction,
    RtosFilter, RtosReport,
};
use serde_json::{json, Value};

use crate::core_elf::{build_arm_elf_core, CoreSegment, PF_R, PF_W, PF_X};
use crate::daemon::{check_shared_snapshot, lock_backend, timeout_guard, CallOptions, Daemon};
use crate::reports::{CoreDumpReport, RtosTasksReport};

const DEFAULT_RAM_BASE: u32 = 0x2000_0000;
const DEFAULT_RAM_SIZE: u32 = 64 * 1024;
const MAX_CORE_SINGLE_DUMP_BYTES: u32 = 16 * 1024 * 1024;
const MAX_CORE_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const READ_CHUNK_BYTES: u32 = 4096;

impl Daemon {
    /// `rtos tasks`: list RTOS tasks and stack watermarks under one consistent `stop_id`.
    pub fn rtos_tasks(
        &mut self,
        backend: BackendKind,
        halt: bool,
        opts: &CallOptions,
    ) -> Result<RtosTasksReport, ErrorInfo> {
        self.rtos_tasks_with_filter(backend, halt, RtosFilter::Auto, opts)
    }

    /// `rtos tasks` with explicit `--rtos <auto|freertos|rtx5|threadx|rtthread|zephyr>` provider selection.
    pub fn rtos_tasks_with_filter(
        &mut self,
        backend: BackendKind,
        halt: bool,
        rtos_filter: RtosFilter,
        opts: &CallOptions,
    ) -> Result<RtosTasksReport, ErrorInfo> {
        timeout_guard(opts, "rtos tasks")?;
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;

        // Acquire cross-transport op lock to serialize with long background captures.
        let _op_guard = self.try_acquire_session_op(&session_id, opts.timeout)?;

        let mut warnings = Vec::new();
        let mut did_halt = false;
        let run_state = self.session(&session_id)?.run_state();
        if run_state != TargetRunState::Halted {
            if !halt {
                return Err(target_running_error("rtos tasks"));
            }
            let report = self.halt(backend, opts)?;
            did_halt = true;
            if report.stop_id != self.session(&session_id)?.stop_id() {
                warnings.push("halt 后 stop_id 发生变化，以最新 stop_id 继续".to_owned());
            }
        }

        let stop_before = self.session(&session_id)?.stop_id();
        let run_before = self.session(&session_id)?.run_state();
        if run_before != TargetRunState::Halted {
            return Err(ErrorInfo::new(
                codes::TARGET_RUNNING,
                ErrorCategory::Target,
                "停机后目标仍处于运行状态，无法读取一致 RTOS 链表",
            )
            .next_action("请显式执行 `embedpilot halt --session <id>` 后重试"));
        }

        let target = self.session(&session_id)?.target.clone();
        let elf = self
            .ensure_elf(&session_id, opts)?
            .ok_or_else(|| missing_elf_error("rtos tasks"))?;

        let report = {
            let shared = self.session(&session_id)?.backend.clone();
            let mut read_mem = |addr: u32, len: u32| -> Result<Vec<u8>, ErrorInfo> {
                check_shared_snapshot(&shared, stop_before, run_before, "rtos_tasks")?;
                let data = lock_backend(&shared).read_memory(addr, len as usize)?;
                check_shared_snapshot(&shared, stop_before, run_before, "rtos_tasks")?;
                Ok(data)
            };
            snapshot_rtos(
                &elf,
                target.ram_base,
                target.ram_size,
                rtos_filter,
                &mut read_mem,
            )?
        };
        warnings.extend(report.warnings.iter().cloned());
        if did_halt {
            warnings.push(format!(
                "已通过 --halt 在 stop_id={} 短暂停机读取（L1 停机状态变更）",
                stop_before.get()
            ));
        }

        check_shared_snapshot(
            &self.session(&session_id)?.backend,
            stop_before,
            run_before,
            "rtos_tasks",
        )?;
        let stop_after = self.session(&session_id)?.stop_id();
        let elf_path = elf.image_info().path.display().to_string();

        let mut elf_warnings = Vec::new();
        let elf_matches_target = if run_before == TargetRunState::Halted {
            let shared = self.session(&session_id)?.backend.clone();
            let mut read_mem = |addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
                check_shared_snapshot(&shared, stop_before, run_before, "rtos_tasks.elf_check")?;
                lock_backend(&shared).read_memory(addr, len)
            };
            match elf.compare_flash(target.flash_base, target.flash_size, &mut read_mem) {
                Ok(check) => {
                    for w in &check.warnings {
                        if !elf_warnings.contains(w) {
                            elf_warnings.push(w.clone());
                        }
                    }
                    Some(check.elf_matches_target)
                }
                Err(err) => {
                    elf_warnings.push(format!("ELF Flash 比对未完成：{}", err.message));
                    None
                }
            }
        } else {
            None
        };

        let mut all_warnings: Vec<String> = warnings.clone();
        for w in &elf_warnings {
            if !all_warnings.contains(w) {
                all_warnings.push(w.clone());
            }
        }

        let meta = self.evidence_meta(&session_id)?;
        let data = json!({
            "session_id": session_id,
            "stop_id": stop_after,
            "kernel": report.kernel,
            "rtos_kind": report.rtos_kind,
            "detected": report.detected,
            "task_count": report.task_count,
            "tasks": report.tasks,
            "tick_count": report.tick_count,
            "warnings": all_warnings,
            "elf_matches_target": elf_matches_target,
        });
        let evidence =
            self.build_evidence_auto(&meta, data, all_warnings.clone(), "rtos tasks evidence")?;

        Ok(RtosTasksReport {
            session_id: session_id.clone(),
            stop_id: stop_after,
            kernel: report.kernel,
            kernel_version: report.kernel_version,
            rtos_kind: report.rtos_kind,
            detected: report.detected,
            tick_count: report.tick_count,
            task_count: report.task_count,
            tasks: report.tasks,
            warnings: all_warnings,
            elf_path: Some(elf_path),
            elf_matches_target,
            evidence: Some(evidence),
        })
    }

    /// `core dump`: export target RAM (and optional ELF flash segments) as GDB ELF32 ARM core.
    pub fn core_dump(
        &mut self,
        backend: BackendKind,
        args: &CoreDumpArgs,
        opts: &CallOptions,
    ) -> Result<CoreDumpReport, ErrorInfo> {
        timeout_guard(opts, "core dump")?;
        let session_id = self.resolve_session(backend, opts)?;
        self.ensure_lease(&session_id)?;
        let _op_guard = self.try_acquire_session_op(&session_id, opts.timeout)?;

        let mut warnings = Vec::new();
        let mut did_halt = false;
        let run_state = self.session(&session_id)?.run_state();
        if run_state != TargetRunState::Halted {
            if !args.halt {
                return Err(target_running_error("core dump"));
            }
            let report = self.halt(backend, opts)?;
            did_halt = true;
            let _ = report;
        }

        let stop_before = self.session(&session_id)?.stop_id();
        let run_before = self.session(&session_id)?.run_state();
        if run_before != TargetRunState::Halted {
            return Err(ErrorInfo::new(
                codes::TARGET_RUNNING,
                ErrorCategory::Target,
                "停机后目标仍处于运行状态，拒绝导出混合 core",
            ));
        }

        let target = self.session(&session_id)?.target.clone();
        let elf_opt = self.ensure_elf(&session_id, opts)?;
        let elf_path_str = elf_opt
            .as_ref()
            .map(|e| e.image_info().path.display().to_string());

        let registers = {
            let shared = self.session(&session_id)?.backend.clone();
            let regs = lock_backend(&shared).read_core_registers()?;
            check_shared_snapshot(&shared, stop_before, run_before, "core_dump.regs")?;
            regs
        };

        // Build requested memory ranges (address, byte_len, flags).
        let ranges = plan_core_ranges(
            &target,
            elf_opt.as_deref(),
            args.address,
            args.length,
            args.all_sram,
            args.include_flash,
            &mut warnings,
        )?;

        let mut segments: Vec<CoreSegment> = Vec::with_capacity(ranges.len());
        let mut total_bytes: u64 = 0;
        {
            let shared = self.session(&session_id)?.backend.clone();
            for &(addr, len, flags) in &ranges {
                total_bytes += u64::from(len);
                if total_bytes > MAX_CORE_TOTAL_BYTES {
                    return Err(ErrorInfo::invalid_argument(format!(
                        "core dump 总导出大小超过 32 MiB 上限（{total_bytes} 字节）"
                    )));
                }
                let mut data = Vec::with_capacity(len as usize);
                let mut cur = addr;
                let end = addr + len;
                while cur < end {
                    let chunk = (end - cur).min(READ_CHUNK_BYTES);
                    check_shared_snapshot(&shared, stop_before, run_before, "core_dump")?;
                    let buf = lock_backend(&shared).read_memory(cur, chunk as usize)?;
                    check_shared_snapshot(&shared, stop_before, run_before, "core_dump")?;
                    if buf.len() != chunk as usize {
                        return Err(ErrorInfo::new(
                            codes::MEMORY_OUT_OF_RANGE,
                            ErrorCategory::Target,
                            format!(
                                "core dump 读取 0x{cur:08X} 返回 {} 字节（期望 {chunk}）",
                                buf.len()
                            ),
                        ));
                    }
                    data.extend_from_slice(&buf);
                    cur += chunk;
                }
                segments.push(CoreSegment {
                    address: addr,
                    data,
                    flags,
                });
            }
        }

        check_shared_snapshot(
            &self.session(&session_id)?.backend,
            stop_before,
            run_before,
            "core_dump",
        )?;
        let stop_after = self.session(&session_id)?.stop_id();
        if stop_after != stop_before {
            return Err(ErrorInfo::mixed_stop_state(
                stop_before,
                stop_after,
                false,
                "core dump 停机代次在导出末尾变化",
            ));
        }

        // Optional RTOS summary embedded in manifest for offline stack mapping.
        let rtos_summary: Option<RtosReport> = elf_opt.as_ref().and_then(|elf| {
            let Ok(session_rec) = self.session(&session_id) else {
                return None;
            };
            let shared = session_rec.backend.clone();
            let mut read_mem = |a: u32, l: u32| -> Result<Vec<u8>, ErrorInfo> {
                check_shared_snapshot(&shared, stop_before, run_before, "core_dump.rtos")?;
                lock_backend(&shared).read_memory(a, l as usize)
            };
            match snapshot_rtos(
                elf,
                target.ram_base,
                target.ram_size,
                RtosFilter::Auto,
                &mut read_mem,
            ) {
                Ok(r) if r.detected => Some(r),
                Ok(_) => None,
                Err(err) => {
                    warnings.push(format!("core manifest RTOS 摘要解析失败：{}", err.message));
                    None
                }
            }
        });
        let rtos_kind_str = rtos_summary.as_ref().and_then(|r| r.rtos_kind.clone());

        let e_flags = elf_opt
            .as_ref()
            .map(|e| e.elf_flags())
            .unwrap_or(0x0500_0000);
        let core_bytes = build_arm_elf_core(e_flags, &registers, &segments)
            .map_err(|err| ErrorInfo::internal(format!("生成 ELF core 失败：{err}")))?;

        let file_path = resolve_core_out_path(
            self.artifacts.dir(),
            args.out.as_deref(),
            &session_id,
            stop_after,
        )?;
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                ErrorInfo::internal(format!(
                    "创建 core 输出目录失败（{}）：{err}",
                    parent.display()
                ))
            })?;
        }
        fs::write(&file_path, &core_bytes).map_err(|err| {
            ErrorInfo::internal(format!(
                "写入 core 文件失败（{}）：{err}",
                file_path.display()
            ))
        })?;

        let canonical_file = fs::canonicalize(&file_path).unwrap_or(file_path.clone());
        let manifest_path = PathBuf::from(format!("{}.json", canonical_file.to_string_lossy()));
        let segs_json: Vec<Value> = segments
            .iter()
            .map(|s| json!({ "address": s.address, "size": s.data.len() }))
            .collect();

        let manifest = json!({
            "core_file": canonical_file,
            "session_id": session_id,
            "stop_id": stop_after,
            "created_at": ep_core::time::now_rfc3339(),
            "registers": registers,
            "segments": segs_json,
            "elf_path": elf_path_str,
            "rtos_kind": rtos_kind_str,
            "rtos": rtos_summary,
            "warnings": warnings,
        });
        let manifest_text = serde_json::to_string_pretty(&manifest)
            .map_err(|err| ErrorInfo::internal(format!("序列化 core manifest 失败：{err}")))?;
        fs::write(&manifest_path, manifest_text).map_err(|err| {
            ErrorInfo::internal(format!(
                "写入 core manifest 失败（{}）：{err}",
                manifest_path.display()
            ))
        })?;

        if did_halt {
            warnings.push(format!(
                "已通过 --halt 停机后导出 core（stop_id={}，L1 停机状态变更）",
                stop_before.get()
            ));
        }

        Ok(CoreDumpReport {
            file: canonical_file.display().to_string(),
            manifest_file: manifest_path.display().to_string(),
            size_bytes: core_bytes.len() as u64,
            stop_id: stop_after,
            session_id,
            rtos_kind: rtos_kind_str,
            segments_count: segments.len(),
            segments: segments
                .iter()
                .map(|s| crate::reports::CoreSegmentInfo {
                    address: s.address,
                    size: s.data.len() as u64,
                })
                .collect(),
            warnings,
        })
    }
}

/// Parameters specific to `core dump` (kept separate from global `CallOptions`).
#[derive(Debug, Clone, Default)]
pub struct CoreDumpArgs {
    pub address: Option<u32>,
    pub length: Option<u32>,
    pub all_sram: bool,
    pub include_flash: bool,
    pub halt: bool,
    pub out: Option<String>,
}

pub(crate) fn enrich_diagnosis_with_rtos(
    diagnosis: &mut FaultDiagnosis,
    elf: Option<&LoadedElf>,
    target_ram_base: u32,
    target_ram_size: u32,
    read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
) {
    if !diagnosis.active_fault {
        return;
    }
    let Some(elf) = elf else {
        return;
    };
    let report_opt = match snapshot_rtos(
        elf,
        target_ram_base,
        target_ram_size,
        RtosFilter::Auto,
        read_mem,
    ) {
        Ok(r) if r.detected => Some(r),
        Ok(_) => return,
        Err(err) => {
            diagnosis.warnings.push(format!(
                "RTOS 任务链表解析失败（不影响原故障诊断）：{}",
                err.message
            ));
            None
        }
    };
    let corr = match report_opt {
        Some(report) => correlate_fault_task(&report, diagnosis.exception_frame.as_ref()),
        None => return,
    };

    if let Some(ft) = &corr.fault_task {
        if matches!(corr.confidence.as_str(), "high" | "medium") && !ft.name.is_empty() {
            diagnosis
                .summary
                .push_str(&format!("；故障位于任务 `{}`", ft.name));
        }
        if corr.low_stack_warning {
            let free_str = ft
                .stack_free_bytes
                .map(|v| v.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            diagnosis.hypotheses.push(FaultHypothesis {
                rank: (diagnosis.hypotheses.len() + 1) as u8,
                code: "RTOS_STACK_LOW".to_owned(),
                summary: format!(
                    "任务 `{}` 栈余量偏低（stack_free_bytes={} 字节，置信度 {}）",
                    ft.name, free_str, corr.confidence
                ),
                supporting_evidence: vec![
                    format!("task_name={}", ft.name),
                    format!("tcb_address=0x{:08X}", ft.tcb_address),
                    format!("stack_base=0x{:08X}, stack_top=0x{:08X}", ft.stack_base, ft.stack_top),
                    format!("stack_free_bytes={free_str}"),
                    format!("match_method={}, confidence={}", corr.match_method, corr.confidence),
                ],
                confidence: corr.confidence_level(),
                next_action: NextAction {
                    command: format!(
                        "embedpilot rtos tasks --session <id> --elf {} --json",
                        elf.image_info().path.display()
                    ),
                    reason: "查看各任务栈基址、SP 与栈水位（FreeRTOS 0xA5 / RTX5 0xCC / RT-Thread 0x23 / Zephyr 0xAA；ThreadX 无默认水位）结果，核对是否存在栈溢出导致 HardFault".to_owned(),
                },
            });
            // Append after CFSR register-bit hypotheses; keep at most 4 entries so CFSR causes stay intact.
            if diagnosis.hypotheses.len() > 4 {
                diagnosis.hypotheses.truncate(4);
            }
        }
    } else if !corr.warnings.is_empty() {
        for w in &corr.warnings {
            if !diagnosis.warnings.contains(w) {
                diagnosis.warnings.push(w.clone());
            }
        }
    }
    diagnosis.rtos = Some(corr);
}

fn target_running_error(cmd: &str) -> ErrorInfo {
    ErrorInfo::new(
        codes::TARGET_RUNNING,
        ErrorCategory::Target,
        format!("目标正在运行，无法在不撕裂内核链表/内存快照的前提下执行 `{cmd}`"),
    )
    .retryable(true)
    .next_action(format!(
        "先执行 `embedpilot halt --session <id>` 或加 `--halt` 短暂停机后读取 `{cmd}`，避免链表跨上下文切换撕裂"
    ))
}

fn missing_elf_error(cmd: &str) -> ErrorInfo {
    ErrorInfo::new(
        codes::INVALID_ARGUMENT,
        ErrorCategory::Usage,
        format!("`{cmd}` 未指定 --elf 且当前会话连接时未记录 ELF 路径"),
    )
    .next_action("传入 `--elf <固件.axf>`，或在 connect 时携带 `--elf` 记录会话固件")
}

fn plan_core_ranges(
    target: &ep_core::TargetInfo,
    elf: Option<&LoadedElf>,
    address: Option<u32>,
    length: Option<u32>,
    all_sram: bool,
    include_flash: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<(u32, u32, u32)>, ErrorInfo> {
    if address.is_some() ^ length.is_some() {
        return Err(ErrorInfo::invalid_argument(
            "core dump 指定 --address 时必须同时指定 --length（或改用默认 SRAM / --all-sram）",
        ));
    }

    if let (Some(addr), Some(len)) = (address, length) {
        if len == 0 {
            return Err(ErrorInfo::invalid_argument("core dump --length 必须大于 0"));
        }
        if len > MAX_CORE_SINGLE_DUMP_BYTES {
            return Err(ErrorInfo::invalid_argument(format!(
                "core dump 单次区间 {len} 字节超过 16 MiB 上限，拒绝超大导出"
            )));
        }
        let aligned_addr = addr & !3;
        let aligned_end = (u64::from(addr) + u64::from(len) + 3) & !3;
        let aligned_len = u32::try_from(aligned_end - u64::from(aligned_addr)).map_err(|_| {
            ErrorInfo::memory_out_of_range(addr, len as usize, "core 区间对齐后长度溢出")
        })?;
        // Sanity allowed address space: SRAM, target RAM, ELF RAM segments, or peripheral/SCS mapped RAM-like.
        // Explicit range is allowed in SRAM (0x2000_0000..0x2008_0000) or target RAM window, or ELF RAM PT_LOAD.
        let in_sram = aligned_addr >= 0x2000_0000 && aligned_end <= 0x2000_0000u64 + 0x0080_0000; // up to 8 MiB SRAM alias window, capped by 16 MiB size
        let in_target_ram = aligned_addr >= target.ram_base && aligned_end <= target.ram_end();
        if !(in_sram || in_target_ram) {
            return Err(ErrorInfo::memory_out_of_range(
                addr,
                len as usize,
                "core dump --address/--length 仅允许合法 SRAM/RAM 区域（0x20000000 起始的 SRAM 窗口或目标 RAM）",
            ));
        }
        let mut out = vec![(aligned_addr, aligned_len, PF_R | PF_W)];
        if include_flash {
            append_flash_segments(&mut out, elf, target, warnings);
        }
        return Ok(out);
    }

    // Default behavior: full target SRAM [ram_base, ram_end) (64 KiB for GD32F303VE)
    // so every FreeRTOS task stack and heap sits in one contiguous PT_LOAD.
    let sram_base = target.ram_base;
    let sram_size = if target.ram_size > 0 {
        target.ram_size
    } else {
        DEFAULT_RAM_SIZE
    };
    let mut out = vec![(sram_base, sram_size, PF_R | PF_W)];
    if let Some(e) = elf {
        // Merge any additional RAM PT_LOAD ranges not already inside default SRAM.
        // Classify RAM strictly by physical address (Flash PT_LOAD often carries PF_W too).
        for (addr, memsz, _pflags) in e.pt_load_segments() {
            let is_ram = addr >= target.ram_base && u64::from(addr) < target.ram_end()
                || (addr >= 0x2000_0000 && u64::from(addr) < 0x2008_0000);
            if is_ram
                && memsz > 0
                && !(addr >= sram_base && addr.saturating_add(memsz) <= sram_base + sram_size)
            {
                let a0 = addr & !3;
                let end = (u64::from(addr) + u64::from(memsz) + 3) & !3;
                let len = u32::try_from(end - u64::from(a0)).unwrap_or(0);
                if len > 0 && len <= MAX_CORE_SINGLE_DUMP_BYTES {
                    out.push((a0, len, PF_R | PF_W));
                }
            }
        }
    } else if all_sram || address.is_none() {
        let _ = DEFAULT_RAM_BASE;
    }

    if include_flash {
        append_flash_segments(&mut out, elf, target, warnings);
    }
    Ok(merge_ranges(out))
}

fn append_flash_segments(
    out: &mut Vec<(u32, u32, u32)>,
    elf: Option<&LoadedElf>,
    target: &ep_core::TargetInfo,
    warnings: &mut Vec<String>,
) {
    let mut added = false;
    if let Some(e) = elf {
        for (addr, memsz, _pflags) in e.pt_load_segments() {
            if addr >= target.flash_base && u64::from(addr) < target.flash_end() && memsz > 0 {
                let a0 = addr & !3;
                let end = (u64::from(addr) + u64::from(memsz) + 3) & !3;
                if let Ok(len) = u32::try_from(end - u64::from(a0)) {
                    out.push((a0, len, PF_R | PF_X));
                    added = true;
                }
            }
        }
    }
    if !added {
        warnings.push(
            "--include-flash 已开启但未找到 ELF Flash PT_LOAD 段（或未提供 --elf）".to_owned(),
        );
    }
}

fn merge_ranges(mut ranges: Vec<(u32, u32, u32)>) -> Vec<(u32, u32, u32)> {
    ranges.retain(|(_, len, _)| *len > 0);
    ranges.sort_by_key(|(addr, _, _)| *addr);
    let mut merged: Vec<(u32, u64, u32)> = Vec::new();
    for (addr, len, flags) in ranges {
        let end = u64::from(addr) + u64::from(len);
        if let Some(last) = merged.last_mut() {
            if addr <= last.1 as u32 {
                if end > last.1 {
                    last.1 = end;
                }
                last.2 |= flags;
                continue;
            }
        }
        merged.push((addr, end, flags));
    }
    merged
        .into_iter()
        .filter_map(|(addr, end, flags)| {
            u32::try_from(end - u64::from(addr))
                .ok()
                .map(|len| (addr, len, flags))
        })
        .collect()
}

fn resolve_core_out_path(
    artifact_dir: &Path,
    requested: Option<&str>,
    session_id: &SessionId,
    stop_id: StopId,
) -> Result<PathBuf, ErrorInfo> {
    if let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        if p.is_dir() {
            return Ok(p.join(format!(
                "core_{}_{}.core",
                session_id.as_str(),
                stop_id.get()
            )));
        }
        return Ok(p);
    }
    let cwd_candidate = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(format!(
            "core_{}_{}.core",
            session_id.as_str(),
            stop_id.get()
        ));
    // Fallback to artifact_dir if cwd is not writable.
    if cwd_candidate.parent().is_some_and(|d| d.exists()) {
        Ok(cwd_candidate)
    } else {
        Ok(artifact_dir.join(format!(
            "core_{}_{}.core",
            session_id.as_str(),
            stop_id.get()
        )))
    }
}
