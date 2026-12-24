use std::path::Path;

use ep_core::ExceptionFrame;
use ep_target::{
    correlate_fault_task, load_elf_file, ExceptionFrameInfo, FreeRtosProvider, RtosProvider,
};

const SRAM_BASE: u32 = 0x2000_0000;
const SRAM_SIZE: usize = 64 * 1024;

struct SramImage {
    base: u32,
    bytes: Vec<u8>,
}

impl SramImage {
    fn new() -> Self {
        Self {
            base: SRAM_BASE,
            bytes: vec![0u8; SRAM_SIZE],
        }
    }

    fn write_u32(&mut self, addr: u32, val: u32) {
        let off = (addr - self.base) as usize;
        self.bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn write_bytes(&mut self, addr: u32, data: &[u8]) {
        let off = (addr - self.base) as usize;
        self.bytes[off..off + data.len()].copy_from_slice(data);
    }

    fn fill_a5(&mut self, addr: u32, len: u32) {
        let off = (addr - self.base) as usize;
        self.bytes[off..off + len as usize].fill(0xA5);
    }

    fn read(&self, addr: u32, len: u32) -> Result<Vec<u8>, ep_core::ErrorInfo> {
        if addr < self.base
            || (addr as usize + len as usize) > (self.base as usize + self.bytes.len())
        {
            return Err(ep_core::ErrorInfo::memory_out_of_range(
                addr,
                len as usize,
                "SRAM 越界",
            ));
        }
        let off = (addr - self.base) as usize;
        Ok(self.bytes[off..off + len as usize].to_vec())
    }
}

struct TcbSpec<'a> {
    name: &'a str,
    tcb: u32,
    item: u32,
    stack_base: u32,
    stack_words: u32,
    priority: u32,
    free_words: u32,
}

#[allow(clippy::too_many_arguments)]
fn build_list(
    mem: &mut SramImage,
    list_addr: u32,
    list_size: u32,
    x_list_end: u32,
    px_next_off: u32,
    px_prev_off: u32,
    item_value_off: u32,
    _pv_owner_off: u32,
    px_container_off: u32,
    items: &[u32],
) {
    let sentinel = list_addr + x_list_end;
    mem.write_u32(list_addr, items.len() as u32); // uxNumberOfItems offset 0 in List_t
    mem.write_u32(
        sentinel + px_prev_off,
        if items.is_empty() {
            sentinel
        } else {
            *items.last().unwrap()
        },
    );
    mem.write_u32(
        sentinel + px_next_off,
        if items.is_empty() { sentinel } else { items[0] },
    );
    mem.write_u32(sentinel + item_value_off, u32::MAX);
    for (idx, &it) in items.iter().enumerate() {
        let next = items.get(idx + 1).copied().unwrap_or(sentinel);
        let prev = if idx == 0 { sentinel } else { items[idx - 1] };
        mem.write_u32(it + item_value_off, (idx as u32) + 1);
        mem.write_u32(it + px_next_off, next);
        mem.write_u32(it + px_prev_off, prev);
        mem.write_u32(it + px_container_off, list_addr);
    }
    let _ = list_size;
}

#[test]
fn freertos_offsets_are_dynamic_and_parse_three_states() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rtos_fixture.axf");
    let elf = load_elf_file(&fixture).expect("load rtos_fixture.axf");
    let provider = FreeRtosProvider::default();
    assert!(provider.detect(&elf));

    let tcb_layout = elf
        .struct_layout(&["TCB_t", "tskTaskControlBlock"])
        .expect("TCB layout");
    assert!(tcb_layout.member_offset("pxTopOfStack").is_some());
    assert!(tcb_layout.member_offset("pxStack").is_some());
    assert!(
        tcb_layout.member_offset("pxEndOfStack").is_some(),
        "configRECORD_STACK_HIGH_ADDRESS=1"
    );
    assert!(tcb_layout.member_offset("pcTaskName").is_some());
    assert!(tcb_layout.member_offset("uxPriority").is_some());
    assert!(tcb_layout.member_offset("xStateListItem").is_some());

    let list_layout = elf
        .struct_layout(&["List_t", "xLIST"])
        .expect("List_t layout");
    let item_layout = elf
        .struct_layout(&["ListItem_t", "xLIST_ITEM"])
        .expect("ListItem_t layout");
    let list_size = list_layout.byte_size;
    let x_list_end = list_layout.member_offset("xListEnd").unwrap();
    let item_px_next = item_layout.member_offset("pxNext").unwrap();
    let item_px_prev = item_layout.member_offset("pxPrevious").unwrap();
    let item_val = item_layout.member_offset("xItemValue").unwrap();
    let pv_owner = item_layout.member_offset("pvOwner").unwrap();
    let px_container = item_layout
        .member_offset("pvContainer")
        .or_else(|| item_layout.member_offset("pxContainer"))
        .unwrap();

    let ready_base = elf.find_symbol("pxReadyTasksLists").unwrap().address;
    let cur_tcb_sym = elf.find_symbol("pxCurrentTCB").unwrap().address;
    let delayed_ptr_sym = elf.find_symbol("pxDelayedTaskList").unwrap().address;
    let delayed1 = elf.find_symbol("xDelayedTaskList1").unwrap().address;
    let suspended = elf.find_symbol("xSuspendedTaskList").unwrap().address;

    let mut mem = SramImage::new();
    let specs = [
        // SensorTask in Ready priority 2
        TcbSpec {
            name: "SensorTask",
            tcb: 0x2000_2000,
            item: 0x2000_2100,
            stack_base: 0x2000_3000,
            stack_words: 256,
            priority: 2,
            free_words: 180,
        },
        // FaultTask current running (ready priority 1 list contains current TCB!)
        TcbSpec {
            name: "FaultTask",
            tcb: 0x2000_2200,
            item: 0x2000_2300,
            stack_base: 0x2000_4000,
            stack_words: 256,
            priority: 1,
            free_words: 20, // 80 bytes < 128 -> low stack
        },
        // WorkerTask blocked on delayed list 1
        TcbSpec {
            name: "WorkerTask",
            tcb: 0x2000_2400,
            item: 0x2000_2500,
            stack_base: 0x2000_5000,
            stack_words: 512,
            priority: 3,
            free_words: 250,
        },
        // IdleTask suspended (simulated)
        TcbSpec {
            name: "IDLE",
            tcb: 0x2000_2600,
            item: 0x2000_2700,
            stack_base: 0x2000_6000,
            stack_words: 128,
            priority: 0,
            free_words: 100,
        },
    ];

    for s in &specs {
        let total_bytes = s.stack_words * 4;
        let used_bytes = total_bytes.saturating_sub(s.free_words * 4);
        mem.fill_a5(s.stack_base, s.free_words * 4);
        // Non-A5 bytes above the A5 watermark region represent touched stack history.
        if used_bytes > 0 {
            let off = (s.stack_base - SRAM_BASE + s.free_words * 4) as usize;
            mem.bytes[off..off + used_bytes as usize].fill(0x55);
        }
        mem.write_bytes(s.tcb, &[0u8; 200]);
        let used_top = s.stack_base + (s.stack_words - 1) * 4;
        // Simulate SP descending from top as task runs:
        let sp = used_top.saturating_sub((s.stack_words - s.free_words).saturating_sub(2) * 4);
        mem.write_u32(
            s.tcb + tcb_layout.member_offset("pxTopOfStack").unwrap(),
            sp,
        );
        mem.write_u32(
            s.tcb + tcb_layout.member_offset("pxStack").unwrap(),
            s.stack_base,
        );
        mem.write_u32(
            s.tcb + tcb_layout.member_offset("uxPriority").unwrap(),
            s.priority,
        );
        mem.write_u32(
            s.tcb + tcb_layout.member_offset("pxEndOfStack").unwrap(),
            used_top,
        );
        mem.write_bytes(
            s.tcb + tcb_layout.member_offset("pcTaskName").unwrap(),
            s.name.as_bytes(),
        );
        // Also write pvOwner on its ListItem_t
        mem.write_u32(s.item + pv_owner, s.tcb);
    }

    build_list(
        &mut mem,
        ready_base + 2 * list_size,
        list_size,
        x_list_end,
        item_px_next,
        item_px_prev,
        item_val,
        pv_owner,
        px_container,
        &[specs[0].item],
    );
    build_list(
        &mut mem,
        ready_base + list_size,
        list_size,
        x_list_end,
        item_px_next,
        item_px_prev,
        item_val,
        pv_owner,
        px_container,
        &[specs[1].item],
    );
    build_list(
        &mut mem,
        delayed1,
        list_size,
        x_list_end,
        item_px_next,
        item_px_prev,
        item_val,
        pv_owner,
        px_container,
        &[specs[2].item],
    );
    build_list(
        &mut mem,
        suspended,
        list_size,
        x_list_end,
        item_px_next,
        item_px_prev,
        item_val,
        pv_owner,
        px_container,
        &[specs[3].item],
    );
    mem.write_u32(delayed_ptr_sym, delayed1);
    mem.write_u32(cur_tcb_sym, specs[1].tcb);

    let report = provider
        .snapshot(&elf, &mut |a, l| mem.read(a, l))
        .expect("snapshot");
    assert!(report.detected);
    assert_eq!(
        report.task_count, 4,
        "warnings={:?} tasks={:?}",
        report.warnings, report.tasks
    );
    let by_name = |n: &str| {
        report
            .tasks
            .iter()
            .find(|t| t.name == n)
            .unwrap_or_else(|| panic!("missing {n}: {:?}", report.tasks))
    };

    let sensor = by_name("SensorTask");
    assert_eq!(sensor.state, "ready");
    assert!(!sensor.is_current);
    assert_eq!(sensor.priority, 2);
    assert_eq!(sensor.stack_size, Some(1024));
    assert_eq!(sensor.stack_free_bytes, Some(180 * 4));

    let fault = by_name("FaultTask");
    assert_eq!(fault.state, "running");
    assert!(fault.is_current);
    assert_eq!(fault.stack_free_bytes, Some(20 * 4));

    let worker = by_name("WorkerTask");
    assert_eq!(worker.state, "blocked");
    assert_eq!(worker.stack_size, Some(2048));

    let idle = by_name("IDLE");
    assert_eq!(idle.state, "suspended");

    // Fault correlation: simulate HardFault on PSP inside FaultTask stack (32-byte frame base)
    let fault_frame_base = 0x2000_4000 + 600;
    let exc = ExceptionFrameInfo {
        base_address: fault_frame_base,
        msp: 0x2000_F000,
        psp: fault_frame_base,
        exc_return: Some(0xFFFF_FFFD),
        frame_type: "basic".to_owned(),
        frame_source: "psp_exc_return".to_owned(),
        sp_in_ram: true,
        sp_aligned: true,
        basic_offset: 0,
        raw_words: vec![0; 8],
        frame: ExceptionFrame {
            r0: 0,
            r1: 0,
            r2: 0,
            r3: 0,
            r12: 0,
            lr: 0,
            pc: 0x08000750,
            xpsr: 0x0100_0000,
        },
        warnings: vec![],
    };
    let corr = correlate_fault_task(&report, Some(&exc));
    assert_eq!(corr.match_method, "psp_in_task_stack");
    assert_eq!(corr.confidence, "high");
    assert_eq!(
        corr.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    assert!(
        corr.low_stack_warning,
        "80 bytes free should trigger low stack warning"
    );

    // Non-RTOS ELF
    let m3 =
        load_elf_file(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/m3_fixture.axf"))
            .expect("load m3");
    assert!(!provider.detect(&m3));
    let non_rtos = provider.snapshot(&m3, &mut |a, l| mem.read(a, l)).unwrap();
    assert!(!non_rtos.detected);
    assert_eq!(non_rtos.task_count, 0);
    assert!(non_rtos.tasks.is_empty());
}

#[test]
fn freertos_cyclic_list_terminates_with_warning() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rtos_fixture.axf");
    let elf = load_elf_file(&fixture).expect("load rtos_fixture.axf");
    let provider = FreeRtosProvider::default();
    let tcb_layout = elf
        .struct_layout(&["TCB_t", "tskTaskControlBlock"])
        .unwrap();
    let list_layout = elf.struct_layout(&["List_t", "xLIST"]).unwrap();
    let item_layout = elf.struct_layout(&["ListItem_t", "xLIST_ITEM"]).unwrap();
    let x_list_end = list_layout.member_offset("xListEnd").unwrap();
    let px_next = item_layout.member_offset("pxNext").unwrap();
    let pv_owner = item_layout.member_offset("pvOwner").unwrap();

    let ready_base = elf.find_symbol("pxReadyTasksLists").unwrap().address;
    let bucket0 = ready_base; // priority 0 list
    let item_a = 0x2000_8000u32;
    let item_b = 0x2000_8100u32;
    let tcb_a = 0x2000_8200u32;
    let tcb_b = 0x2000_8300u32;
    let stack_a = 0x2000_9000u32;
    let stack_b = 0x2000_A000u32;

    let mut mem = SramImage::new();
    // Items point to each other in a non-sentinel cycle -> never reaches xListEnd!
    mem.write_u32(bucket0, 2);
    mem.write_u32(bucket0 + x_list_end + px_next, item_a);
    mem.write_u32(item_a + px_next, item_b);
    mem.write_u32(item_a + pv_owner, tcb_a);
    mem.write_u32(item_b + px_next, item_a);
    mem.write_u32(item_b + pv_owner, tcb_b);

    for (tcb, st, nm) in [(tcb_a, stack_a, "TaskA"), (tcb_b, stack_b, "TaskB")] {
        mem.fill_a5(st, 1024);
        mem.write_bytes(tcb, &[0u8; 200]);
        mem.write_u32(
            tcb + tcb_layout.member_offset("pxTopOfStack").unwrap(),
            st + 900,
        );
        mem.write_u32(tcb + tcb_layout.member_offset("pxStack").unwrap(), st);
        mem.write_u32(
            tcb + tcb_layout.member_offset("pxEndOfStack").unwrap(),
            st + 1020,
        );
        mem.write_u32(tcb + tcb_layout.member_offset("uxPriority").unwrap(), 0);
        mem.write_bytes(
            tcb + tcb_layout.member_offset("pcTaskName").unwrap(),
            nm.as_bytes(),
        );
    }

    let report = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    assert_eq!(
        report.task_count, 2,
        "two distinct TCBs before cycle repeats"
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("成环")),
        "warnings={:?}",
        report.warnings
    );

    // Also insane uxNumberOfItems aborts bucket cleanly
    mem.write_u32(bucket0, 9999);
    let report2 = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    assert!(report2
        .warnings
        .iter()
        .any(|w| w.contains("uxNumberOfItems=9999")));
}

#[test]
fn rtos_fixture_vector_table_points_to_free_rtos_port_handlers() {
    use object::{Object, ObjectSymbol};

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let axf_path = fixtures.join("rtos_fixture.axf");
    let bin_path = fixtures.join("rtos_fixture.bin");
    let elf = load_elf_file(&axf_path).expect("load rtos_fixture.axf");
    let bin = std::fs::read(&bin_path).expect("read rtos_fixture.bin");
    assert!(bin.len() >= 16 * 4, "bin too small for vector table");

    // 1) Symbol lookup (Thumb mask !1) for port handlers & HardFault handler
    let symbol_addr = |name: &str| -> u32 {
        elf.find_symbol(name)
            .unwrap_or_else(|| panic!("missing ELF symbol {name}"))
            .address
            & !1
    };
    let svc_addr = symbol_addr("SVC_Handler");
    let pend_sv_addr = symbol_addr("PendSV_Handler");
    let sys_tick_addr = symbol_addr("SysTick_Handler");
    let hard_fault_addr = symbol_addr("HardFault_Handler");

    // Ensure .symtab has no leftover local `Lc` duplicate symbols for SVC/PendSV/SysTick
    // (the regression bug where local startup.s labels shadowed FreeRTOS port handlers).
    let raw = std::fs::read(&axf_path).unwrap();
    let obj = object::File::parse(&*raw).expect("parse raw ELF with object");
    for name in ["SVC_Handler", "PendSV_Handler", "SysTick_Handler"] {
        let matching: Vec<_> = obj
            .symbols()
            .filter(|s| s.name().unwrap_or("") == name)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "expected unique symbol `{name}` (strong port handler, no local stub), found {matching:?}"
        );
        assert!(matching[0].is_global(), "`{name}` must be global (Gb)");
    }

    // 2) Vector slots in Flash bin at 0x08000000 must equal the resolved symbol addresses (& !1).
    let slot_u32 = |index: usize| -> u32 {
        let off = index * 4;
        u32::from_le_bytes([bin[off], bin[off + 1], bin[off + 2], bin[off + 3]]) & !1
    };
    assert_eq!(slot_u32(11), svc_addr, "vector[11] SVC_Handler mismatch");
    assert_eq!(
        slot_u32(14),
        pend_sv_addr,
        "vector[14] PendSV_Handler mismatch"
    );
    assert_eq!(
        slot_u32(15),
        sys_tick_addr,
        "vector[15] SysTick_Handler mismatch"
    );
    assert_eq!(
        slot_u32(3),
        hard_fault_addr,
        "vector[3] HardFault_Handler mismatch"
    );

    // 4) External IRQ vectors: GD32F30X_HD max IRQn = 59 -> vector table is 16 + 60 = 76 words (304 bytes).
    // USART0_IRQn = 37 -> vector index 53 (byte offset 53*4 = 212 = 0xD4) must point to main.c's ISR.
    let usart0_addr = symbol_addr("USART0_IRQHandler");
    assert_eq!(
        slot_u32(16 + 37),
        usart0_addr,
        "vector[53] (USART0_IRQn=37) mismatch at byte offset 0xD4"
    );
    // Reset_Handler slot [1] must still sit at 0x04 and match ELF symbol (not shifted by table size).
    assert_eq!(
        slot_u32(1),
        symbol_addr("Reset_Handler"),
        "vector[1] Reset_Handler mismatch"
    );
    // Initial MSP slot [0] is 0x20010000 (top of 64 KiB SRAM).
    assert_eq!(
        u32::from_le_bytes([bin[0], bin[1], bin[2], bin[3]]),
        0x2001_0000
    );
    // g_vectors symbol size or span covers full 76-entry table before Reset_Handler code.
    if let Some(gv) = elf.find_symbol("g_vectors") {
        assert_eq!(
            gv.address, 0x0800_0000,
            "g_vectors must start at Flash base 0x08000000"
        );
    }

    // 3) RTOS & task symbols still present
    for required in ["pxCurrentTCB", "pxReadyTasksLists", "g_sensor_count"] {
        assert!(
            elf.find_symbol(required).is_some(),
            "missing symbol {required}"
        );
    }
}
