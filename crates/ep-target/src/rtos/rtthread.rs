//! RT-Thread (v5.2.2, Apache-2.0) task awareness provider.
//!
//! Fact sources (RT-Thread v5.2.2 commit ddf52e2cdd977f14fc04035c88672ac204aec713):
//! - `src/object.c`: static `_object_container` array of `struct rt_object_information`
//!   (`type`, `object_list` `rt_list_t`). Thread entry is found by matching element `type`
//!   against `RT_Object_Class_Thread` (0x01 from DWARF enum `rt_object_class_type`).
//!   List nodes are `struct rt_object.list`; `rt_thread` embeds `parent` (`struct rt_object`).
//!   Container-of: `tcb = node - offset(parent.list_in_object) - offset(object_in_thread)`.
//!   Note: `rt_list_t` is a circular doubly linked list with `next`/`prev`.
//! - `src/cpu_up.c` + `src/thread.c`: `rt_thread_self()` returns `_cpu.current_thread`
//!   (static `_cpu` in `cpu_up.c`, `struct rt_cpu.current_thread` via DWARF).
//! - `include/rtdef.h`, `include/rtsched.h`: `name` is inline `char[RT_NAME_MAX]` in
//!   `rt_object` (or `const char *` when `RT_NAME_MAX == 0`); priority is `rt_uint8_t` in
//!   `sched_thread_ctx.sched_thread_priv.current_priority`; `stat` is `rt_uint8_t` in
//!   `sched_thread_ctx.stat` (`RT_THREAD_STAT_MASK = 0x07`: INIT=0, CLOSE=1, READY=2,
//!   RUNNING=3, SUSPEND=4; 5/6/7 also suspend variants). Lower priority number = higher
//!   scheduling priority (raw numeric value reported unchanged).
//! - `src/thread.c`: `_thread_init` fills `thread->stack_addr` with `'#'` (0x23) for
//!   `thread->stack_size` bytes unconditionally.

use std::collections::HashSet;

use ep_core::{ErrorCategory, ErrorInfo};

use super::{read_c_string_ptr, read_u32, RtosProvider, RtosReport, RtosTask};
use crate::elf::{LoadedElf, SymbolKind};

const MAX_TASKS: usize = 1024;
const MAX_WATERMARK_WORDS: u32 = 4096;
const RT_STACK_FILL_WORD: u32 = 0x2323_2323;

/// RT-Thread TCB provider.
#[derive(Debug, Clone, Copy)]
pub struct RtThreadProvider {
    pub ram_base: u32,
    pub ram_size: u32,
}

struct RtThreadOffsets {
    tcb_read_len: u32,
    obj_in_thread: u32,
    list_in_object: u32,
    name_in_object: u32,
    name_inline: bool,
    name_len: u32,
    sp: u32,
    stack_addr: u32,
    stack_size: u32,
    stat: u32,
    prio: u32,
    info_type: u32,
    info_list: u32,
    info_stride: u32,
    cpu_current: u32,
}

impl RtThreadProvider {
    fn in_ram_window(&self, addr: u32) -> bool {
        let ram_end = u64::from(self.ram_base) + u64::from(self.ram_size);
        (u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < ram_end)
            || (u64::from(addr) >= 0x2000_0000 && u64::from(addr) < 0x2008_0000)
    }

    fn offsets(&self, elf: &LoadedElf) -> Option<RtThreadOffsets> {
        let thread = elf.struct_layout(&["struct rt_thread", "rt_thread"])?;
        let object = elf.struct_layout(&["struct rt_object", "rt_object"])?;
        let info = elf.struct_layout(&["struct rt_object_information", "rt_object_information"])?;
        let cpu = elf.struct_layout(&["struct rt_cpu", "rt_cpu"])?;

        let obj_in_thread = thread.member_offset("parent").unwrap_or(0);
        let list_in_object = object.member_offset("list")?;
        let name_in_object = object.member_offset("name")?;
        let (name_inline, name_len) =
            match elf.struct_member_type_shape(&["struct rt_object", "rt_object"], "name") {
                Some((tag, _len)) if tag == gimli::DW_TAG_pointer_type => (false, 32),
                Some((_, Some(len))) => (true, len.max(1)),
                _ => (true, 32),
            };

        let sp = thread.member_offset("sp")?;
        let stack_addr = thread.member_offset("stack_addr")?;
        let stack_size = thread.member_offset("stack_size")?;
        let stat = elf
            .struct_member_offset(&["struct rt_thread", "rt_thread"], "sched_thread_ctx.stat")
            .or_else(|| thread.member_offset("stat"))?;
        let prio = elf
            .struct_member_offset(
                &["struct rt_thread", "rt_thread"],
                "sched_thread_ctx.sched_thread_priv.current_priority",
            )
            .or_else(|| thread.member_offset("current_priority"))?;

        let info_type = info.member_offset("type")?;
        let info_list = info.member_offset("object_list")?;
        let info_stride = info.byte_size.max(info_list + 8).max(16);

        let cpu_current = cpu.member_offset("current_thread")?;
        let tcb_read_len = thread
            .byte_size
            .max(sp + 4)
            .max(stack_addr + 4)
            .max(stack_size + 4)
            .max(stat + 4)
            .max(prio + 4)
            .max(obj_in_thread + name_in_object + name_len + 4)
            .min(4096);

        Some(RtThreadOffsets {
            tcb_read_len,
            obj_in_thread,
            list_in_object,
            name_in_object,
            name_inline,
            name_len,
            sp,
            stack_addr,
            stack_size,
            stat,
            prio,
            info_type,
            info_list,
            info_stride,
            cpu_current,
        })
    }

    fn find_thread_list_head(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        off: &RtThreadOffsets,
        warnings: &mut Vec<String>,
    ) -> Option<u32> {
        // Preferred: _object_container array scan matching type == RT_Object_Class_Thread (0x01)
        if let Some(sym) = elf.find_symbol("_object_container") {
            let expected_type = elf
                .enum_variant_value("rt_object_class_type", "RT_Object_Class_Thread")
                .unwrap_or(1) as u32;
            // Read up to 64 entries to find thread object info (robust to layout order).
            let max_scan = if sym.size > 0 {
                (sym.size as u32 / off.info_stride).clamp(1, 64)
            } else {
                32
            };
            for i in 0..max_scan {
                let entry = sym.address.wrapping_add(i.wrapping_mul(off.info_stride));
                match read_u32(read_mem, entry.wrapping_add(off.info_type)) {
                    Ok(t) if t & !0x80 == expected_type => {
                        return Some(entry.wrapping_add(off.info_list));
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warnings.push(format!(
                            "读取 _object_container[{i}] 类型失败：{}",
                            err.message
                        ));
                        break;
                    }
                }
            }
            // Fallback to enum RT_Object_Info_Thread index if type field scan failed.
            if let Some(idx) =
                elf.enum_variant_value("rt_object_info_type", "RT_Object_Info_Thread")
            {
                if (0..64).contains(&idx) {
                    return Some(
                        sym.address
                            .wrapping_add((idx as u32).wrapping_mul(off.info_stride))
                            .wrapping_add(off.info_list),
                    );
                }
            }
        }

        // Optional fallback: global rt_thread_list head (some builds expose a dedicated list head).
        if let Some(sym) = elf.find_symbol("rt_thread_list") {
            if let Ok(ptr) = read_u32(read_mem, sym.address) {
                if ptr != 0 && self.in_ram_window(ptr) {
                    return Some(ptr);
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn read_tcb(
        &self,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        tcb_addr: u32,
        current_tcb: Option<u32>,
        off: &RtThreadOffsets,
        warnings: &mut Vec<String>,
    ) -> Result<RtosTask, ErrorInfo> {
        let bytes = read_mem(tcb_addr, off.tcb_read_len)?;
        if bytes.len() < off.tcb_read_len as usize {
            return Err(ErrorInfo::new(
                ep_core::codes::MEMORY_OUT_OF_RANGE,
                ErrorCategory::Target,
                format!(
                    "RT-Thread TCB 0x{tcb_addr:08X} 读取字节数不足（{} < {}）",
                    bytes.len(),
                    off.tcb_read_len
                ),
            ));
        }
        let u32_at = |o: u32| -> u32 {
            let i = o as usize;
            u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]])
        };

        let name_addr = tcb_addr
            .wrapping_add(off.obj_in_thread)
            .wrapping_add(off.name_in_object);
        let name = if off.name_inline {
            let start = name_addr as usize - tcb_addr as usize;
            let end = (start + off.name_len as usize).min(bytes.len());
            let mut s = String::new();
            if start < end {
                for &b in &bytes[start..end] {
                    if b == 0 {
                        break;
                    }
                    if b.is_ascii_graphic() || b == b' ' {
                        s.push(char::from(b));
                    }
                }
            }
            if s.is_empty() {
                format!("<unnamed_0x{tcb_addr:X}>")
            } else {
                s
            }
        } else {
            let p = u32_at(name_addr.wrapping_sub(tcb_addr));
            if p == 0 {
                format!("<unnamed_0x{tcb_addr:X}>")
            } else {
                read_c_string_ptr(read_mem, p, 32).unwrap_or_else(|_| {
                    warnings.push(format!(
                        "RT-Thread 线程 0x{tcb_addr:08X} 名称指针 0x{p:08X} 读取失败"
                    ));
                    format!("<unnamed_0x{tcb_addr:X}>")
                })
            }
        };

        let priority = u32::from(bytes[off.prio as usize]);
        let state_raw = u32::from(bytes[off.stat as usize]);
        let is_current = current_tcb.is_some_and(|c| c != 0 && c == tcb_addr);
        let state = if is_current {
            "running".to_owned()
        } else {
            map_rtthread_state(state_raw).to_owned()
        };

        let stack_pointer = u32_at(off.sp);
        let stack_base = u32_at(off.stack_addr);
        let stack_size_val = u32_at(off.stack_size);
        let stack_size = if stack_size_val > 0 {
            Some(stack_size_val)
        } else {
            None
        };
        let stack_top = stack_base.saturating_add(stack_size_val);

        let (stack_free_bytes, method, note) = if stack_size_val < 4
            || stack_base & 3 != 0
            || !self.in_ram_window(stack_base)
        {
            (
                None,
                "0x23_fill_scan_invalid_range".to_owned(),
                Some("RT-Thread 栈基址未对齐、不在合法 RAM 窗口或 stack_size 过小，未执行 0x23 水位扫描".to_owned()),
            )
        } else {
            self.measure_watermark(read_mem, stack_base, stack_size_val)
        };

        Ok(RtosTask {
            name,
            tcb_address: tcb_addr,
            state,
            list_state: Some("object_container".to_owned()),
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
                                "0x23_fill_scan_read_failed".to_owned(),
                                Some("读取 RT-Thread 栈底内存失败，未返回栈水位".to_owned()),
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
            if val == RT_STACK_FILL_WORD {
                free_words += 1;
            } else {
                break;
            }
        }
        (
            Some(free_words.saturating_mul(4)),
            if free_words == 0 {
                "0x23_fill_scan_bottom_written".to_owned()
            } else {
                "0x23_fill_scan".to_owned()
            },
            Some("RT-Thread '#' (0x23) 填充扫描（src/thread.c _thread_init 固定 rt_memset '#')，属于历史低水位含义".to_owned()),
        )
    }
}

fn map_rtthread_state(raw: u32) -> &'static str {
    match raw & 0x07 {
        0 => "init",        // RT_THREAD_INIT = 0x00
        1 => "close",       // RT_THREAD_CLOSE = 0x01
        2 => "ready",       // RT_THREAD_READY = 0x02
        3 => "running",     // RT_THREAD_RUNNING = 0x03
        4..=7 => "suspend", // RT_THREAD_SUSPEND_MASK = 0x04 (4/5/6/7 suspend variants)
        _ => "unknown",
    }
}

impl RtosProvider for RtThreadProvider {
    fn kernel_name(&self) -> &'static str {
        "rtthread"
    }

    fn detect(&self, elf: &LoadedElf) -> bool {
        let has_obj_sym = elf.find_symbol("_object_container").is_some();
        let has_init_sym = elf.symbols().iter().any(|s| {
            s.name == "rt_thread_init" && s.kind == SymbolKind::Function && s.address != 0
        });
        has_obj_sym && has_init_sym && self.offsets(elf).is_some()
    }

    fn snapshot(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<RtosReport, ErrorInfo> {
        if !self.detect(elf) {
            return Ok(RtosReport::not_detected(
                "rtthread",
                vec![
                    "未检测到 RT-Thread 符号 _object_container/rt_thread_init 或 rt_thread/rt_object DWARF 成员不完整"
                        .to_owned(),
                ],
            ));
        }
        let Some(off) = self.offsets(elf) else {
            return Ok(RtosReport::not_detected(
                "rtthread",
                vec!["RT-Thread DWARF 成员偏移解析失败".to_owned()],
            ));
        };
        let mut warnings = Vec::new();
        warnings.push(
            "RT-Thread 优先级数值越小优先级越高（原始 uint8 数值照实输出）；栈水位基于 0x23 ('#') 填充扫描".to_owned(),
        );

        // Current thread: static _cpu in src/cpu_up.c -> current_thread member.
        let mut current_tcb = None;
        if let Some(cpu_sym) = elf.find_symbol("_cpu") {
            match read_u32(read_mem, cpu_sym.address.wrapping_add(off.cpu_current)) {
                Ok(v) if v != 0 => current_tcb = Some(v),
                Ok(_) => {}
                Err(err) => {
                    warnings.push(format!("读取 _cpu.current_thread 失败：{}", err.message))
                }
            }
        }

        // Tick count: rt_tick global variable (or per-cpu tick if SMP).
        let tick_count = elf
            .find_symbol("rt_tick")
            .and_then(|s| read_u32(read_mem, s.address).ok());

        let mut tasks: Vec<RtosTask> = Vec::new();
        let mut seen_tcbs: HashSet<u32> = HashSet::new();
        let mut visited_nodes: HashSet<u32> = HashSet::new();

        // Container-of delta from list.next node pointer to thread TCB:
        // `list` field itself is the rt_list_t (rt_list_node) embedded in rt_object, so
        // node address == &object->list == tcb + offset(parent) + offset(list).
        let tcb_offset_from_node = off.obj_in_thread.wrapping_add(off.list_in_object);

        if let Some(head_addr) = self.find_thread_list_head(elf, read_mem, &off, &mut warnings) {
            let mut node = match read_u32(read_mem, head_addr) {
                Ok(v) => v,
                Err(err) => {
                    warnings.push(format!(
                        "读取 RT-Thread 对象容器链表头失败：{}",
                        err.message
                    ));
                    0
                }
            };
            let mut steps = 0usize;
            while node != head_addr && node != 0 {
                steps += 1;
                if steps > MAX_TASKS {
                    warnings.push(format!(
                        "RT-Thread 线程对象链表遍历超过 {MAX_TASKS} 个节点，防死循环终止"
                    ));
                    break;
                }
                if !visited_nodes.insert(node) {
                    warnings.push(format!(
                        "RT-Thread 线程对象链表成环（非头哨兵回环）：节点 0x{node:08X} 重复访问，已终止"
                    ));
                    break;
                }
                if node & 3 != 0 || !self.in_ram_window(node) {
                    warnings.push(format!(
                        "RT-Thread 对象链表出现非法 list 节点地址 0x{node:08X}，终止遍历"
                    ));
                    break;
                }
                let Some(tcb_addr) = node.checked_sub(tcb_offset_from_node) else {
                    warnings.push(format!("链表节点 0x{node:08X} 反推 TCB 地址下溢，跳过"));
                    break;
                };
                if tcb_addr & 3 != 0 || !self.in_ram_window(tcb_addr) {
                    warnings.push(format!(
                        "RT-Thread container-of TCB 0x{tcb_addr:08X} 未对齐或不在 SRAM 范围，跳过"
                    ));
                } else if seen_tcbs.insert(tcb_addr) {
                    match self.read_tcb(read_mem, tcb_addr, current_tcb, &off, &mut warnings) {
                        Ok(task) => tasks.push(task),
                        Err(err) => warnings.push(format!(
                            "解析 RT-Thread TCB 0x{tcb_addr:08X} 失败：{}",
                            err.message
                        )),
                    }
                }
                node = match read_u32(read_mem, node) {
                    Ok(next) => next,
                    Err(err) => {
                        warnings.push(format!("读取 rt_list_node.next 失败：{}", err.message));
                        break;
                    }
                };
            }
        } else {
            warnings.push(
                "未在 _object_container 中找到 RT_Object_Class_Thread 链表或 rt_thread_list 符号"
                    .to_owned(),
            );
        }

        // Supplement current thread if valid and not seen in container.
        if let Some(cur) = current_tcb {
            if cur != 0 && self.in_ram_window(cur) && seen_tcbs.insert(cur) {
                if let Ok(task) = self.read_tcb(read_mem, cur, current_tcb, &off, &mut warnings) {
                    warnings.push(format!(
                        "当前线程 _cpu.current_thread 0x{cur:08X}（{}）未在对象容器中找到，已按 running 补入",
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
            kernel: "rtthread".to_owned(),
            kernel_version: Some("5.2.2".to_owned()),
            rtos_kind: Some("rtthread".to_owned()),
            detected: true,
            tick_count,
            task_count,
            tasks,
            warnings,
        })
    }
}
