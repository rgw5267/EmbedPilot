//! Pluggable RTOS task awareness (FreeRTOS provider) with pure host-side parsing.
//!
//! All target memory reads go through an injected `read_mem` closure so this module
//! has zero hardware dependencies and can be tested fully offline against an
//! in-memory SRAM image built from real DWARF struct member offsets.

use std::collections::HashSet;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use ep_core::{Confidence, ErrorInfo};

use crate::elf::{DwarfStructLayout, LoadedElf};
use crate::fault::ExceptionFrameInfo;

pub mod rtthread;
pub mod rtx5;
pub mod threadx;
pub mod zephyr;
pub use rtthread::RtThreadProvider;
pub use rtx5::Rtx5Provider;
pub use threadx::ThreadXProvider;
pub use zephyr::ZephyrProvider;

const DEFAULT_SRAM_BASE: u32 = 0x2000_0000;
const DEFAULT_SRAM_SIZE: u32 = 0x0001_0000; // 64 KiB
const MAX_LIST_ITEMS: u32 = 256;
const MAX_BUCKET_ITERATIONS: usize = 128;
const MAX_CONSECUTIVE_BAD_ITEMS: usize = 8;
const MAX_READY_BUCKETS: u32 = 32;
const MAX_WATERMARK_WORDS: u32 = 4096;
const STACK_FILL_WORD: u32 = 0xA5A5_A5A5;

/// RTOS kernel family identifier used in `rtos_kind` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RtosKind {
    #[serde(rename = "freertos")]
    Freertos,
    #[serde(rename = "rtx5")]
    Rtx5,
    #[serde(rename = "threadx")]
    ThreadX,
    #[serde(rename = "rtthread")]
    RtThread,
    #[serde(rename = "zephyr")]
    Zephyr,
}

impl RtosKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Freertos => "freertos",
            Self::Rtx5 => "rtx5",
            Self::ThreadX => "threadx",
            Self::RtThread => "rtthread",
            Self::Zephyr => "zephyr",
        }
    }
}

impl std::fmt::Display for RtosKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Selector for `--rtos <auto|freertos|rtx5|threadx|rtthread|zephyr>` (defaults to `Auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtosFilter {
    #[default]
    Auto,
    Freertos,
    Rtx5,
    ThreadX,
    RtThread,
    Zephyr,
}

impl RtosFilter {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Freertos => "freertos",
            Self::Rtx5 => "rtx5",
            Self::ThreadX => "threadx",
            Self::RtThread => "rtthread",
            Self::Zephyr => "zephyr",
        }
    }

    pub const fn kind(self) -> Option<RtosKind> {
        match self {
            Self::Auto => None,
            Self::Freertos => Some(RtosKind::Freertos),
            Self::Rtx5 => Some(RtosKind::Rtx5),
            Self::ThreadX => Some(RtosKind::ThreadX),
            Self::RtThread => Some(RtosKind::RtThread),
            Self::Zephyr => Some(RtosKind::Zephyr),
        }
    }
}

impl FromStr for RtosFilter {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "freertos" => Ok(Self::Freertos),
            "rtx5" => Ok(Self::Rtx5),
            "threadx" => Ok(Self::ThreadX),
            "rtthread" => Ok(Self::RtThread),
            "zephyr" => Ok(Self::Zephyr),
            other => Err(format!(
                "不支持的 --rtos 值 `{other}`（可选 auto / freertos / rtx5 / threadx / rtthread / zephyr）"
            )),
        }
    }
}

/// Snapshot kernel objects via the selected provider or auto-detection order.
pub fn snapshot_rtos(
    elf: &LoadedElf,
    ram_base: u32,
    ram_size: u32,
    filter: RtosFilter,
    read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
) -> Result<RtosReport, ErrorInfo> {
    match filter {
        RtosFilter::Auto => {
            let fr = FreeRtosProvider { ram_base, ram_size };
            if fr.detect(elf) {
                return fr.snapshot(elf, read_mem);
            }
            let rtx = Rtx5Provider { ram_base, ram_size };
            if rtx.detect(elf) {
                return rtx.snapshot(elf, read_mem);
            }
            let tx = ThreadXProvider { ram_base, ram_size };
            if tx.detect(elf) {
                return tx.snapshot(elf, read_mem);
            }
            let rt = RtThreadProvider { ram_base, ram_size };
            if rt.detect(elf) {
                return rt.snapshot(elf, read_mem);
            }
            let zep = ZephyrProvider { ram_base, ram_size };
            // Also run Zephyr snapshot directly if _kernel symbol exists (to surface THREAD_MONITOR hint).
            if zep.detect(elf) || elf.find_symbol("_kernel").is_some() {
                let r = zep.snapshot(elf, read_mem)?;
                if r.detected {
                    return Ok(r);
                }
                if elf.find_symbol("_kernel").is_some()
                    && r.warnings.iter().any(|w| w.contains("THREAD_MONITOR"))
                {
                    return Ok(r);
                }
            }
            Ok(RtosReport::not_detected(
                "auto",
                vec!["未检测到受支持的 RTOS 内核符号（FreeRTOS pxCurrentTCB/pxReadyTasksLists、RTX5 osRtxInfo、ThreadX _tx_thread_created_ptr、RT-Thread _object_container/rt_thread_init、Zephyr _kernel）".to_owned()],
            ))
        }
        RtosFilter::Freertos => FreeRtosProvider { ram_base, ram_size }.snapshot(elf, read_mem),
        RtosFilter::Rtx5 => Rtx5Provider { ram_base, ram_size }.snapshot(elf, read_mem),
        RtosFilter::ThreadX => ThreadXProvider { ram_base, ram_size }.snapshot(elf, read_mem),
        RtosFilter::RtThread => RtThreadProvider { ram_base, ram_size }.snapshot(elf, read_mem),
        RtosFilter::Zephyr => ZephyrProvider { ram_base, ram_size }.snapshot(elf, read_mem),
    }
}

/// Single RTOS task summary extracted from kernel lists and TCB memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtosTask {
    pub name: String,
    pub tcb_address: u32,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_state: Option<String>,
    pub priority: u32,
    /// Lowest address of the task stack (`pxStack` / `stack_mem` / `tx_thread_stack_start`).
    pub stack_base: u32,
    /// Exclusive upper address of the task stack region (for `[stack_base, stack_top)` checks).
    pub stack_top: u32,
    pub stack_size: Option<u32>,
    pub stack_pointer: u32,
    pub stack_free_bytes: Option<u32>,
    pub stack_high_watermark_method: Option<String>,
    pub is_current: bool,
    /// Raw kernel thread state value when available (omitted for FreeRTOS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_raw: Option<u32>,
    /// Honest explanation for stack watermark availability or limitations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_free_note: Option<String>,
    /// Current-SP-based stack usage estimate (NOT a historical high-watermark).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack_used_current_estimate_bytes: Option<u32>,
}

/// Kernel task list snapshot under one consistent caller-provided `stop_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtosReport {
    pub kernel: String,
    pub kernel_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtos_kind: Option<String>,
    pub detected: bool,
    pub tick_count: Option<u32>,
    pub task_count: usize,
    pub tasks: Vec<RtosTask>,
    pub warnings: Vec<String>,
}

impl RtosReport {
    pub fn not_detected(kernel: &str, warnings: Vec<String>) -> Self {
        Self {
            kernel: kernel.to_owned(),
            kernel_version: None,
            rtos_kind: None,
            detected: false,
            tick_count: None,
            task_count: 0,
            tasks: Vec::new(),
            warnings,
        }
    }
}

/// Pluggable RTOS provider abstraction.
pub trait RtosProvider {
    fn kernel_name(&self) -> &'static str;
    fn detect(&self, elf: &LoadedElf) -> bool;
    fn snapshot(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<RtosReport, ErrorInfo>;
}

/// FreeRTOS list/TCB provider.
#[derive(Debug, Clone, Copy)]
pub struct FreeRtosProvider {
    pub ram_base: u32,
    pub ram_size: u32,
}

impl Default for FreeRtosProvider {
    fn default() -> Self {
        Self {
            ram_base: DEFAULT_SRAM_BASE,
            ram_size: DEFAULT_SRAM_SIZE,
        }
    }
}

struct FreeRtosOffsets {
    tcb_size: u32,
    px_top_of_stack: u32,
    px_stack: u32,
    pc_task_name: u32,
    ux_priority: u32,
    px_end_of_stack: Option<u32>,
    list_size: u32,
    ux_num_items: u32,
    x_list_end: u32,
    item_px_next: u32,
    item_px_next_in_end: u32,
    item_pv_owner: u32,
}

impl FreeRtosProvider {
    fn offsets(&self, elf: &LoadedElf) -> Option<FreeRtosOffsets> {
        let tcb: DwarfStructLayout =
            elf.struct_layout(&["TCB_t", "tskTaskControlBlock", "struct tskTaskControlBlock"])?;
        let list: DwarfStructLayout = elf.struct_layout(&["List_t", "xLIST", "struct xLIST"])?;
        let item: DwarfStructLayout = elf.struct_layout(&[
            "ListItem_t",
            "xLIST_ITEM",
            "struct xLIST_ITEM",
            "MiniListItem_t",
            "xMINI_LIST_ITEM",
        ])?;

        let px_top_of_stack = tcb.member_offset("pxTopOfStack")?;
        let px_stack = tcb.member_offset("pxStack")?;
        let pc_task_name = tcb.member_offset("pcTaskName")?;
        let ux_priority = tcb.member_offset("uxPriority")?;
        let ux_num_items = list.member_offset("uxNumberOfItems")?;
        let x_list_end = list.member_offset("xListEnd")?;
        let item_px_next = item.member_offset("pxNext")?;
        let item_pv_owner = item.member_offset("pvOwner")?;
        let item_px_next_in_end = elf
            .struct_member_offset(&["List_t", "xLIST"], "xListEnd.pxNext")
            .unwrap_or(x_list_end + item_px_next);
        let mini_item_size = elf
            .struct_layout(&["MiniListItem_t", "xMINI_LIST_ITEM"])
            .map(|m| m.byte_size)
            .filter(|&s| s >= 12)
            .unwrap_or(12);
        let list_size = list.byte_size.max(x_list_end + mini_item_size);

        Some(FreeRtosOffsets {
            tcb_size: tcb.byte_size.max(64),
            px_top_of_stack,
            px_stack,
            pc_task_name,
            ux_priority,
            px_end_of_stack: tcb.member_offset("pxEndOfStack"),
            list_size,
            ux_num_items,
            x_list_end,
            item_px_next,
            item_px_next_in_end,
            item_pv_owner,
        })
    }

    fn in_sram(&self, addr: u32) -> bool {
        let end = u64::from(self.ram_base) + u64::from(self.ram_size);
        u64::from(addr) >= u64::from(self.ram_base) && u64::from(addr) < end
    }

    fn snapshot_with_ram(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        scan_sram_watermark: bool,
    ) -> Result<RtosReport, ErrorInfo> {
        if !self.detect(elf) {
            return Ok(RtosReport::not_detected(
                "freertos",
                vec![
                    "未检测到 FreeRTOS 符号（pxCurrentTCB / pxReadyTasksLists）或 TCB_t DWARF 定义"
                        .to_owned(),
                ],
            ));
        }
        let Some(off) = self.offsets(elf) else {
            return Ok(RtosReport::not_detected(
                "freertos",
                vec!["FreeRTOS 符号存在，但 DWARF 结构体字段偏移不完整".to_owned()],
            ));
        };
        let mut warnings = Vec::new();

        let current_tcb_addr = read_u32_at(elf, read_mem, "pxCurrentTCB", &mut warnings);
        let tick_count = read_u32_at_opt(elf, read_mem, &["xTickCount"], &mut warnings);

        // Build (list_head_address, list_state_label) worklist.
        let mut list_heads: Vec<(u32, &str)> = Vec::new();
        let mut seen_lists: HashSet<u32> = HashSet::new();

        if let Some(sym) = elf.find_symbol("pxReadyTasksLists") {
            let ready_base = sym.address;
            let bucket_count = if sym.size > 0 && off.list_size > 0 {
                (sym.size / u64::from(off.list_size))
                    .max(1)
                    .min(u64::from(MAX_READY_BUCKETS)) as u32
            } else {
                8u32.min(MAX_READY_BUCKETS)
            };
            for i in 0..bucket_count {
                let addr = ready_base.wrapping_add(i.wrapping_mul(off.list_size));
                if seen_lists.insert(addr) {
                    list_heads.push((addr, "ready"));
                }
            }
        }

        // Delayed task lists: prefer dereferencing pxDelayedTaskList / pxOverflowDelayedTaskList
        // (pointers to the currently active and overflow List_t arrays/structs).
        for ptr_sym in ["pxDelayedTaskList", "pxOverflowDelayedTaskList"] {
            if let Some(sym) = elf.find_symbol(ptr_sym) {
                match read_u32(read_mem, sym.address) {
                    Ok(ptr) if ptr != 0 => {
                        if seen_lists.insert(ptr) {
                            list_heads.push((ptr, "blocked"));
                        }
                    }
                    Ok(_) => {}
                    Err(err) => warnings.push(format!("读取 {ptr_sym} 指针失败：{}", err.message)),
                }
            }
        }
        // Fallback / supplement direct delayed list storage if pointers were absent or still missed.
        for list_sym in ["xDelayedTaskList1", "xDelayedTaskList2"] {
            if let Some(sym) = elf.find_symbol(list_sym) {
                if !seen_lists.contains(&sym.address) {
                    // Only add direct list symbol if pointer variables were not available,
                    // or if its uxNumberOfItems > 0 (checked during walk anyway, dedup by TCB protects duplicates).
                    if elf.find_symbol("pxDelayedTaskList").is_none()
                        && seen_lists.insert(sym.address)
                    {
                        list_heads.push((sym.address, "blocked"));
                    }
                }
            }
        }

        if let Some(sym) = elf.find_symbol("xSuspendedTaskList") {
            if seen_lists.insert(sym.address) {
                list_heads.push((sym.address, "suspended"));
            }
        }

        let mut tasks: Vec<RtosTask> = Vec::new();
        let mut seen_tcbs: HashSet<u32> = HashSet::new();

        for (list_addr, list_label) in list_heads {
            if !self.in_sram(list_addr) {
                warnings.push(format!(
                    "列表头 0x{list_addr:08X}（{list_label}）不在 SRAM 合法范围，跳过"
                ));
                continue;
            }
            let num_items = match read_u32(read_mem, list_addr.wrapping_add(off.ux_num_items)) {
                Ok(n) => n,
                Err(err) => {
                    warnings.push(format!(
                        "读取列表 0x{list_addr:08X} uxNumberOfItems 失败：{}",
                        err.message
                    ));
                    continue;
                }
            };
            if num_items > MAX_LIST_ITEMS {
                warnings.push(format!(
                    "列表 0x{list_addr:08X}（{list_label}）uxNumberOfItems={num_items} 超出合理上限 {MAX_LIST_ITEMS}，跳过该桶防链表损坏"
                ));
                continue;
            }
            if num_items == 0 {
                continue;
            }

            let sentinel_addr = list_addr.wrapping_add(off.x_list_end);
            let mut item_addr =
                match read_u32(read_mem, list_addr.wrapping_add(off.item_px_next_in_end)) {
                    Ok(p) => p,
                    Err(err) => {
                        warnings.push(format!(
                            "读取列表 0x{list_addr:08X} xListEnd.pxNext 失败：{}",
                            err.message
                        ));
                        continue;
                    }
                };

            let mut visited_items: HashSet<u32> = HashSet::new();
            let mut consecutive_bad = 0usize;
            let mut steps = 0usize;
            while item_addr != sentinel_addr {
                steps += 1;
                if steps > MAX_BUCKET_ITERATIONS {
                    warnings.push(format!(
                        "列表 0x{list_addr:08X}（{list_label}）遍历超过 {MAX_BUCKET_ITERATIONS} 个节点，疑似链表损坏或成环，已终止该桶遍历"
                    ));
                    break;
                }
                if !visited_items.insert(item_addr) {
                    warnings.push(format!(
                        "列表 0x{list_addr:08X}（{list_label}）链表成环：节点 0x{item_addr:08X} 重复访问（非哨兵回环），已终止该桶"
                    ));
                    break;
                }
                if item_addr & 3 != 0 || !self.in_sram(item_addr) {
                    consecutive_bad += 1;
                    warnings.push(format!(
                        "列表 0x{list_addr:08X}（{list_label}）出现非法 ListItem_t 地址 0x{item_addr:08X}，跳过该项"
                    ));
                    if consecutive_bad >= MAX_CONSECUTIVE_BAD_ITEMS {
                        warnings.push(format!(
                            "列表 0x{list_addr:08X} 连续非法节点达到 {MAX_CONSECUTIVE_BAD_ITEMS}，终止该桶遍历"
                        ));
                        break;
                    }
                    match read_u32(read_mem, item_addr.wrapping_add(off.item_px_next)) {
                        Ok(next) if next != item_addr => {
                            item_addr = next;
                            continue;
                        }
                        _ => break,
                    }
                }

                let pv_owner = match read_u32(read_mem, item_addr.wrapping_add(off.item_pv_owner)) {
                    Ok(p) => p,
                    Err(err) => {
                        warnings.push(format!(
                            "读取 ListItem_t 0x{item_addr:08X} pvOwner 失败：{}",
                            err.message
                        ));
                        consecutive_bad += 1;
                        if consecutive_bad >= MAX_CONSECUTIVE_BAD_ITEMS {
                            break;
                        }
                        match read_u32(read_mem, item_addr.wrapping_add(off.item_px_next)) {
                            Ok(next) => {
                                item_addr = next;
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                };

                if pv_owner == 0 || pv_owner & 3 != 0 || !self.in_sram(pv_owner) {
                    consecutive_bad += 1;
                    warnings.push(format!(
                        "ListItem_t 0x{item_addr:08X} 的 pvOwner=0x{pv_owner:08X} 未对齐或不在 SRAM 0x{:08X}..0x{:08X} 内，跳过该项",
                        self.ram_base,
                        self.ram_base + self.ram_size
                    ));
                    if consecutive_bad >= MAX_CONSECUTIVE_BAD_ITEMS {
                        warnings.push(format!(
                            "列表 0x{list_addr:08X} 连续异常 pvOwner 超阈值，跳出该桶"
                        ));
                        break;
                    }
                } else {
                    consecutive_bad = 0;
                    if seen_tcbs.insert(pv_owner) {
                        match self.read_tcb(
                            read_mem,
                            pv_owner,
                            list_label,
                            current_tcb_addr,
                            &off,
                            scan_sram_watermark,
                        ) {
                            Ok(task) => tasks.push(task),
                            Err(err) => warnings
                                .push(format!("解析 TCB 0x{pv_owner:08X} 失败：{}", err.message)),
                        }
                    }
                }

                item_addr = match read_u32(read_mem, item_addr.wrapping_add(off.item_px_next)) {
                    Ok(next) => next,
                    Err(err) => {
                        warnings.push(format!(
                            "读取 ListItem_t 0x{item_addr:08X} pxNext 失败：{}",
                            err.message
                        ));
                        break;
                    }
                };
            }
        }

        // Cross-check: if pxCurrentTCB points to a valid TCB that was not in any list,
        // add it with state "running" and warning rather than silently dropping current task.
        if let Some(cur) = current_tcb_addr {
            if cur != 0 && self.in_sram(cur) && seen_tcbs.insert(cur) {
                if let Ok(task) = self.read_tcb(
                    read_mem,
                    cur,
                    "ready",
                    current_tcb_addr,
                    &off,
                    scan_sram_watermark,
                ) {
                    warnings.push(format!(
                        "pxCurrentTCB 指向的 TCB 0x{cur:08X}（{}）未出现在状态链表中，已按 running 补入",
                        task.name
                    ));
                    tasks.push(task);
                }
            }
        }

        // Stable ordering: running first, then descending priority, then name.
        tasks.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.tcb_address.cmp(&b.tcb_address))
        });

        let task_count = tasks.len();
        Ok(RtosReport {
            kernel: "freertos".to_owned(),
            // FreeRTOS kernel does not export a runtime version string symbol; do not fabricate.
            kernel_version: None,
            rtos_kind: Some("freertos".to_owned()),
            detected: true,
            tick_count,
            task_count,
            tasks,
            warnings,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn read_tcb(
        &self,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        tcb_addr: u32,
        list_label: &str,
        current_tcb_addr: Option<u32>,
        off: &FreeRtosOffsets,
        scan_sram_watermark: bool,
    ) -> Result<RtosTask, ErrorInfo> {
        let read_len = off
            .tcb_size
            .max(off.px_top_of_stack + 4)
            .max(off.px_stack + 4)
            .max(off.pc_task_name + 16)
            .max(off.ux_priority + 4)
            .max(off.px_end_of_stack.unwrap_or(0) + 4)
            .min(2048);
        let tcb_bytes = read_mem(tcb_addr, read_len)?;
        if tcb_bytes.len() < read_len as usize {
            return Err(ErrorInfo::new(
                ep_core::codes::MEMORY_OUT_OF_RANGE,
                ep_core::ErrorCategory::Target,
                format!(
                    "TCB 0x{tcb_addr:08X} 读取字节数不足（{} < {read_len}）",
                    tcb_bytes.len()
                ),
            ));
        }
        let u32_at = |field_off: u32| -> u32 {
            let i = field_off as usize;
            u32::from_le_bytes([
                tcb_bytes[i],
                tcb_bytes[i + 1],
                tcb_bytes[i + 2],
                tcb_bytes[i + 3],
            ])
        };
        let stack_pointer = u32_at(off.px_top_of_stack);
        let stack_base = u32_at(off.px_stack);
        let priority = u32_at(off.ux_priority);
        let name = read_name_bytes(&tcb_bytes, off.pc_task_name as usize);

        let end_of_stack = off.px_end_of_stack.map(u32_at).filter(|&v| v != 0);
        let mut warnings_for_stack = false;
        let (stack_size, stack_top, free_bytes, method): (
            Option<u32>,
            u32,
            Option<u32>,
            Option<String>,
        ) = if let Some(end_addr) = end_of_stack.filter(|&e| e >= stack_base) {
            // pxEndOfStack points at the highest valid 4-byte StackType_t word (`pxStack[depth-1]`),
            // so exclusive upper bound is `pxEndOfStack + 4` and exact byte size is `+ 4`.
            let size = end_addr.wrapping_sub(stack_base).saturating_add(4);
            let top = stack_base.saturating_add(size);
            let (free, m) = self.measure_watermark(
                read_mem,
                stack_base,
                Some(size),
                scan_sram_watermark,
                &mut warnings_for_stack,
            );
            (Some(size), top, free, Some(m))
        } else {
            // No pxEndOfStack: stack exact upper bound unknown; scan A5 fill from stack_base
            // to estimate free bytes and bound stack_top for SP range matching.
            let mut dummy_warn = false;
            let (free, m) = self.measure_watermark(
                read_mem,
                stack_base,
                None,
                scan_sram_watermark,
                &mut dummy_warn,
            );
            let span = free
                .unwrap_or(0)
                .max(stack_pointer.saturating_sub(stack_base));
            let top = stack_base
                .saturating_add(span.max(256))
                .min(self.ram_base.saturating_add(self.ram_size));
            let _ = warnings_for_stack;
            (None, top, free, Some(m))
        };
        let _ = warnings_for_stack;

        let is_current = current_tcb_addr.is_some_and(|cur| cur == tcb_addr);
        let state = if is_current {
            "running".to_owned()
        } else {
            list_label.to_owned()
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
            stack_free_bytes: free_bytes,
            stack_high_watermark_method: method,
            is_current,
            state_raw: None,
            stack_free_note: None,
            stack_used_current_estimate_bytes: None,
        })
    }

    fn measure_watermark(
        &self,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
        stack_base: u32,
        stack_size: Option<u32>,
        scan_sram_watermark: bool,
        warned: &mut bool,
    ) -> (Option<u32>, String) {
        if stack_base & 3 != 0 || !self.in_sram(stack_base) {
            *warned = true;
            return (None, "a5_fill_scan_invalid_base".to_owned());
        }
        let words = match stack_size {
            Some(size) => (size / 4).min(MAX_WATERMARK_WORDS),
            None => {
                if !scan_sram_watermark {
                    return (None, "a5_fill_scan_skipped_unknown_top".to_owned());
                }
                let remaining = (self.ram_base + self.ram_size).saturating_sub(stack_base) / 4;
                remaining.min(MAX_WATERMARK_WORDS)
            }
        };
        if words == 0 {
            return (Some(0), "a5_fill_scan".to_owned());
        }
        let byte_len = words.saturating_mul(4);
        let bytes = match read_mem(stack_base, byte_len) {
            Ok(b) if b.len() >= byte_len as usize => b,
            _ => {
                // Retry in 256-byte chunks to tolerate narrow bus windows; abort on failure.
                let mut collected = Vec::with_capacity(byte_len as usize);
                for chunk in 0..words.div_ceil(64) {
                    let addr = stack_base + chunk * 256;
                    let want = (byte_len - chunk * 256).min(256);
                    match read_mem(addr, want) {
                        Ok(b) if b.len() >= want as usize => {
                            collected.extend_from_slice(&b[..want as usize])
                        }
                        _ => return (None, "a5_fill_scan_read_failed".to_owned()),
                    }
                }
                collected
            }
        };
        let mut free_words: u32 = 0;
        for w in bytes.chunks_exact(4) {
            let val = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
            if val == STACK_FILL_WORD {
                free_words += 1;
            } else {
                break;
            }
        }
        let method = if free_words == 0 {
            "a5_fill_scan_bottom_written"
        } else {
            "a5_fill_scan"
        };
        (Some(free_words.saturating_mul(4)), method.to_owned())
    }
}

impl RtosProvider for FreeRtosProvider {
    fn kernel_name(&self) -> &'static str {
        "freertos"
    }

    fn detect(&self, elf: &LoadedElf) -> bool {
        elf.find_symbol("pxCurrentTCB").is_some()
            && elf.find_symbol("pxReadyTasksLists").is_some()
            && elf
                .struct_layout(&["TCB_t", "tskTaskControlBlock", "struct tskTaskControlBlock"])
                .is_some()
    }

    fn snapshot(
        &self,
        elf: &LoadedElf,
        read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    ) -> Result<RtosReport, ErrorInfo> {
        self.snapshot_with_ram(elf, read_mem, true)
    }
}

fn read_name_bytes(buf: &[u8], offset: usize) -> String {
    if offset >= buf.len() {
        return String::new();
    }
    let mut out = String::new();
    for &b in buf[offset..].iter().take(16) {
        if b == 0 {
            break;
        }
        if b.is_ascii_graphic() || b == b' ' {
            out.push(char::from(b));
        }
    }
    out
}

pub(crate) fn read_c_string_ptr(
    read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    addr: u32,
    max_len: u32,
) -> Result<String, ErrorInfo> {
    let bytes = read_mem(addr, max_len)?;
    let mut out = String::new();
    for b in bytes.into_iter().take(max_len as usize) {
        if b == 0 {
            break;
        }
        if b.is_ascii_graphic() || b == b' ' || b == b'_' || b == b'-' || b == b'.' {
            out.push(char::from(b));
        }
    }
    Ok(out)
}

pub(crate) fn read_u32(
    read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    addr: u32,
) -> Result<u32, ErrorInfo> {
    let b = read_mem(addr, 4)?;
    if b.len() < 4 {
        return Err(ErrorInfo::new(
            ep_core::codes::MEMORY_OUT_OF_RANGE,
            ep_core::ErrorCategory::Target,
            format!("读取 0x{addr:08X} 返回 {} 字节（期望 4）", b.len()),
        ));
    }
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u32_at(
    elf: &LoadedElf,
    read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    symbol: &str,
    warnings: &mut Vec<String>,
) -> Option<u32> {
    let sym = elf.find_symbol(symbol)?;
    match read_u32(read_mem, sym.address) {
        Ok(v) => Some(v),
        Err(err) => {
            warnings.push(format!("读取符号 {symbol} 失败：{}", err.message));
            None
        }
    }
}

fn read_u32_at_opt(
    elf: &LoadedElf,
    read_mem: &mut dyn FnMut(u32, u32) -> Result<Vec<u8>, ErrorInfo>,
    symbols: &[&str],
    warnings: &mut Vec<String>,
) -> Option<u32> {
    for &sym in symbols {
        if let Some(v) = read_u32_at(elf, read_mem, sym, warnings) {
            return Some(v);
        }
    }
    None
}

/// Fault-to-task attribution info embedded in `diagnose.diagnosis.rtos`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtosFaultTask {
    pub name: String,
    pub tcb_address: u32,
    pub stack_base: u32,
    pub stack_top: u32,
    pub stack_size: Option<u32>,
    pub stack_free_bytes: Option<u32>,
    pub stack_pointer: u32,
    pub priority: u32,
}

impl From<&RtosTask> for RtosFaultTask {
    fn from(t: &RtosTask) -> Self {
        Self {
            name: t.name.clone(),
            tcb_address: t.tcb_address,
            stack_base: t.stack_base,
            stack_top: t.stack_top,
            stack_size: t.stack_size,
            stack_free_bytes: t.stack_free_bytes,
            stack_pointer: t.stack_pointer,
            priority: t.priority,
        }
    }
}

/// Result of correlating an active fault context with FreeRTOS tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtosFaultCorrelation {
    pub kernel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtos_kind: Option<String>,
    pub detected: bool,
    pub current_task_name: Option<String>,
    pub fault_task: Option<RtosFaultTask>,
    pub match_method: String,
    pub confidence: String,
    pub warnings: Vec<String>,
    /// True when fault_task stack free bytes is below low-watermark safety threshold.
    #[serde(default)]
    pub low_stack_warning: bool,
}

impl RtosFaultCorrelation {
    pub fn not_detected(warnings: Vec<String>) -> Self {
        Self {
            kernel: "freertos".to_owned(),
            rtos_kind: None,
            detected: false,
            current_task_name: None,
            fault_task: None,
            match_method: "not_matched".to_owned(),
            confidence: "low".to_owned(),
            warnings,
            low_stack_warning: false,
        }
    }

    /// Confidence enum convenience for hypothesis construction.
    pub fn confidence_level(&self) -> Confidence {
        match self.confidence.as_str() {
            "high" => Confidence::High,
            "medium" => Confidence::Medium,
            _ => Confidence::Low,
        }
    }
}

/// Match an active HardFault/UsageFault context against an RTOS task snapshot.
///
/// Matching priority:
/// 1. `exc_return` bit2=1 (thread used PSP) and exception frame base / PSP inside
///    `[stack_base, stack_top)` -> `psp_in_task_stack` (high confidence).
/// 2. Exception frame base or PSP inside a task stack with MSP/no EXC_RETURN ->
///    `exception_frame_sp_in_task_stack` (medium confidence).
/// 3. `pxCurrentTCB` current task fallback -> `current_tcb_fallback` (low confidence).
pub fn correlate_fault_task(
    report: &RtosReport,
    frame: Option<&ExceptionFrameInfo>,
) -> RtosFaultCorrelation {
    let mut warnings = report.warnings.clone();
    let current_task = report
        .tasks
        .iter()
        .find(|t| t.is_current)
        .or_else(|| report.tasks.iter().find(|t| t.state == "running"));
    let current_task_name = current_task.map(|t| t.name.clone());

    if !report.detected {
        let mut nd = RtosFaultCorrelation::not_detected(warnings);
        nd.kernel = report.kernel.clone();
        nd.rtos_kind = report
            .rtos_kind
            .clone()
            .or_else(|| Some(report.kernel.clone()));
        return nd;
    }

    let frame_base = frame.map(|f| f.base_address);
    let psp = frame.map(|f| f.psp).filter(|&p| p != 0);
    let uses_psp = frame
        .and_then(|f| f.exc_return)
        .is_some_and(|lr| crate::fault::is_exc_return(lr) && ((lr >> 2) & 1) != 0)
        || frame.is_some_and(|f| f.frame_source == "psp_handler_scan");

    let in_stack = |t: &RtosTask, addr: u32| -> bool {
        let top = t
            .stack_top
            .max(t.stack_base.saturating_add(t.stack_size.unwrap_or(0)));
        addr >= t.stack_base && addr < top
    };

    if uses_psp {
        for cand in [frame_base, psp].into_iter().flatten() {
            if let Some(t) = report.tasks.iter().find(|t| in_stack(t, cand)) {
                return finalize_correlation(
                    report,
                    current_task_name,
                    t,
                    "psp_in_task_stack",
                    "high",
                    warnings,
                );
            }
        }
    }

    // MSP path (or PSP not matched): also consider PSP / base_address overlap in task stack.
    for cand in [frame_base, psp].into_iter().flatten() {
        if let Some(t) = report.tasks.iter().find(|t| in_stack(t, cand)) {
            if !uses_psp || Some(cand) != frame_base || frame.and_then(|f| f.exc_return).is_some() {
                warnings.push(if uses_psp {
                    "EXC_RETURN 指示 PSP 模式，但异常帧基址未命中任务栈，使用备用栈地址线索匹配"
                        .to_owned()
                } else {
                    "EXC_RETURN 使用 MSP（中断/Handler 上下文），异常栈帧基址落在任务栈区间"
                        .to_owned()
                });
            }
            return finalize_correlation(
                report,
                current_task_name,
                t,
                "exception_frame_sp_in_task_stack",
                "medium",
                warnings,
            );
        }
    }

    if let Some(cur) = current_task {
        warnings.push(
            "仅表示当前调度器 TCB，不确认是异常发生时的任务栈（已回退到当前 TCB 指针）".to_owned(),
        );
        return finalize_correlation(
            report,
            current_task_name,
            cur,
            "current_tcb_fallback",
            "low",
            warnings,
        );
    }

    warnings.push("未能将异常栈帧 PSP/SP 或当前 TCB 匹配到任何 RTOS 任务".to_owned());
    RtosFaultCorrelation {
        kernel: report.kernel.clone(),
        rtos_kind: report
            .rtos_kind
            .clone()
            .or_else(|| Some(report.kernel.clone())),
        detected: true,
        current_task_name,
        fault_task: None,
        match_method: "not_matched".to_owned(),
        confidence: "low".to_owned(),
        warnings,
        low_stack_warning: false,
    }
}

fn finalize_correlation(
    report: &RtosReport,
    current_task_name: Option<String>,
    task: &RtosTask,
    method: &str,
    confidence: &str,
    mut warnings: Vec<String>,
) -> RtosFaultCorrelation {
    let mut low_stack = false;
    if let Some(free) = task.stack_free_bytes {
        let below_abs = free < 128;
        let below_pct = task
            .stack_size
            .is_some_and(|sz| sz >= 256 && free.saturating_mul(10) < sz);
        if below_abs || below_pct {
            low_stack = true;
            warnings.push(format!(
                "任务 {} 栈余量不足：stack_free_bytes={} 字节（阈值 <128B 或 <10% 栈总大小）",
                task.name, free
            ));
        }
    }
    RtosFaultCorrelation {
        kernel: report.kernel.clone(),
        rtos_kind: report
            .rtos_kind
            .clone()
            .or_else(|| Some(report.kernel.clone())),
        detected: true,
        current_task_name,
        fault_task: Some(RtosFaultTask::from(task)),
        match_method: method.to_owned(),
        confidence: confidence.to_owned(),
        warnings,
        low_stack_warning: low_stack,
    }
}
