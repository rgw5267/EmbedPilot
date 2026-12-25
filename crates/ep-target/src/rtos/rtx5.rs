//! CMSIS-RTOS RTX5 (v5.9.0) task awareness provider.
//!
//! Fact sources (RTX5 v5.9.0, Apache-2.0):
//! - `Include/rtx_os.h`: `osRtxInfo` (`osRtxInfo_t`), `osRtxThread_s`
//!   (`name`, `priority`, `state`, `stack_mem`, `stack_size`, `sp`, `thread_next`),
//!   `osRtxStackMagicWord = 0xE25A2EA5`, `osRtxStackFillPattern = 0xCCCCCCCC`.
//! - `Source/rtx_thread.c`: `ptr[0] = osRtxStackMagicWord` at `stack_mem[0]`,
//!   followed by `0xCCCCCCCC` fill words (when `OS_STACK_WATERMARK` is enabled);
//!   thread lists use `thread_next` (ready, terminate_list) and `delay_next`
//!   (delay_list, wait_list), plus running TCB at `osRtxInfo.thread.run.curr`.

use std::collections::HashSet;

use ep_core::{ErrorCategory, ErrorInfo};

use super::{read_c_string_ptr, read_u32, RtosProvider, RtosReport, RtosTask};
use crate::elf::{DwarfStructLayout, LoadedElf};

const MAX_TASKS: usize = 1024;
const MAX_WATERMARK_WORDS: u32 = 4096;
const STACK_MAGIC_WORD: u32 = 0xE25A_2EA5;
const STACK_FILL_WORD: u32 = 0xCCCC_CCCC;
const OS_RTX_CONFIG_STACK_WATERMARK: u32 = 1 << 2;

/// RTX5 list/TCB provider.
#[derive(Debug, Clone, Copy)]
pub struct Rtx5Provider {
    pub ram_base: u32,
    pub ram_size: u32,
}

struct Rtx5Offsets {
    tcb_read_len: u32,
    name: u32,
    priority: u32,
    state: u32,
    sp: u32,
    stack_mem: u32,
    stack_size: u32,
    thread_next: u32,
    delay_next: u32,
}

impl Rtx5Provider {
    fn in_sram(&self, addr: u32) -> bool {
        let end = u64::from(self.ram_base) + u64::from(self.ram_size);
        u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < end
    }

    fn in_ram_window(&self, addr: u32) -> bool {
        let ram_end = u64::from(self.ram_base) + u64::from(self.ram_size);
        u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < ram_end
            || (u64::from(addr) >= 0x2000_0000 && u64::from(addr) < 0x2008_0000)
    }

    fn offsets(&self, elf: &LoadedElf) -> Option<Rtx5Offsets> {
        let tcb: DwarfStructLayout =
            elf.struct_layout(&["osRtxThread_t", "osRtxThread_s", "struct osRtxThread_s"])?;
        let info = elf.struct_layout(&["osRtxInfo_t"])?;
        let thread_info_name = info.member_offset("thread").map(|_| "thread");
        let _ = thread_info_name;
        let _tcb_off = info.member_offset("thread")?;
        let tcb_read_len = tcb
            .byte_size
            .max(tcb.member_offset("delay_next")? + 4)
            .max(tcb.member_offset("sp")? + 4)
            .max(tcb.member_offset("name")? + 4)
            .max(tcb.member_offset("priority")? + 4)
            .max(tcb.member_offset("stack_mem")? + 8)
            .min(2048);
        Some(Rtx5Offsets {
            tcb_read_len,
            name: tcb.member_offset("name")?,
            priority: tcb.member_offset("priority")?,
            state: tcb.member_offset("state")?,
            sp: tcb.member_offset("sp")?,
            stack_mem: tcb.member_offset("stack_mem")?,
            stack_size: tcb.member_offset("stack_size")?,
            thread_next: tcb.member_offset("thread_next")?,
            delay_next: tcb.member_offset("delay_next")?,
        })
    }

    /// Returns (member_offset, label) pairs for osRtxInfo sub-lists via DWARF nested member paths.
    fn list_roots(&self, elf: &LoadedElf) -> Vec<(u32, &'static str, bool)> {
        // (offset from osRtxInfo base, label, use_delay_next)
        let mut roots = Vec::new();
        let candidates: [(&str, &str, bool); 5] = [
            ("thread.ready.thread_list", "ready", false),
            ("thread.delay_list", "delay", true),
            ("thread.wait_list", "wait", true),
            ("thread.terminate_list", "terminated", false),
            ("thread.robin.thread", "round_robin", false),
        ];
        for (path, label, is_delay) in candidates {
            if let Some(off) = elf.struct_member_offset(&["osRtxInfo_t"], path) {
                roots.push((off, label, is_delay));
            }
        }
        // Fallback to direct thread sub-member offsets if nested member paths were absent.
        if roots.is_empty() {
            if let Some(thread_base) = elf.struct_member_offset(&["osRtxInfo_t"], "thread") {
                for (sub, label, is_delay) in [
                    ("ready.thread_list", "ready", false),
                    ("delay_list", "delay", true),
                    ("wait_list", "wait", true),
                    ("terminate_list", "terminated", false),
                ] {
                    if let Some(sub_off) =
                        elf.struct_member_offset(&["osRtxInfo_t"], &format!("thread.{sub}"))
                    {
                        roots.push((thread_base + sub_off, label, is_delay));
                    }
                }
            }
        }
        roots
    }

    #[allow(clippy::too_many_arguments)]
    fn read_tcb(
        &self,
        _elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        tcb_addr: u32,
        list_label: &str,
        current_tcb: Option<u32>,
        off: &Rtx5Offsets,
        watermark_flag: bool,
        warnings: &mut Vec<String>,
    ) -> Result<RtosTask, ErrorInfo> {
        let bytes = read_mem(tcb_addr, off.tcb_read_len)?;
        if bytes.len() < off.tcb_read_len as usize {
            return Err(ErrorInfo::new(
                ep_core::codes::MEMORY_OUT_OF_RANGE,
                ErrorCategory::Target,
                format!(
                    "RTX5 TCB 0x{tcb_addr:08X} 读取字节数不足（{} < {}）",
                    bytes.len(),
                    off.tcb_read_len
                ),
            ));
        }
        let u32_at = |o: u32| -> u32 {
            let i = o as usize;
            u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        };
        let i8_at = |o: u32| -> i8 { bytes[o as usize] as i8 };

        let name_ptr = u32_at(off.name);
        let name = if name_ptr != 0 {
            read_c_string_ptr(read_mem, name_ptr, 32).unwrap_or_else(|_| {
                warnings.push(format!(
                    "任务 0x{tcb_addr:08X} 名称指针 0x{name_ptr:08X} 读取失败，回退 <unnamed>"
                ));
                format!("<unnamed_0x{tcb_addr:X}>")
            })
        } else {
            format!("<unnamed_0x{tcb_addr:X}>")
        };

        let priority_raw = i8_at(off.priority);
        let priority = if priority_raw >= 0 {
            priority_raw as u32
        } else {
            (priority_raw as i32 & 0xFF) as u32
        };
        let state_raw = u32::from(bytes[off.state as usize]);
        let is_current = current_tcb.is_some_and(|cur| cur != 0 && cur == tcb_addr);
        let state = if is_current {
            "running".to_owned()
        } else {
            map_rtx5_state(state_raw).to_owned()
        };
        let _ = list_label;

        let stack_pointer = u32_at(off.sp);
        let stack_base = u32_at(off.stack_mem);
        let stack_size_val = u32_at(off.stack_size);
        let stack_size = if stack_size_val > 0 {
            Some(stack_size_val)
        } else {
            None
        };

        let mut stack_top = stack_base.saturating_add(stack_size_val);
        if stack_top <= stack_base || !self.in_ram_window(stack_base) {
            // Conservative fallback for malformed stack geometry: keep SP near top and warn.
            stack_top = stack_pointer.max(stack_base).saturating_add(256);
            warnings.push(format!(
                "任务 `{name}` 栈区间 0x{stack_base:08X}..0x{stack_top:08X}（stack_size={stack_size_val}）疑似越界"
            ));
        }

        let (stack_free_bytes, method, note) = if !watermark_flag {
            (
                None,
                "cc_fill_disabled".to_owned(),
                Some("RTX5 OS_STACK_WATERMARK 未开启（osRtxConfig.flags 无 StackWatermark 位），内核未填充 0xCC 水位图案，不伪造 stack_free_bytes".to_owned()),
            )
        } else if stack_size_val < 8 || stack_base & 3 != 0 || !self.in_ram_window(stack_base) {
            (
                None,
                "cc_fill_scan_invalid_range".to_owned(),
                Some("RTX5 栈基址未对齐或不在合法 RAM 窗口内，跳过 0xCC 水位扫描".to_owned()),
            )
        } else {
            self.measure_watermark(read_mem, stack_base, stack_size_val, warnings)
        };

        Ok(RtosTask {
            name,
            tcb_address: tcb_addr,
            state,
            list_state: Some(list_label.to_owned()),
            priority,
            stack_base,
            stack_top,
            stack_size,
            stack_pointer,
            stack_free_bytes,
            stack_high_watermark_method: Some(method),
            is_current,
            state_raw: Some(state_raw),
            stack_free_note: note,
            stack_used_current_estimate_bytes: None,
        })
    }

    fn measure_watermark(
        &self,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        stack_base: u32,
        stack_size: u32,
        warnings: &mut Vec<String>,
    ) -> (Option<u32>, String, Option<String>) {
        let words = (stack_size / 4).min(MAX_WATERMARK_WORDS);
        let byte_len = words.saturating_mul(4);
        let bytes = match read_mem(stack_base, byte_len) {
            Ok(b) if b.len() >= byte_len as usize => b,
            _ => {
                let mut collected = Vec::with_capacity(byte_len as usize);
                for chunk in 0..words.div_ceil(64) {
                    let addr = stack_base + chunk * 256;
                    let want = (byte_len - chunk * 256).min(256);
                    match read_mem(addr, want) {
                        Ok(b) if b.len() >= want as usize => {
                            collected.extend_from_slice(&b[..want as usize])
                        }
                        _ => {
                            return (
                                None,
                                "cc_fill_scan_read_failed".to_owned(),
                                Some("读取 RTX5 栈底内存失败，未返回栈水位".to_owned()),
                            );
                        }
                    }
                }
                collected
            }
        };

        // RTX5 places osRtxStackMagicWord (0xE25A2EA5) at stack_mem[0].
        // Skip the 4-byte magic word when present, then count consecutive 0xCCCCCCCC words.
        let (skip_bytes, has_magic) = if bytes.len() >= 4
            && u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) == STACK_MAGIC_WORD
        {
            (4u32, true)
        } else {
            (0u32, false)
        };
        let mut free_words: u32 = 0;
        for w in bytes[skip_bytes as usize..].chunks_exact(4) {
            let val = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            if val == STACK_FILL_WORD {
                free_words += 1;
            } else {
                break;
            }
        }
        let method = if has_magic {
            if free_words == 0 {
                "cc_fill_scan_magic_bottom_written"
            } else {
                "cc_fill_scan"
            }
        } else {
            warnings.push(
                "RTX5 栈底未发现 0xE25A2EA5 魔术字（可能非标准 RTX 栈初始化或魔术字已损坏）"
                    .to_owned(),
            );
            if free_words == 0 {
                "cc_fill_scan_no_magic_bottom_written"
            } else {
                "cc_fill_scan_no_magic"
            }
        };
        let note = "RTX5 0xCCCCCCCC 填充扫描（跳过栈底 0xE25A2EA5 魔术字）；与 FreeRTOS 0xA5 相同属于历史峰值低水位含义"
            .to_owned();
        (Some(free_words * 4), method.to_owned(), Some(note))
    }
}

fn map_rtx5_state(raw: u32) -> &'static str {
    match raw & 0x0F {
        0 => "inactive",
        1 => "ready",
        2 => "running",
        3 => "blocked",
        4 => "terminated",
        _ => "unknown",
    }
}

impl RtosProvider for Rtx5Provider {
    fn kernel_name(&self) -> &'static str {
        "rtx5"
    }

    fn detect(&self, elf: &LoadedElf) -> bool {
        elf.find_symbol("osRtxInfo").is_some()
            && self.offsets(elf).is_some()
            && elf
                .struct_member_offset(&["osRtxInfo_t"], "thread.run.curr")
                .is_some()
            && elf
                .struct_member_offset(&["osRtxInfo_t"], "thread.ready.thread_list")
                .is_some()
    }

    fn snapshot(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<RtosReport, ErrorInfo> {
        if !self.detect(elf) {
            return Ok(RtosReport::not_detected(
                "rtx5",
                vec!["未检测到 RTX5 符号 osRtxInfo 或对应 DWARF 成员偏移不完整".to_owned()],
            ));
        }
        let Some(off) = self.offsets(elf) else {
            return Ok(RtosReport::not_detected(
                "rtx5",
                vec!["RTX5 DWARF 偏移解析失败".to_owned()],
            ));
        };
        let mut warnings = Vec::new();

        let mut current_tcb = None;
        if let Some(cur_off) = elf.struct_member_offset(&["osRtxInfo_t"], "thread.run.curr") {
            if let Some(info_sym) = elf.find_symbol("osRtxInfo") {
                match read_u32(read_mem, info_sym.address.wrapping_add(cur_off)) {
                    Ok(v) if v != 0 => current_tcb = Some(v),
                    Ok(_) => {}
                    Err(err) => warnings.push(format!(
                        "读取 osRtxInfo.thread.run.curr 失败：{}",
                        err.message
                    )),
                }
            }
        }

        let mut watermark_flag = true;
        if let Some(cfg_sym) = elf.find_symbol("osRtxConfig") {
            if let Some(flags_off) = elf
                .struct_member_offset(&["osRtxConfig_t"], "flags")
                .or(Some(0))
            {
                match read_u32(read_mem, cfg_sym.address.wrapping_add(flags_off)) {
                    Ok(flags) => {
                        watermark_flag = (flags & OS_RTX_CONFIG_STACK_WATERMARK) != 0;
                    }
                    Err(err) => warnings.push(format!(
                        "读取 osRtxConfig.flags 失败（{}），保守尝试 0xCC 扫描",
                        err.message
                    )),
                }
            }
        }

        let tick_count = {
            // osRtxInfo.kernel.tick
            elf.struct_member_offset(&["osRtxInfo_t"], "kernel.tick")
                .and_then(|off| {
                    elf.find_symbol("osRtxInfo")
                        .and_then(|s| read_u32(read_mem, s.address.wrapping_add(off)).ok())
                })
        };

        // Read kernel_version from osRtxInfo.os_id C string if available.
        let kernel_version = elf.find_symbol("osRtxInfo").and_then(|s| {
            let base = elf.struct_layout(&["osRtxInfo_t"])?;
            let os_id_off = base.member_offset("os_id")?;
            read_u32(read_mem, s.address.wrapping_add(os_id_off))
                .ok()
                .filter(|&p| p != 0)
                .and_then(|p| read_c_string_ptr(read_mem, p, 64).ok())
        });

        let info_base = elf.find_symbol("osRtxInfo").map(|s| s.address).unwrap_or(0);
        let roots = self.list_roots(elf);
        let mut tasks: Vec<RtosTask> = Vec::new();
        let mut seen_tcbs: HashSet<u32> = HashSet::new();

        // Include current running thread first (its TCB may sit at head of ready list too).
        if let Some(cur) = current_tcb.filter(|&c| c != 0) {
            if cur & 3 != 0 || !self.in_sram(cur) {
                warnings.push(format!(
                    "osRtxInfo.thread.run.curr 地址 0x{cur:08X} 不在 SRAM 合法范围"
                ));
            } else if seen_tcbs.insert(cur) {
                if let Ok(t) = self.read_tcb(
                    elf,
                    read_mem,
                    cur,
                    "running",
                    current_tcb,
                    &off,
                    watermark_flag,
                    &mut warnings,
                ) {
                    tasks.push(t);
                }
            }
        }

        for (root_rel_off, label, is_delay) in roots {
            let ptr_addr = info_base.wrapping_add(root_rel_off);
            let mut node = match read_u32(read_mem, ptr_addr) {
                Ok(v) => v,
                Err(err) => {
                    warnings.push(format!("读取 RTX5 {label} 链表根指针失败：{}", err.message));
                    continue;
                }
            };
            let next_off = if is_delay {
                off.delay_next
            } else {
                off.thread_next
            };
            let mut visited: HashSet<u32> = HashSet::new();
            let mut steps = 0usize;
            while node != 0 {
                steps += 1;
                if steps > MAX_TASKS || !visited.insert(node) {
                    warnings.push(format!(
                        "RTX5 {label} 链表在节点 0x{node:08X} 出现重复或超过上限 {MAX_TASKS}（防环终止）"
                    ));
                    break;
                }
                if node & 3 != 0 || !self.in_sram(node) {
                    warnings.push(format!(
                        "RTX5 {label} 链表出现非法 TCB 地址 0x{node:08X}，终止该链遍历"
                    ));
                    break;
                }
                if seen_tcbs.insert(node) {
                    match self.read_tcb(
                        elf,
                        read_mem,
                        node,
                        label,
                        current_tcb,
                        &off,
                        watermark_flag,
                        &mut warnings,
                    ) {
                        Ok(task) => tasks.push(task),
                        Err(err) => {
                            warnings
                                .push(format!("解析 RTX5 TCB 0x{node:08X} 失败：{}", err.message));
                        }
                    }
                }
                node = match read_u32(read_mem, node.wrapping_add(next_off)) {
                    Ok(next) => next,
                    Err(err) => {
                        warnings.push(format!(
                            "读取 RTX5 TCB 0x{node:08X} 链表后继失败：{}",
                            err.message
                        ));
                        break;
                    }
                };
            }
        }

        tasks.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.tcb_address.cmp(&b.tcb_address))
        });

        let task_count = tasks.len();
        Ok(RtosReport {
            kernel: "rtx5".to_owned(),
            kernel_version,
            rtos_kind: Some("rtx5".to_owned()),
            detected: true,
            tick_count,
            task_count,
            tasks,
            warnings,
        })
    }
}
