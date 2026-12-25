//! Eclipse ThreadX (v6.4.2_rel, MIT License) task awareness provider.
//!
//! Fact sources (ThreadX v6.4.2_rel):
//! - `common/inc/tx_api.h` / `tx_thread.h`: `TX_THREAD` (`tx_thread_name`,
//!   `tx_thread_priority`, `tx_thread_state`, `tx_thread_stack_start`,
//!   `tx_thread_stack_end`, `tx_thread_stack_size`, `tx_thread_stack_ptr`,
//!   `tx_thread_created_next`), global `_tx_thread_created_ptr` and
//!   `_tx_thread_current_ptr`, `TX_READY=0`, `TX_COMPLETED=1`, `TX_TERMINATED=2`,
//!   `TX_SUSPENDED=3`, `TX_SLEEP=4`, `TX_*_SUSP` 5..14.
//! - `common/src/tx_thread_create.c`: circular doubly linked list of created
//!   threads (`tx_thread_created_next` returns to first node), and
//!   `tx_thread_stack_end = stack_start + stack_size - 1` (inclusive last byte).

use std::collections::HashSet;

use ep_core::{ErrorCategory, ErrorInfo};

use super::{read_c_string_ptr, read_u32, RtosProvider, RtosReport, RtosTask};
use crate::elf::LoadedElf;

const MAX_TASKS: usize = 1024;

/// ThreadX TCB provider.
#[derive(Debug, Clone, Copy)]
pub struct ThreadXProvider {
    pub ram_base: u32,
    pub ram_size: u32,
}

struct ThreadXOffsets {
    tcb_read_len: u32,
    name: u32,
    priority: u32,
    state: u32,
    stack_start: u32,
    stack_end: u32,
    stack_size: u32,
    stack_ptr: u32,
    created_next: u32,
}

impl ThreadXProvider {
    fn in_sram(&self, addr: u32) -> bool {
        let end = u64::from(self.ram_base) + u64::from(self.ram_size);
        u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < end
    }

    fn in_ram_window(&self, addr: u32) -> bool {
        let ram_end = u64::from(self.ram_base) + u64::from(self.ram_size);
        u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < ram_end
            || (u64::from(addr) >= 0x2000_0000 && u64::from(addr) < 0x2008_0000)
    }

    fn offsets(&self, elf: &LoadedElf) -> Option<ThreadXOffsets> {
        let tcb = elf.struct_layout(&[
            "TX_THREAD",
            "TX_THREAD_STRUCT",
            "struct TX_THREAD_STRUCT",
            "struct TX_THREAD",
        ])?;
        let name = tcb.member_offset("tx_thread_name")?;
        let priority = tcb.member_offset("tx_thread_priority")?;
        let state = tcb.member_offset("tx_thread_state")?;
        let stack_start = tcb.member_offset("tx_thread_stack_start")?;
        let stack_end = tcb.member_offset("tx_thread_stack_end")?;
        let stack_ptr = tcb.member_offset("tx_thread_stack_ptr")?;
        let created_next = tcb.member_offset("tx_thread_created_next")?;
        let stack_size_off = tcb.member_offset("tx_thread_stack_size");
        let tcb_read_len = tcb.byte_size.max(created_next + 4).max(state + 4).min(4096);
        Some(ThreadXOffsets {
            tcb_read_len,
            name,
            priority,
            state,
            stack_start,
            stack_end,
            stack_size: stack_size_off.unwrap_or(0),
            stack_ptr,
            created_next,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn read_tcb(
        &self,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        tcb_addr: u32,
        current_tcb: Option<u32>,
        off: &ThreadXOffsets,
        warnings: &mut Vec<String>,
    ) -> Result<RtosTask, ErrorInfo> {
        let bytes = read_mem(tcb_addr, off.tcb_read_len)?;
        if bytes.len() < off.tcb_read_len as usize {
            return Err(ErrorInfo::new(
                ep_core::codes::MEMORY_OUT_OF_RANGE,
                ErrorCategory::Target,
                format!(
                    "ThreadX TCB 0x{tcb_addr:08X} 读取字节数不足（{} < {}）",
                    bytes.len(),
                    off.tcb_read_len
                ),
            ));
        }
        let u32_at = |o: u32| -> u32 {
            let i = o as usize;
            u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        };

        let name_ptr = u32_at(off.name);
        let name = if name_ptr == 0 {
            format!("<unnamed_0x{tcb_addr:X}>")
        } else {
            read_c_string_ptr(read_mem, name_ptr, 32).unwrap_or_else(|_| {
                warnings.push(format!(
                    "ThreadX 线程 0x{tcb_addr:08X} 名称指针 0x{name_ptr:08X} 读取失败，回退 <unnamed>"
                ));
                format!("<unnamed_0x{tcb_addr:X}>")
            })
        };

        let priority = u32_at(off.priority);
        let state_raw = u32_at(off.state);
        let is_current = current_tcb.is_some_and(|c| c != 0 && c == tcb_addr);
        let state = map_threadx_state(state_raw, is_current).to_owned();

        let stack_base = u32_at(off.stack_start);
        let stack_end_inclusive = u32_at(off.stack_end);
        let stack_ptr = u32_at(off.stack_ptr);
        let stack_size_from_field = if off.stack_size > 0 {
            let v = u32_at(off.stack_size);
            if v > 0 {
                Some(v)
            } else {
                None
            }
        } else {
            None
        };
        // In ThreadX v6.4.2, tx_thread_stack_end = stack_start + stack_size - 1.
        let stack_size = stack_size_from_field.or_else(|| {
            if stack_end_inclusive >= stack_base {
                Some(stack_end_inclusive - stack_base + 1)
            } else {
                None
            }
        });
        let stack_top = stack_size
            .map(|sz| stack_base.saturating_add(sz))
            .unwrap_or_else(|| stack_end_inclusive.saturating_add(1).max(stack_base));

        let note_str = if !self.in_ram_window(stack_base) || stack_top <= stack_base {
            "ThreadX 栈基址不在合法 RAM 窗口或区间异常，且默认无可靠栈填充水位".to_owned()
        } else {
            "ThreadX 默认不在 create 时保证固定已知高水位图案（TX_DISABLE_STACK_FILLING 或自定义 TX_STACK_FILL 均可能存在），本 provider 诚实返回 stack_free_bytes=null；stack_used_current_estimate_bytes=(stack_end+1-stack_pointer) 仅为当前 SP 占用估算，非历史峰值".to_owned()
        };
        let stack_used_current_estimate_bytes = if stack_top >= stack_ptr {
            Some(stack_top - stack_ptr)
        } else {
            None
        };
        let stack_free_note = Some(note_str);
        let _ = stack_end_inclusive;

        Ok(RtosTask {
            name,
            tcb_address: tcb_addr,
            state,
            list_state: None,
            priority,
            stack_base,
            stack_top,
            stack_size,
            stack_pointer: stack_ptr,
            stack_free_bytes: None,
            stack_high_watermark_method: Some("unavailable_threadx_no_default_fill".to_owned()),
            is_current,
            state_raw: Some(state_raw),
            stack_free_note,
            stack_used_current_estimate_bytes,
        })
    }
}

fn map_threadx_state(raw: u32, is_current: bool) -> &'static str {
    if is_current {
        return "running";
    }
    match raw {
        0 => "ready",        // TX_READY
        1 => "completed",    // TX_COMPLETED
        2 => "terminated",   // TX_TERMINATED
        3 => "suspended",    // TX_SUSPENDED
        4 => "blocked",      // TX_SLEEP
        5..=14 => "blocked", // TX_QUEUE_SUSP..TX_PRIORITY_CHANGE
        _ => "unknown",
    }
}

impl RtosProvider for ThreadXProvider {
    fn kernel_name(&self) -> &'static str {
        "threadx"
    }

    fn detect(&self, elf: &LoadedElf) -> bool {
        elf.find_symbol("_tx_thread_created_ptr").is_some() && self.offsets(elf).is_some()
    }

    fn snapshot(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<RtosReport, ErrorInfo> {
        if !self.detect(elf) {
            return Ok(RtosReport::not_detected(
                "threadx",
                vec!["未检测到 ThreadX 符号 _tx_thread_created_ptr 或 TX_THREAD DWARF 成员偏移不完整".to_owned()],
            ));
        }
        let Some(off) = self.offsets(elf) else {
            return Ok(RtosReport::not_detected(
                "threadx",
                vec!["ThreadX DWARF 偏移解析失败".to_owned()],
            ));
        };
        let mut warnings = Vec::new();
        warnings.push(
            "ThreadX 不提供保证默认栈填充水位的 stack_free_bytes（返回 null）；stack_used_current_estimate_bytes 仅反映当前 SP 到栈顶的瞬时使用量".to_owned(),
        );

        let current_tcb = elf
            .find_symbol("_tx_thread_current_ptr")
            .and_then(|s| read_u32(read_mem, s.address).ok())
            .filter(|&v| v != 0);

        let tick_count = read_u32(
            read_mem,
            elf.find_symbol("_tx_timer_system_clock")
                .map(|s| s.address)
                .unwrap_or(u32::MAX),
        )
        .ok();

        let mut tasks: Vec<RtosTask> = Vec::new();
        let mut seen_tcbs: HashSet<u32> = HashSet::new();

        let mut node = elf
            .find_symbol("_tx_thread_created_ptr")
            .map(|s| read_u32(read_mem, s.address))
            .transpose()?
            .unwrap_or(0);

        if node != 0 {
            let first = node;
            let mut steps = 0usize;
            loop {
                steps += 1;
                if steps > MAX_TASKS {
                    warnings.push(format!(
                        "ThreadX 创建链表遍历超过 {MAX_TASKS} 个节点，防死循环终止"
                    ));
                    break;
                }
                if node == 0 {
                    break;
                }
                if node & 3 != 0 || !self.in_sram(node) {
                    warnings.push(format!(
                        "ThreadX 创建链表出现非法 TCB 地址 0x{node:08X}，终止遍历"
                    ));
                    break;
                }
                if !seen_tcbs.insert(node) {
                    if node != first {
                        warnings.push(format!(
                            "ThreadX 创建链表节点 0x{node:08X} 重复（非首尾回环），终止遍历"
                        ));
                    }
                    break;
                }
                match self.read_tcb(read_mem, node, current_tcb, &off, &mut warnings) {
                    Ok(task) => tasks.push(task),
                    Err(err) => {
                        warnings.push(format!(
                            "解析 ThreadX TCB 0x{node:08X} 失败：{}",
                            err.message
                        ));
                    }
                }
                match read_u32(read_mem, node.wrapping_add(off.created_next)) {
                    Ok(next) => {
                        node = next;
                        if node == first {
                            break;
                        }
                    }
                    Err(err) => {
                        warnings.push(format!("读取 ThreadX created_next 失败：{}", err.message));
                        break;
                    }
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
            kernel: "threadx".to_owned(),
            // ThreadX kernel has no exported runtime version string symbol; do not fabricate.
            kernel_version: None,
            rtos_kind: Some("threadx".to_owned()),
            detected: true,
            tick_count,
            task_count,
            tasks,
            warnings,
        })
    }
}
