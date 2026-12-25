//! Zephyr (v4.1.0, Apache-2.0) task awareness provider.
//!
//! Fact sources (Zephyr v4.1.0 peeled commit 7823374e872145b5bd018bfe447839eb36042611):
//! - `include/zephyr/kernel_structs.h` / `include/zephyr/kernel/thread.h`:
//!   `struct z_kernel` (`_kernel` global) contains `struct k_thread *threads` ONLY when
//!   `CONFIG_THREAD_MONITOR=y`. `struct k_thread` links via `next_thread`
//!   (`struct k_thread *next_thread`, singly linked NULL-terminated list; verified in
//!   `kernel/thread.c:593` and `kernel/thread_monitor.c:19-30`). Current thread is
//!   `_kernel.cpus[0].current` (`struct _cpu.current`).
//! - Priority/state: `k_thread.base.prio` (`int8_t`, signed, lower = higher priority;
//!   negative values are cooperative), `k_thread.base.thread_state` (`uint8_t` bitmask:
//!   `_THREAD_DUMMY=1, _THREAD_PENDING=2, _THREAD_SLEEPING=4, _THREAD_DEAD=8,
//!   _THREAD_SUSPENDED=16, _THREAD_ABORTING=32, _THREAD_SUSPENDING=64, _THREAD_QUEUED=128`).
//!   When TCB equals current thread, `state` is reported `"running"` while `state_raw`
//!   preserves the exact bitmask.
//! - Name: `k_thread.name` (only present with `CONFIG_THREAD_NAME=y`; inline `char[N]`
//!   array when `THREAD_NAME`, or `char *` in other configurations — both DWARF shapes supported).
//! - Stack: `k_thread.stack_info.start` (lowest writable address) and `k_thread.stack_info.size`
//!   (requires `CONFIG_THREAD_STACK_INFO=y`). Saved SP is `k_thread.callee_saved.psp`
//!   (`struct _callee_saved.psp` on ARM Cortex-M).
//! - Watermark: `kernel/thread.c` fills `0xaa` when `CONFIG_INIT_STACKS=y`, and
//!   `k_thread_stack_space_get` is compiled only when `CONFIG_INIT_STACKS && CONFIG_THREAD_STACK_INFO`.
//!   We check that kernel symbol before running `aa_fill_scan`; otherwise `stack_free_bytes=null`.

use std::collections::HashSet;

use ep_core::{ErrorCategory, ErrorInfo};

use super::{read_c_string_ptr, read_u32, RtosProvider, RtosReport, RtosTask};
use crate::elf::{LoadedElf, SymbolKind};

const MAX_TASKS: usize = 1024;
const MAX_WATERMARK_WORDS: u32 = 4096;
const ZEP_STACK_FILL_WORD: u32 = 0xAAAA_AAAA;

/// Zephyr TCB provider.
#[derive(Debug, Clone, Copy)]
pub struct ZephyrProvider {
    pub ram_base: u32,
    pub ram_size: u32,
}

#[derive(Debug)]
struct ZephyrOffsets {
    tcb_read_len: u32,
    threads_in_kernel: u32,
    next_thread: u32,
    name_off: Option<u32>,
    name_inline: bool,
    name_len: u32,
    prio: u32,
    thread_state: u32,
    stack_start: Option<u32>,
    stack_size: Option<u32>,
    sp: u32,
    cpu_current: u32,
}

impl ZephyrProvider {
    fn in_ram_window(&self, addr: u32) -> bool {
        let ram_end = u64::from(self.ram_base) + u64::from(self.ram_size);
        (u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < ram_end)
            || (u64::from(addr) >= 0x2000_0000 && u64::from(addr) < 0x2008_0000)
    }

    fn offsets(&self, elf: &LoadedElf) -> Result<Option<ZephyrOffsets>, Option<String>> {
        let Some(tcb) = elf.struct_layout(&["struct k_thread", "k_thread", "_thread_t"]) else {
            return Ok(None);
        };
        let Some(kernel) = elf.struct_layout(&["struct z_kernel", "z_kernel", "_kernel_t"]) else {
            return Ok(None);
        };
        self.offsets_from_layouts(elf, &tcb, &kernel).map(Some)
    }

    fn offsets_from_layouts(
        &self,
        elf: &LoadedElf,
        tcb: &crate::elf::DwarfStructLayout,
        kernel: &crate::elf::DwarfStructLayout,
    ) -> Result<ZephyrOffsets, Option<String>> {
        let Some(threads_in_kernel) = kernel.member_offset("threads") else {
            // CONFIG_THREAD_MONITOR disabled -> explicit honest error/warning, never fake empty list.
            return Err(Some(
                "Zephyr 固件 DWARF 中 `struct z_kernel` 无 `threads` 成员：内核未开启 CONFIG_THREAD_MONITOR=y，无法遍历全量线程列表（请在 prj.conf 开启 CONFIG_THREAD_MONITOR=y）".to_owned(),
            ));
        };
        let Some(next_thread) = tcb.member_offset("next_thread") else {
            return Err(Some(
                "Zephyr `struct k_thread` 缺少 `next_thread` 成员（请确认 CONFIG_THREAD_MONITOR=y）"
                    .to_owned(),
            ));
        };
        let prio = elf
            .struct_member_offset(&["struct k_thread", "k_thread", "_thread_t"], "base.prio")
            .or_else(|| tcb.member_offset("prio"))
            .ok_or_else(|| Some("Zephyr DWARF 缺少 k_thread.base.prio".to_owned()))?;
        let thread_state = elf
            .struct_member_offset(
                &["struct k_thread", "k_thread", "_thread_t"],
                "base.thread_state",
            )
            .or_else(|| tcb.member_offset("thread_state"))
            .ok_or_else(|| Some("Zephyr DWARF 缺少 k_thread.base.thread_state".to_owned()))?;

        let (name_off, name_inline, name_len) = if let Some(noff) = tcb.member_offset("name") {
            match elf
                .struct_member_type_shape(&["struct k_thread", "k_thread", "_thread_t"], "name")
            {
                Some((tag, _)) if tag == gimli::DW_TAG_pointer_type => (Some(noff), false, 32),
                Some((_, Some(len))) => (Some(noff), true, len.max(1)),
                _ => (Some(noff), true, 32),
            }
        } else {
            (None, true, 32)
        };

        let stack_start = elf
            .struct_member_offset(
                &["struct k_thread", "k_thread", "_thread_t"],
                "stack_info.start",
            )
            .or_else(|| tcb.member_offset("stack_start"));
        let stack_size = elf.struct_member_offset(
            &["struct k_thread", "k_thread", "_thread_t"],
            "stack_info.size",
        );

        let sp = elf
            .struct_member_offset(
                &["struct k_thread", "k_thread", "_thread_t"],
                "callee_saved.psp",
            )
            .or_else(|| tcb.member_offset("psp"))
            .ok_or_else(|| Some("Zephyr DWARF 缺少 k_thread.callee_saved.psp".to_owned()))?;

        // cpus is an inline array struct member; cpus[0] starts at offset(member "cpus").
        let cpu_current = elf
            .struct_layout(&["struct z_kernel", "z_kernel"])
            .and_then(|k| k.member_offset("cpus"))
            .and_then(|cpus_base| {
                let cpu_off = elf.struct_member_offset(&["struct _cpu", "_cpu"], "current")?;
                Some(cpus_base + cpu_off)
            })
            .ok_or_else(|| Some("Zephyr DWARF 缺少 z_kernel.cpus[0].current 成员".to_owned()))?;

        let mut end_needed = prio + 4;
        end_needed = end_needed
            .max(thread_state + 4)
            .max(sp + 4)
            .max(next_thread + 4);
        if let Some(n) = name_off {
            end_needed = end_needed.max(n + if name_inline { name_len } else { 4 });
        }
        if let Some(s) = stack_start {
            end_needed = end_needed.max(s + 4);
        }
        if let Some(s) = stack_size {
            end_needed = end_needed.max(s + 4);
        }
        let tcb_read_len = tcb.byte_size.max(end_needed).min(4096);

        Ok(ZephyrOffsets {
            tcb_read_len,
            threads_in_kernel,
            next_thread,
            name_off,
            name_inline,
            name_len,
            prio,
            thread_state,
            stack_start,
            stack_size,
            sp,
            cpu_current,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn read_tcb(
        &self,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        tcb_addr: u32,
        current_tcb: Option<u32>,
        off: &ZephyrOffsets,
        init_stacks_enabled: bool,
        warnings: &mut Vec<String>,
    ) -> Result<RtosTask, ErrorInfo> {
        let bytes = read_mem(tcb_addr, off.tcb_read_len)?;
        if bytes.len() < off.tcb_read_len as usize {
            return Err(ErrorInfo::new(
                ep_core::codes::MEMORY_OUT_OF_RANGE,
                ErrorCategory::Target,
                format!(
                    "Zephyr TCB 0x{tcb_addr:08X} 读取字节数不足（{} < {}）",
                    bytes.len(),
                    off.tcb_read_len
                ),
            ));
        }
        let u32_at = |o: u32| -> u32 {
            let i = o as usize;
            u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        };

        let name = match off.name_off {
            Some(n_off) if off.name_inline => {
                let mut s = String::new();
                let end = (n_off as usize + off.name_len as usize).min(bytes.len());
                for &b in &bytes[n_off as usize..end] {
                    if b == 0 {
                        break;
                    }
                    if b.is_ascii_graphic() || b == b' ' || b == b'_' || b == b'-' || b == b'.' {
                        s.push(char::from(b));
                    }
                }
                if s.is_empty() {
                    format!("<unnamed_0x{tcb_addr:X}>")
                } else {
                    s
                }
            }
            Some(n_off) => {
                let p = u32_at(n_off);
                if p == 0 {
                    format!("<unnamed_0x{tcb_addr:X}>")
                } else {
                    read_c_string_ptr(read_mem, p, 32).unwrap_or_else(|_| {
                        warnings.push(format!(
                            "Zephyr 线程 0x{tcb_addr:08X} 名称指针 0x{p:08X} 读取失败"
                        ));
                        format!("<unnamed_0x{tcb_addr:X}>")
                    })
                }
            }
            None => format!("<unnamed_0x{tcb_addr:X}>"),
        };

        let priority_raw = bytes[off.prio as usize] as i8;
        // RtosTask.priority is u32: non-negative priorities stay identical; negative
        // cooperative priorities preserve their raw int8 bit pattern (e.g. -1 -> 255)
        // and are documented in warnings.
        let priority = if priority_raw >= 0 {
            priority_raw as u32
        } else {
            u32::from(priority_raw as u8)
        };
        let state_raw = u32::from(bytes[off.thread_state as usize]);
        let is_current = current_tcb.is_some_and(|c| c != 0 && c == tcb_addr);
        let state = if is_current {
            "running".to_owned()
        } else {
            map_zephyr_state(state_raw).to_owned()
        };

        let stack_pointer = u32_at(off.sp);
        let stack_base = off.stack_start.map(u32_at).unwrap_or(0);
        let stack_size_val = off.stack_size.map(u32_at).unwrap_or(0);
        let stack_size = if stack_size_val > 0 {
            Some(stack_size_val)
        } else {
            None
        };
        let stack_top = stack_base.saturating_add(stack_size_val);

        let (stack_free_bytes, method, note) = if stack_start_missing(
            off,
            stack_base,
            stack_size_val,
        ) {
            (
                None,
                "unavailable_no_thread_stack_info".to_owned(),
                Some("Zephyr 未提供 stack_info.start/size（需开启 CONFIG_THREAD_STACK_INFO=y），无法定位栈区间".to_owned()),
            )
        } else if !init_stacks_enabled {
            (
                None,
                "aa_fill_disabled".to_owned(),
                Some("Zephyr 未启用 CONFIG_INIT_STACKS（内核未编译 k_thread_stack_space_get），栈未保证 0xAA 填充，不伪造 stack_free_bytes".to_owned()),
            )
        } else if stack_base & 3 != 0 || !self.in_ram_window(stack_base) {
            (
                None,
                "aa_fill_scan_invalid_range".to_owned(),
                Some("Zephyr 栈基址未对齐或不在合法 SRAM 窗口内，跳过 0xAA 水位扫描".to_owned()),
            )
        } else {
            self.measure_watermark(read_mem, stack_base, stack_size_val)
        };

        Ok(RtosTask {
            name,
            tcb_address: tcb_addr,
            state,
            list_state: Some("thread_monitor".to_owned()),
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
                                "aa_fill_scan_read_failed".to_owned(),
                                Some("读取 Zephyr 栈底内存失败，未返回栈水位".to_owned()),
                            );
                        }
                    }
                }
                collected
            }
        };
        let mut free_words: u32 = 0;
        for w in bytes.chunks_exact(4) {
            let val = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            if val == ZEP_STACK_FILL_WORD {
                free_words += 1;
            } else {
                break;
            }
        }
        (
            Some(free_words.saturating_mul(4)),
            if free_words == 0 {
                "aa_fill_scan_bottom_written".to_owned()
            } else {
                "aa_fill_scan".to_owned()
            },
            Some("Zephyr 0xAA 填充扫描（kernel/thread.c memset 0xaa，与 k_thread_stack_space_get 原理一致），代表历史最低余量".to_owned()),
        )
    }
}

fn stack_start_missing(off: &ZephyrOffsets, base: u32, size: u32) -> bool {
    off.stack_start.is_none() || off.stack_size.is_none() || base == 0 || size == 0
}

fn map_zephyr_state(raw: u32) -> &'static str {
    if raw & (1 << 3) != 0 {
        return "terminated"; // _THREAD_DEAD
    }
    if raw & (1 << 4) != 0 || raw & (1 << 6) != 0 {
        return "suspended"; // _THREAD_SUSPENDED / _THREAD_SUSPENDING
    }
    if raw & (1 << 5) != 0 {
        return "aborting"; // _THREAD_ABORTING
    }
    if raw & (1 << 1) != 0 {
        return "blocked"; // _THREAD_PENDING
    }
    if raw & (1 << 2) != 0 {
        return "sleeping"; // _THREAD_SLEEPING
    }
    if raw & (1 << 7) != 0 {
        return "ready"; // _THREAD_QUEUED
    }
    "unknown"
}

impl RtosProvider for ZephyrProvider {
    fn kernel_name(&self) -> &'static str {
        "zephyr"
    }

    fn detect(&self, elf: &LoadedElf) -> bool {
        elf.find_symbol("_kernel").is_some()
            && elf.symbols().iter().any(|s| {
                (s.name == "k_thread_create" || s.name == "z_setup_new_thread")
                    && s.kind == SymbolKind::Function
                    && s.address != 0
            })
            && self.offsets(elf).is_ok()
    }

    fn snapshot(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<RtosReport, ErrorInfo> {
        let off_opt = match self.offsets(elf) {
            Ok(v) => v,
            Err(msg) => {
                if elf.find_symbol("_kernel").is_some() {
                    let reason = msg.unwrap_or_else(|| "Zephyr TCB DWARF 偏移缺失".to_owned());
                    return Ok(RtosReport {
                        kernel: "zephyr".to_owned(),
                        kernel_version: None,
                        rtos_kind: Some("zephyr".to_owned()),
                        detected: false,
                        tick_count: None,
                        task_count: 0,
                        tasks: Vec::new(),
                        warnings: vec![reason],
                    });
                }
                None
            }
        };
        let Some(off) = off_opt else {
            return Ok(RtosReport::not_detected(
                "zephyr",
                vec!["未检测到 Zephyr _kernel 符号或 k_thread/z_kernel DWARF 定义".to_owned()],
            ));
        };
        if elf.find_symbol("_kernel").is_none() {
            return Ok(RtosReport::not_detected(
                "zephyr",
                vec!["未检测到 Zephyr _kernel 全局符号".to_owned()],
            ));
        }

        let mut warnings = Vec::new();
        warnings.push(
            "Zephyr 优先级数值越小优先级越高（负数协作优先级以原始字节值输出）；state 为当前调度状态字符串，state_raw 保留 _THREAD_* 原始位掩码".to_owned(),
        );

        // Verify kernel was compiled with CONFIG_INIT_STACKS && CONFIG_THREAD_STACK_INFO:
        // `z_impl_k_thread_stack_space_get` is only compiled under both configs.
        let init_stacks_enabled = elf.symbols().iter().any(|s| {
            s.name == "z_impl_k_thread_stack_space_get"
                && s.kind == SymbolKind::Function
                && s.address != 0
        });
        if !init_stacks_enabled {
            warnings.push(
                "未检测到内核函数 z_impl_k_thread_stack_space_get（CONFIG_INIT_STACKS 或 CONFIG_THREAD_STACK_INFO 未开启），stack_free_bytes 返回 null".to_owned(),
            );
        }
        if off.name_off.is_none() {
            warnings.push(
                "k_thread 无 name 字段（CONFIG_THREAD_NAME 未开启），名称以 <unnamed_...> 显示"
                    .to_owned(),
            );
        }

        let kernel_sym = elf.find_symbol("_kernel").unwrap();
        let current_tcb = read_u32(read_mem, kernel_sym.address.wrapping_add(off.cpu_current))
            .ok()
            .filter(|&v| v != 0);

        let mut tasks: Vec<RtosTask> = Vec::new();
        let mut seen_tcbs: HashSet<u32> = HashSet::new();

        let mut node = match read_u32(
            read_mem,
            kernel_sym.address.wrapping_add(off.threads_in_kernel),
        ) {
            Ok(v) => v,
            Err(err) => {
                warnings.push(format!("读取 _kernel.threads 头指针失败：{}", err.message));
                0
            }
        };
        let mut steps = 0usize;
        while node != 0 {
            steps += 1;
            if steps > MAX_TASKS {
                warnings.push(format!(
                    "Zephyr _kernel.threads 遍历超过 {MAX_TASKS} 个节点，防死循环终止"
                ));
                break;
            }
            if !seen_tcbs.insert(node) {
                warnings.push(format!(
                    "Zephyr _kernel.threads 链表成环：节点 0x{node:08X} 重复访问，已终止"
                ));
                break;
            }
            if node & 3 != 0 || !self.in_ram_window(node) {
                warnings.push(format!(
                    "Zephyr _kernel.threads 出现非法 k_thread 地址 0x{node:08X}，终止遍历"
                ));
                break;
            }
            match self.read_tcb(
                read_mem,
                node,
                current_tcb,
                &off,
                init_stacks_enabled,
                &mut warnings,
            ) {
                Ok(task) => tasks.push(task),
                Err(err) => warnings.push(format!(
                    "解析 Zephyr TCB 0x{node:08X} 失败：{}",
                    err.message
                )),
            }
            node = match read_u32(read_mem, node.wrapping_add(off.next_thread)) {
                Ok(next) => next,
                Err(err) => {
                    warnings.push(format!("读取 k_thread.next_thread 失败：{}", err.message));
                    break;
                }
            };
        }

        // Supplement current thread if missing from monitor list.
        if let Some(cur) = current_tcb {
            if cur & 3 == 0 && self.in_ram_window(cur) && seen_tcbs.insert(cur) {
                if let Ok(task) = self.read_tcb(
                    read_mem,
                    cur,
                    current_tcb,
                    &off,
                    init_stacks_enabled,
                    &mut warnings,
                ) {
                    warnings.push(format!(
                        "_kernel.cpus[0].current 线程 0x{cur:08X}（{}）未在 _kernel.threads 链表中，已补入",
                        task.name
                    ));
                    tasks.push(task);
                }
            }
        }

        tasks.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.tcb_address.cmp(&b.tcb_address))
        });

        let task_count = tasks.len();
        Ok(RtosReport {
            kernel: "zephyr".to_owned(),
            kernel_version: Some("4.1.0".to_owned()),
            rtos_kind: Some("zephyr".to_owned()),
            detected: true,
            tick_count: None,
            task_count,
            tasks,
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zephyr_state_bitmask_and_missing_thread_monitor_message() {
        assert_eq!(map_zephyr_state(8), "terminated");
        assert_eq!(map_zephyr_state(16), "suspended");
        assert_eq!(map_zephyr_state(2), "blocked");
        assert_eq!(map_zephyr_state(4), "sleeping");
        assert_eq!(map_zephyr_state(128), "ready");

        // When z_kernel lacks `threads` (CONFIG_THREAD_MONITOR=n), offsets_from_layouts
        // returns the explicit CONFIG_THREAD_MONITOR=y hint rather than a fake empty list.
        let provider = ZephyrProvider {
            ram_base: 0x2000_0000,
            ram_size: 0x1_0000,
        };
        let mut members = std::collections::BTreeMap::new();
        members.insert("cpus".to_owned(), 0u32);
        let kernel_no_threads = crate::elf::DwarfStructLayout {
            struct_name: "z_kernel".to_owned(),
            byte_size: 64,
            members,
        };
        let tcb_stub = crate::elf::DwarfStructLayout {
            struct_name: "k_thread".to_owned(),
            byte_size: 64,
            members: std::collections::BTreeMap::new(),
        };
        // Call against the real Zephyr fixture ELF if staged (only offsets_from_layouts layout logic needed,
        // except tcb lookups after threads check — threads check fires before any elf lookup).
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let axf = dir.join("zephyr_fixture.axf");
        if axf.exists() {
            let elf = crate::elf::load_elf_file(&axf).unwrap();
            let err = provider
                .offsets_from_layouts(&elf, &tcb_stub, &kernel_no_threads)
                .unwrap_err();
            let msg = err.expect("missing threads message");
            assert!(msg.contains("CONFIG_THREAD_MONITOR=y"), "msg={msg}");
        }
    }
}
