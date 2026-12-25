use std::path::Path;

use ep_core::ExceptionFrame;
use ep_target::{
    correlate_fault_task, load_elf_file, snapshot_rtos, ExceptionFrameInfo, RtosFilter,
    RtosProvider, ZephyrProvider,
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

fn psp_frame(addr: u32) -> ExceptionFrameInfo {
    ExceptionFrameInfo {
        base_address: addr,
        msp: 0x2000_F000,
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
fn zephyr_provider_offsets_list_cycle_watermark_state_fault_and_vectors() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let elf = load_elf_file(&dir.join("zephyr_fixture.axf")).expect("load zephyr_fixture.axf");
    let provider = ZephyrProvider {
        ram_base: SRAM_BASE,
        ram_size: SRAM_SIZE as u32,
    };
    assert!(
        provider.detect(&elf),
        "ZephyrProvider must detect zephyr fixture"
    );

    let tcb = elf
        .struct_layout(&["struct k_thread", "k_thread"])
        .expect("k_thread layout");
    let kernel = elf
        .struct_layout(&["struct z_kernel", "z_kernel"])
        .expect("z_kernel layout");
    let cpu = elf
        .struct_layout(&["struct _cpu", "_cpu"])
        .expect("_cpu layout");

    let off_next = tcb.member_offset("next_thread").expect("next_thread");
    let off_prio = elf
        .struct_member_offset(&["struct k_thread", "k_thread"], "base.prio")
        .expect("base.prio");
    let off_state = elf
        .struct_member_offset(&["struct k_thread", "k_thread"], "base.thread_state")
        .expect("base.thread_state");
    let off_name = tcb.member_offset("name").expect("name");
    let off_sstart = elf
        .struct_member_offset(&["struct k_thread", "k_thread"], "stack_info.start")
        .expect("stack_info.start");
    let off_ssize = elf
        .struct_member_offset(&["struct k_thread", "k_thread"], "stack_info.size")
        .expect("stack_info.size");
    let off_psp = elf
        .struct_member_offset(&["struct k_thread", "k_thread"], "callee_saved.psp")
        .expect("callee_saved.psp");

    let shape = elf.struct_member_type_shape(&["struct k_thread", "k_thread"], "name");
    assert_eq!(
        shape.map(|s| s.0),
        Some(gimli::DW_TAG_array_type),
        "CONFIG_THREAD_NAME=y builds k_thread.name as inline char[N]"
    );

    // Pointer-shaped `char *` member lookup branch (`osRtxThread_t.name` in RTX5 ELF is char*).
    let rtx_elf = load_elf_file(&dir.join("rtx5_fixture.axf")).expect("load rtx5_fixture.axf");
    let ptr_shape =
        rtx_elf.struct_member_type_shape(&["osRtxThread_t", "struct osRtxThread_t"], "name");
    assert_eq!(
        ptr_shape.map(|s| s.0),
        Some(gimli::DW_TAG_pointer_type),
        "osRtxThread_t.name must report pointer type shape"
    );

    assert_eq!(
        elf.find_symbol("z_impl_k_thread_stack_space_get")
            .map(|s| s.name.as_str()),
        Some("z_impl_k_thread_stack_space_get"),
        "CONFIG_INIT_STACKS=y must compile z_impl_k_thread_stack_space_get"
    );

    let ksym = elf.find_symbol("_kernel").expect("_kernel symbol");
    let threads_off = kernel.member_offset("threads").expect("z_kernel.threads");
    let cpus_off = kernel.member_offset("cpus").expect("z_kernel.cpus");
    let cur_off = cpu.member_offset("current").expect("_cpu.current");

    let mut mem = SramImage::new();
    struct ZSpec {
        name: &'static str,
        tcb: u32,
        stack: u32,
        size: u32,
        prio: i8,
        state: u8,
        free_words: u32,
    }
    // Singly linked _kernel.threads chain: FaultTask -> WorkerTask -> SensorTask -> NULL
    // FaultTask raw state 2 (_THREAD_PENDING -> "blocked"), WorkerTask raw state 4 (_THREAD_SLEEPING -> "sleeping"),
    // SensorTask is current -> "running" (state_raw = 128 _THREAD_QUEUED preserved).
    let specs = [
        ZSpec {
            name: "FaultTask",
            tcb: 0x2000_2000,
            stack: 0x2000_5000,
            size: 1024,
            prio: 10,
            state: 2,
            free_words: 150,
        },
        ZSpec {
            name: "WorkerTask",
            tcb: 0x2000_2400,
            stack: 0x2000_5800,
            size: 2048,
            prio: 6,
            state: 4,
            free_words: 400,
        },
        ZSpec {
            name: "SensorTask",
            tcb: 0x2000_2800,
            stack: 0x2000_6000,
            size: 1024,
            prio: 8,
            state: 128, // _THREAD_QUEUED
            free_words: 220,
        },
    ];

    mem.write_u32(ksym.address + threads_off, specs[0].tcb);
    mem.write_u32(ksym.address + cpus_off + cur_off, specs[2].tcb);

    for (i, s) in specs.iter().enumerate() {
        let next = if i + 1 < specs.len() {
            specs[i + 1].tcb
        } else {
            0
        };
        mem.write_u32(s.tcb + off_next, next);
        mem.write_bytes(s.tcb + off_prio, &[s.prio as u8]);
        mem.write_bytes(s.tcb + off_state, &[s.state]);

        let mut nb = [0u8; 32];
        nb[..s.name.len()].copy_from_slice(s.name.as_bytes());
        mem.write_bytes(s.tcb + off_name, &nb);

        mem.write_u32(s.tcb + off_sstart, s.stack);
        mem.write_u32(s.tcb + off_ssize, s.size);
        mem.write_u32(s.tcb + off_psp, s.stack + s.size - 64);

        for w in 0..(s.size / 4) {
            let word = if w < s.free_words {
                0xAAAA_AAAA
            } else {
                0x1234_5678
            };
            mem.write_u32(s.stack + w * 4, word);
        }
    }

    let report = provider
        .snapshot(&elf, &mut |a, l| mem.read(a, l))
        .expect("zephyr snapshot");
    assert!(report.detected, "warnings={:?}", report.warnings);
    assert_eq!(report.kernel, "zephyr");
    assert_eq!(report.rtos_kind.as_deref(), Some("zephyr"));
    assert_eq!(report.task_count, 3, "warnings={:?}", report.warnings);

    let find = |n: &str| report.tasks.iter().find(|t| t.name == n).unwrap();
    let sensor = find("SensorTask");
    assert!(sensor.is_current);
    assert_eq!(sensor.state, "running");
    assert_eq!(sensor.state_raw, Some(128));
    assert_eq!(sensor.priority, 8);
    assert_eq!(sensor.stack_size, Some(1024));
    assert_eq!(sensor.stack_free_bytes, Some(220 * 4));
    assert_eq!(
        sensor.stack_high_watermark_method.as_deref(),
        Some("aa_fill_scan")
    );

    let worker = find("WorkerTask");
    assert!(!worker.is_current);
    assert_eq!(worker.priority, 6);
    assert_eq!(worker.state, "sleeping");
    assert_eq!(worker.state_raw, Some(4));
    assert_eq!(worker.stack_size, Some(2048));
    assert_eq!(worker.stack_free_bytes, Some(400 * 4));

    let fault = find("FaultTask");
    assert_eq!(fault.priority, 10);
    assert_eq!(fault.state, "blocked");
    assert_eq!(fault.state_raw, Some(2));

    let frame = psp_frame(0x2000_5000 + 300);
    let corr = correlate_fault_task(&report, Some(&frame));
    assert_eq!(corr.rtos_kind.as_deref(), Some("zephyr"));
    assert_eq!(corr.match_method, "psp_in_task_stack");
    assert_eq!(corr.confidence, "high");
    assert_eq!(
        corr.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );

    // Cycle protection: SensorTask.next_thread -> WorkerTask
    mem.write_u32(specs[2].tcb + off_next, specs[1].tcb);
    let rep_cyc = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    assert_eq!(rep_cyc.task_count, 3);
    assert!(rep_cyc
        .warnings
        .iter()
        .any(|w| w.contains("成环") || w.contains("重复")));

    // Auto filter and mismatched filter checks
    let auto = snapshot_rtos(
        &elf,
        SRAM_BASE,
        SRAM_SIZE as u32,
        RtosFilter::Auto,
        &mut |a, l| mem.read(a, l),
    )
    .unwrap();
    assert!(auto.detected);
    assert_eq!(auto.rtos_kind.as_deref(), Some("zephyr"));

    for wrong in [
        RtosFilter::Freertos,
        RtosFilter::Rtx5,
        RtosFilter::ThreadX,
        RtosFilter::RtThread,
    ] {
        let mis = snapshot_rtos(&elf, SRAM_BASE, SRAM_SIZE as u32, wrong, &mut |a, l| {
            mem.read(a, l)
        })
        .unwrap();
        assert!(!mis.detected, "mismatched filter must not detect");
        assert_eq!(mis.task_count, 0);
    }

    // Non-RTOS ELF must return detected=false, task_count=0 under Auto and Zephyr filters.
    let non_rtos = load_elf_file(&dir.join("m3_fixture.axf")).expect("m3_fixture.axf");
    for f in [RtosFilter::Auto, RtosFilter::Zephyr, RtosFilter::RtThread] {
        let nr = snapshot_rtos(&non_rtos, SRAM_BASE, SRAM_SIZE as u32, f, &mut |a, l| {
            mem.read(a, l)
        })
        .unwrap();
        assert!(!nr.detected);
        assert_eq!(nr.task_count, 0);
        assert_eq!(nr.rtos_kind, None);
    }

    // Vector table .bin checks: MSP in SRAM aligned, Reset/SVC/PendSV/SysTick Thumb addresses in Flash.
    let bin = std::fs::read(dir.join("zephyr_fixture.bin")).expect("read zephyr_fixture.bin");
    assert!(bin.len() > 256, "bin size reasonable ({})", bin.len());
    assert!(
        fs_metadata_len(&dir.join("zephyr_fixture.axf")) > 100_000,
        "ELF must be non-trivial size"
    );
    let word_at = |idx: usize| -> u32 {
        let o = idx * 4;
        u32::from_le_bytes([bin[o], bin[o + 1], bin[o + 2], bin[o + 3]])
    };
    let msp = word_at(0);
    assert!(
        (0x2000_0000..=0x2001_0000).contains(&msp) && msp % 8 == 0,
        "MSP=0x{msp:08X} must be 8-byte aligned in SRAM"
    );
    for slot in [1usize, 11, 14, 15] {
        let v = word_at(slot);
        assert_ne!(v, 0, "vector slot {slot} must be non-zero");
        assert_eq!(v & 1, 1, "vector slot {slot} Thumb bit must be 1");
        assert!(
            (0x0800_0000..0x0808_0000).contains(&(v & !1)),
            "vector slot {slot} value 0x{v:08X} must be in Flash"
        );
        assert!(
            elf.contains_code_address(v & !1),
            "vector slot {slot} 0x{:08X} must resolve into ELF code section",
            v & !1
        );
    }

    for sym_name in ["g_cmd", "g_cmd_ack", "g_sensor_count", "faulty_task_div"] {
        assert!(
            elf.find_symbol(sym_name).is_some(),
            "expected symbol {sym_name} in ELF"
        );
    }
    let fdiv = elf.find_symbol("faulty_task_div").unwrap().address & !1;
    let mut found_div_line = false;
    for delta in (0..64).step_by(2) {
        if let Some(loc) = elf.resolve_address(fdiv + delta).location {
            if loc.file.ends_with("main.c") && loc.line > 0 {
                found_div_line = true;
            }
        }
    }
    assert!(found_div_line, "faulty_task_div must resolve to main.c");
}

fn fs_metadata_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}
