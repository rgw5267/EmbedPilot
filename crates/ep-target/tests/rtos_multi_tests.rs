use std::path::Path;

use ep_core::ExceptionFrame;
use ep_target::{
    correlate_fault_task, load_elf_file, snapshot_rtos, ExceptionFrameInfo, RtosFilter,
    RtosProvider, Rtx5Provider, ThreadXProvider,
};

const SRAM_BASE: u32 = 0x2000_0000;
const SRAM_SIZE: usize = 128 * 1024;

struct SramImage {
    base: u32,
    bytes: Vec<u8>,
    overlay: std::collections::BTreeMap<u32, u8>,
}

impl SramImage {
    fn new() -> Self {
        Self {
            base: SRAM_BASE,
            bytes: vec![0u8; SRAM_SIZE],
            overlay: std::collections::BTreeMap::new(),
        }
    }

    fn write_u32(&mut self, addr: u32, val: u32) {
        self.write_bytes(addr, &val.to_le_bytes());
    }

    fn write_bytes(&mut self, addr: u32, data: &[u8]) {
        if addr >= self.base
            && (addr as usize + data.len()) <= (self.base as usize + self.bytes.len())
        {
            let off = (addr - self.base) as usize;
            self.bytes[off..off + data.len()].copy_from_slice(data);
        } else {
            for (i, &b) in data.iter().enumerate() {
                self.overlay.insert(addr + i as u32, b);
            }
        }
    }

    fn write_cstr(&mut self, addr: u32, s: &str) {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        self.write_bytes(addr, &v);
    }

    fn fill_cc_stack(&mut self, base: u32, size: u32, free_words: u32, with_magic: bool) {
        let total_words = size / 4;
        for w in 0..total_words {
            let val = if w == 0 && with_magic {
                0xE25A_2EA5
            } else if w < free_words + u32::from(with_magic) && free_words > 0 {
                0xCCCC_CCCC
            } else if free_words == 0 && (w == 1 || !with_magic) {
                0x1234_5678
            } else {
                0x55AA_55AA
            };
            self.write_u32(base + w * 4, val);
        }
    }

    fn read(&self, addr: u32, len: u32) -> Result<Vec<u8>, ep_core::ErrorInfo> {
        if !(addr >= self.base
            && (addr as usize + len as usize) <= (self.base as usize + self.bytes.len()))
        {
            if self.overlay.is_empty() {
                return Err(ep_core::ErrorInfo::memory_out_of_range(
                    addr,
                    len as usize,
                    "SRAM 越界",
                ));
            }
            let out: Vec<u8> = (0..len)
                .map(|i| *self.overlay.get(&(addr + i)).unwrap_or(&0))
                .collect();
            return Ok(out);
        }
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

fn psp_frame(addr: u32) -> ExceptionFrameInfo {
    ExceptionFrameInfo {
        base_address: addr,
        msp: 0x2001_F000,
        psp: addr,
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
            pc: 0x0800_2000,
            xpsr: 0x0100_0000,
        },
        warnings: vec![],
    }
}

#[test]
fn rtx5_offsets_lists_cc_watermark_magic_and_fault_match() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rtx5_fixture.axf");
    let elf = load_elf_file(&fixture).expect("load rtx5_fixture.axf");
    let provider = Rtx5Provider {
        ram_base: SRAM_BASE,
        ram_size: SRAM_SIZE as u32,
    };
    assert!(
        provider.detect(&elf),
        "Rtx5Provider must detect rtx5 fixture"
    );

    let tcb = elf
        .struct_layout(&["osRtxThread_t", "osRtxThread_s"])
        .expect("osRtxThread_t layout");
    for field in [
        "name",
        "priority",
        "state",
        "sp",
        "stack_mem",
        "stack_size",
        "thread_next",
        "delay_next",
    ] {
        assert!(
            tcb.member_offset(field).is_some(),
            "missing TCB field {field}"
        );
    }
    assert_eq!(tcb.member_offset("name"), Some(4)); // id,state,flags,attr (4B) then 4B-aligned name ptr

    let off_info_curr = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.run.curr")
        .expect("thread.run.curr");
    let off_ready = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.ready.thread_list")
        .expect("thread.ready.thread_list");
    let off_delay = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.delay_list")
        .expect("thread.delay_list");
    let off_wait = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.wait_list")
        .expect("thread.wait_list");
    let off_tick = elf
        .struct_member_offset(&["osRtxInfo_t"], "kernel.tick")
        .expect("kernel.tick");
    let off_os_id = elf
        .struct_layout(&["osRtxInfo_t"])
        .unwrap()
        .member_offset("os_id")
        .unwrap();

    let info_addr = elf.find_symbol("osRtxInfo").unwrap().address;
    let cfg_addr = elf.find_symbol("osRtxConfig").unwrap().address;

    let mut mem = SramImage::new();
    mem.write_u32(cfg_addr, 1 << 2); // osRtxConfigStackWatermark
    mem.write_u32(info_addr + off_tick, 9876);
    mem.write_cstr(0x2000_0100, "RTX V5.9.0");
    mem.write_u32(info_addr + off_os_id, 0x2000_0100);

    struct RtxT {
        name: &'static str,
        tcb: u32,
        stack: u32,
        size: u32,
        free_words: u32,
        prio: i8,
        state_raw: u8,
    }
    let specs = [
        RtxT {
            name: "SensorTask",
            tcb: 0x2000_2000,
            stack: 0x2000_4000,
            size: 1024,
            free_words: 180,
            prio: 20,
            state_raw: 1,
        },
        RtxT {
            name: "WorkerTask",
            tcb: 0x2000_2200,
            stack: 0x2000_5000,
            size: 2048,
            free_words: 300,
            prio: 28,
            state_raw: 2,
        },
        RtxT {
            name: "FaultTask",
            tcb: 0x2000_2400,
            stack: 0x2000_6000,
            size: 1024,
            free_words: 200,
            prio: 12,
            state_raw: 0x33,
        },
    ];
    for (i, s) in specs.iter().enumerate() {
        mem.fill_cc_stack(s.stack, s.size, s.free_words, true);
        mem.write_u32(
            s.tcb + tcb.member_offset("name").unwrap(),
            0x2000_0180 + (i as u32) * 32,
        );
        mem.write_cstr(0x2000_0180 + (i as u32) * 32, s.name);
        mem.write_bytes(
            s.tcb + tcb.member_offset("priority").unwrap(),
            &[s.prio as u8],
        );
        mem.write_bytes(s.tcb + tcb.member_offset("state").unwrap(), &[s.state_raw]);
        mem.write_u32(
            s.tcb + tcb.member_offset("sp").unwrap(),
            s.stack + s.size - 128,
        );
        mem.write_u32(s.tcb + tcb.member_offset("stack_mem").unwrap(), s.stack);
        mem.write_u32(s.tcb + tcb.member_offset("stack_size").unwrap(), s.size);
    }

    // Worker is current in ready list; Sensor also in ready list via thread_next.
    let next_off = tcb.member_offset("thread_next").unwrap();
    mem.write_u32(info_addr + off_ready, specs[1].tcb);
    mem.write_u32(specs[1].tcb + next_off, specs[0].tcb);
    mem.write_u32(specs[0].tcb + next_off, 0);
    // FaultTask in wait_list via delay_next
    let dnext_off = tcb.member_offset("delay_next").unwrap();
    mem.write_u32(info_addr + off_wait, specs[2].tcb);
    mem.write_u32(specs[2].tcb + dnext_off, 0);
    mem.write_u32(info_addr + off_delay, 0);
    mem.write_u32(info_addr + off_info_curr, specs[1].tcb);

    let report = provider
        .snapshot(&elf, &mut |a, l| mem.read(a, l))
        .expect("rtx5 snapshot");
    assert!(report.detected);
    assert_eq!(report.kernel, "rtx5");
    assert_eq!(report.rtos_kind.as_deref(), Some("rtx5"));
    assert_eq!(report.kernel_version.as_deref(), Some("RTX V5.9.0"));
    assert_eq!(report.tick_count, Some(9876));
    assert_eq!(report.task_count, 3, "warnings={:?}", report.warnings);

    let find = |n: &str| report.tasks.iter().find(|t| t.name == n).unwrap();
    let worker = find("WorkerTask");
    assert_eq!(worker.state, "running");
    assert_eq!(worker.state_raw, Some(2));
    assert!(worker.is_current);
    assert_eq!(worker.priority, 28);
    assert_eq!(worker.stack_size, Some(2048));
    assert_eq!(
        worker.stack_free_bytes,
        Some(300 * 4),
        "magic word (4B) must NOT be counted in free bytes"
    );

    let sensor = find("SensorTask");
    assert_eq!(sensor.state, "ready");
    assert_eq!(sensor.state_raw, Some(1));
    assert_eq!(sensor.stack_size, Some(1024));
    assert_eq!(sensor.stack_free_bytes, Some(180 * 4));

    let fault = find("FaultTask");
    assert_eq!(
        fault.state, "blocked",
        "state_raw 0x33 waiting-flags -> blocked"
    );
    assert_eq!(fault.state_raw, Some(0x33));

    // Fault correlation on PSP inside FaultTask stack
    let frame = psp_frame(0x2000_6000 + 400);
    let corr = correlate_fault_task(&report, Some(&frame));
    assert_eq!(corr.kernel, "rtx5");
    assert_eq!(corr.rtos_kind.as_deref(), Some("rtx5"));
    assert_eq!(corr.match_method, "psp_in_task_stack");
    assert_eq!(corr.confidence, "high");
    assert_eq!(
        corr.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );

    // If watermark disabled in osRtxConfig.flags, stack_free_bytes is honestly null.
    mem.write_u32(cfg_addr, 0);
    let rep_no_wm = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    let w2 = rep_no_wm
        .tasks
        .iter()
        .find(|t| t.name == "WorkerTask")
        .unwrap();
    assert_eq!(w2.stack_free_bytes, None);
    assert_eq!(
        w2.stack_high_watermark_method.as_deref(),
        Some("cc_fill_disabled")
    );

    // Restore watermark & test cyclic list protection
    mem.write_u32(cfg_addr, 1 << 2);
    mem.write_u32(specs[0].tcb + next_off, specs[1].tcb); // Worker -> Sensor -> Worker cycle
    let rep_cyc = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    assert_eq!(
        rep_cyc.task_count, 3,
        "dedup by TCB prevents duplicate entries"
    );
    assert!(rep_cyc
        .warnings
        .iter()
        .any(|w| w.contains("重复") || w.contains("防环")));

    // snapshot_rtos auto & forced overrides
    let auto = snapshot_rtos(
        &elf,
        SRAM_BASE,
        SRAM_SIZE as u32,
        RtosFilter::Auto,
        &mut |a, l| mem.read(a, l),
    )
    .unwrap();
    assert!(auto.detected);
    assert_eq!(auto.rtos_kind.as_deref(), Some("rtx5"));

    let forced_tx = snapshot_rtos(
        &elf,
        SRAM_BASE,
        SRAM_SIZE as u32,
        RtosFilter::ThreadX,
        &mut |a, l| mem.read(a, l),
    )
    .unwrap();
    assert!(!forced_tx.detected);
    assert_eq!(forced_tx.task_count, 0);
    assert_eq!(forced_tx.kernel, "threadx");
    assert!(!forced_tx.warnings.is_empty());
}

#[test]
fn threadx_ring_states_null_watermark_honesty_and_fault_match() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/threadx_fixture.axf");
    let elf = load_elf_file(&fixture).expect("load threadx_fixture.axf");
    let provider = ThreadXProvider {
        ram_base: SRAM_BASE,
        ram_size: SRAM_SIZE as u32,
    };
    assert!(
        provider.detect(&elf),
        "ThreadXProvider must detect threadx fixture"
    );

    let tcb = elf
        .struct_layout(&["TX_THREAD", "TX_THREAD_STRUCT"])
        .expect("TX_THREAD layout");
    let off_name = tcb.member_offset("tx_thread_name").unwrap();
    let off_prio = tcb.member_offset("tx_thread_priority").unwrap();
    let off_state = tcb.member_offset("tx_thread_state").unwrap();
    let off_sstart = tcb.member_offset("tx_thread_stack_start").unwrap();
    let off_send = tcb.member_offset("tx_thread_stack_end").unwrap();
    let off_sp = tcb.member_offset("tx_thread_stack_ptr").unwrap();
    let off_next = tcb.member_offset("tx_thread_created_next").unwrap();
    assert!(off_next > 0, "tx_thread_created_next offset from DWARF");

    let cur_sym = elf.find_symbol("_tx_thread_current_ptr").unwrap().address;
    let created_sym = elf.find_symbol("_tx_thread_created_ptr").unwrap().address;

    let mut mem = SramImage::new();
    struct TxT {
        name: Option<&'static str>,
        tcb: u32,
        stack: u32,
        size: u32,
        prio: u32,
        state: u32,
    }
    let specs = [
        TxT {
            name: Some("SensorTask"),
            tcb: 0x2000_2000,
            stack: 0x2000_4000,
            size: 1024,
            prio: 10,
            state: 0,
        },
        TxT {
            name: Some("WorkerTask"),
            tcb: 0x2000_2200,
            stack: 0x2000_5000,
            size: 2048,
            prio: 5,
            state: 4,
        },
        TxT {
            name: Some("FaultTask"),
            tcb: 0x2000_2400,
            stack: 0x2000_6000,
            size: 1024,
            prio: 15,
            state: 6,
        },
        TxT {
            name: None,
            tcb: 0x2000_2600,
            stack: 0x2000_7000,
            size: 512,
            prio: 20,
            state: 3,
        },
    ];
    for (i, s) in specs.iter().enumerate() {
        let next = specs[(i + 1) % specs.len()].tcb;
        mem.write_u32(s.tcb + off_next, next);
        if let Some(nm) = s.name {
            let nptr = 0x2000_0300 + (i as u32) * 32;
            mem.write_cstr(nptr, nm);
            mem.write_u32(s.tcb + off_name, nptr);
        }
        mem.write_u32(s.tcb + off_prio, s.prio);
        mem.write_u32(s.tcb + off_state, s.state);
        mem.write_u32(s.tcb + off_sstart, s.stack);
        // ThreadX v6.4.2 sets tx_thread_stack_end = stack_start + stack_size - 1
        mem.write_u32(s.tcb + off_send, s.stack + s.size - 1);
        mem.write_u32(s.tcb + off_sp, s.stack + s.size - 320);
        mem.bytes[(s.stack - SRAM_BASE) as usize..(s.stack - SRAM_BASE) as usize + s.size as usize]
            .fill(0xEF);
    }
    mem.write_u32(created_sym, specs[0].tcb);
    mem.write_u32(cur_sym, specs[0].tcb);

    let report = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    assert!(report.detected);
    assert_eq!(report.kernel, "threadx");
    assert_eq!(report.rtos_kind.as_deref(), Some("threadx"));
    assert_eq!(report.task_count, 4, "warnings={:?}", report.warnings);

    let sensor = report
        .tasks
        .iter()
        .find(|t| t.name == "SensorTask")
        .unwrap();
    assert_eq!(sensor.state, "running");
    assert_eq!(sensor.state_raw, Some(0));
    assert_eq!(sensor.stack_size, Some(1024));
    assert_eq!(sensor.stack_base, 0x2000_4000);
    assert_eq!(sensor.stack_top, 0x2000_4000 + 1024);
    assert_eq!(
        sensor.stack_free_bytes, None,
        "ThreadX must not fabricate stack_free_bytes"
    );
    assert!(sensor
        .stack_free_note
        .as_ref()
        .is_some_and(|n| n.contains("null")));
    assert_eq!(sensor.stack_used_current_estimate_bytes, Some(320));

    let worker = report
        .tasks
        .iter()
        .find(|t| t.name == "WorkerTask")
        .unwrap();
    assert_eq!(worker.state, "blocked");
    assert_eq!(worker.state_raw, Some(4));
    assert_eq!(worker.stack_size, Some(2048));

    let fault = report.tasks.iter().find(|t| t.name == "FaultTask").unwrap();
    assert_eq!(fault.state, "blocked", "TX_SEMAPHORE_SUSP=6 -> blocked");
    assert_eq!(fault.state_raw, Some(6));

    let unnamed = report
        .tasks
        .iter()
        .find(|t| t.name.starts_with("<unnamed_"))
        .unwrap();
    assert_eq!(unnamed.state, "suspended");
    assert_eq!(unnamed.state_raw, Some(3));

    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("stack_free_bytes")));

    // Fault correlation with PSP on FaultTask stack
    let frame = psp_frame(0x2000_6000 + 500);
    let corr = correlate_fault_task(&report, Some(&frame));
    assert_eq!(corr.rtos_kind.as_deref(), Some("threadx"));
    assert_eq!(corr.match_method, "psp_in_task_stack");
    assert_eq!(corr.confidence, "high");
    assert_eq!(
        corr.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    assert_eq!(corr.fault_task.as_ref().unwrap().stack_free_bytes, None);

    // Non-RTOS m3_fixture returns detected=false under auto and ThreadX filter
    let m3 =
        load_elf_file(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/m3_fixture.axf"))
            .unwrap();
    let non = snapshot_rtos(
        &m3,
        SRAM_BASE,
        SRAM_SIZE as u32,
        RtosFilter::Auto,
        &mut |a, l| mem.read(a, l),
    )
    .unwrap();
    assert!(!non.detected);
    assert_eq!(non.task_count, 0);
    assert!(non.rtos_kind.is_none());
    assert!(non.tasks.is_empty());
}

#[test]
fn multi_rtos_fixture_vector_tables_bind_port_handlers_and_n32_msp() {
    use object::{Object, ObjectSymbol};

    for (axf_name, bin_name, svc_sym) in [
        ("rtx5_fixture.axf", "rtx5_fixture.bin", "SVC_Handler"),
        (
            "threadx_fixture.axf",
            "threadx_fixture.bin",
            "__tx_SVCallHandler",
        ),
    ] {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let axf_path = dir.join(axf_name);
        let bin_path = dir.join(bin_name);
        let elf = load_elf_file(&axf_path).unwrap_or_else(|e| panic!("load {axf_name}: {e}"));
        let bin = std::fs::read(&bin_path).unwrap_or_else(|e| panic!("read {bin_name}: {e}"));
        assert!(bin.len() >= 16 * 4);
        assert!(
            std::fs::metadata(&axf_path).unwrap().len() <= 155 * 1024,
            "{axf_name} exceeds ~150 KiB target size: {}",
            std::fs::metadata(&axf_path).unwrap().len()
        );

        let sym_addr = |name: &str| -> u32 {
            elf.find_symbol(name)
                .unwrap_or_else(|| panic!("{axf_name} missing symbol {name}"))
                .address
                & !1
        };
        let slot = |idx: usize| -> u32 {
            let off = idx * 4;
            u32::from_le_bytes([bin[off], bin[off + 1], bin[off + 2], bin[off + 3]]) & !1
        };

        assert_eq!(
            u32::from_le_bytes([bin[0], bin[1], bin[2], bin[3]]),
            0x2001_8000,
            "{bin_name} initial MSP must be N32 96 KiB SRAM top 0x20018000"
        );
        assert_eq!(
            slot(1),
            sym_addr("Reset_Handler"),
            "Reset_Handler slot mismatch"
        );
        assert_eq!(slot(11), sym_addr(svc_sym), "vector[11] SVC mismatch");
        assert_eq!(
            slot(14),
            sym_addr("PendSV_Handler"),
            "vector[14] PendSV mismatch"
        );
        assert_eq!(
            slot(15),
            sym_addr("SysTick_Handler"),
            "vector[15] SysTick mismatch"
        );
        assert_eq!(
            slot(16 + 37),
            sym_addr("USART1_IRQHandler"),
            "vector[16+USART1_IRQn(37)=53] (offset 0xD4) must point to USART1_IRQHandler"
        );

        let raw = std::fs::read(&axf_path).unwrap();
        let obj = object::File::parse(&*raw).unwrap();
        for name in [
            svc_sym,
            "PendSV_Handler",
            "SysTick_Handler",
            "USART1_IRQHandler",
        ] {
            let syms: Vec<_> = obj
                .symbols()
                .filter(|s| s.name().unwrap_or("") == name)
                .collect();
            assert_eq!(syms.len(), 1, "{axf_name} symbol `{name}` must be unique");
            assert!(
                syms[0].is_global(),
                "{axf_name} symbol `{name}` must be global (strong port/isr)"
            );
        }

        for req in [
            "g_sensor_count",
            "g_rx_drop_count",
            "g_rtt_cb",
            "faulty_task_div",
            "SensorTask",
            "WorkerTask",
        ] {
            // ThreadX task entry functions are named *_entry (static), check exported globals separately
            if req.ends_with("Task") && !req.starts_with('g') {
                continue;
            }
            assert!(
                elf.find_symbol(req).is_some(),
                "{axf_name} missing symbol {req}"
            );
        }

        // Verify faulty_task_div maps to main.c source line
        let fdiv = elf.find_symbol("faulty_task_div").unwrap().address & !1;
        let res = elf.resolve_address(fdiv + 4);
        let loc = res
            .location
            .expect("faulty_task_div should have DWARF line mapping");
        let file_str = loc.file;
        assert!(
            file_str.ends_with("main.c"),
            "expected main.c, got {file_str}"
        );
    }
}
