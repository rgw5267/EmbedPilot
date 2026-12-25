use std::path::Path;

use ep_core::ExceptionFrame;
use ep_target::{
    correlate_fault_task, load_elf_file, snapshot_rtos, ExceptionFrameInfo, RtThreadProvider,
    RtosFilter, RtosProvider,
};

const SRAM_BASE: u32 = 0x2000_0000;
const SRAM_SIZE: usize = 128 * 1024;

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
fn rtthread_provider_container_offsets_watermark_fault_and_vectors() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let elf = load_elf_file(&dir.join("rtthread_fixture.axf")).expect("load rtthread_fixture.axf");
    let provider = RtThreadProvider {
        ram_base: SRAM_BASE,
        ram_size: SRAM_SIZE as u32,
    };
    assert!(
        provider.detect(&elf),
        "RtThreadProvider must detect rtthread fixture"
    );

    let thread = elf
        .struct_layout(&["rt_thread"])
        .expect("struct rt_thread layout");
    let object = elf.struct_layout(&["rt_object"]).expect("rt_object layout");
    let info = elf
        .struct_layout(&["rt_object_information"])
        .expect("rt_object_information layout");
    let cpu = elf
        .struct_layout(&["rt_cpu"])
        .expect("struct rt_cpu layout");

    let off_sp = thread.member_offset("sp").expect("sp");
    let off_saddr = thread.member_offset("stack_addr").expect("stack_addr");
    let off_ssize = thread.member_offset("stack_size").expect("stack_size");
    let off_stat = elf
        .struct_member_offset(&["rt_thread"], "sched_thread_ctx.stat")
        .expect("sched_thread_ctx.stat");
    let off_prio = elf
        .struct_member_offset(
            &["rt_thread"],
            "sched_thread_ctx.sched_thread_priv.current_priority",
        )
        .expect("current_priority");
    let off_parent = thread.member_offset("parent").expect("parent");
    let off_name = object.member_offset("name").expect("object.name");
    let off_olist = object.member_offset("list").expect("object.list");

    let shape = elf.struct_member_type_shape(&["rt_object"], "name");
    assert_eq!(
        shape.map(|s| s.0),
        Some(gimli::DW_TAG_array_type),
        "name must be inline array"
    );

    // Verify inline 0x23 fill initialization byte value: 0x23 * 0x01010101 = 0x23232323
    assert_eq!(u32::from(b'#'), 0x23u32);

    let container_sym = elf
        .find_symbol("_object_container")
        .expect("_object_container symbol");
    let info_type = info.member_offset("type").unwrap();
    let info_list = info.member_offset("object_list").unwrap();
    let _info_stride = info.byte_size.max(info_list + 8);
    let thread_info_entry = container_sym.address; // index 0 is thread object container

    let cpu_sym = elf.find_symbol("_cpu").expect("_cpu symbol");
    let cpu_curr = cpu.member_offset("current_thread").unwrap();
    let tick_sym = elf.find_symbol("rt_tick").expect("rt_tick symbol");

    let mut mem = SramImage::new();
    mem.write_u32(tick_sym.address, 54321);
    // Set _object_container[0].type = RT_Object_Class_Thread (0x01)
    mem.write_u32(thread_info_entry + info_type, 1);

    struct RtSpec {
        name: &'static str,
        tcb: u32,
        stack: u32,
        size: u32,
        prio: u8,
        stat: u8,
        free_words: u32,
    }
    let specs = [
        RtSpec {
            name: "SensorTask",
            tcb: 0x2000_3000,
            stack: 0x2000_5000,
            size: 1024,
            prio: 10,
            stat: 3, // RT_THREAD_RUNNING
            free_words: 180,
        },
        RtSpec {
            name: "WorkerTask",
            tcb: 0x2000_3400,
            stack: 0x2000_5800,
            size: 2048,
            prio: 8,
            stat: 2, // RT_THREAD_READY
            free_words: 350,
        },
        RtSpec {
            name: "FaultTask",
            tcb: 0x2000_3800,
            stack: 0x2000_6800,
            size: 1024,
            prio: 12,
            stat: 4, // RT_THREAD_SUSPEND
            free_words: 200,
        },
    ];

    // Circular doubly linked list with sentinel at thread_info_entry + info_list
    let head = thread_info_entry + info_list;
    let total_nodes = specs.len();
    for (i, s) in specs.iter().enumerate() {
        let node = s.tcb + off_parent + off_olist;
        let prev_node = if i == 0 {
            head
        } else {
            specs[i - 1].tcb + off_parent + off_olist
        };
        let next_node = if i + 1 == total_nodes {
            head
        } else {
            specs[i + 1].tcb + off_parent + off_olist
        };
        mem.write_u32(node, next_node);
        mem.write_u32(node + 4, prev_node);

        // name inline char[RT_NAME_MAX]
        let name_off_addr = s.tcb + off_parent + off_name;
        let mut nb = [0u8; 32];
        nb[..s.name.len()].copy_from_slice(s.name.as_bytes());
        mem.write_bytes(name_off_addr, &nb);

        mem.write_bytes(s.tcb + off_prio, &[s.prio]);
        mem.write_bytes(s.tcb + off_stat, &[s.stat]);
        mem.write_u32(s.tcb + off_saddr, s.stack);
        mem.write_u32(s.tcb + off_ssize, s.size);
        mem.write_u32(s.tcb + off_sp, s.stack + s.size - 96);

        for w in 0..(s.size / 4) {
            let word = if w < s.free_words {
                0x2323_2323
            } else {
                0xABCD_1234
            };
            mem.write_u32(s.stack + w * 4, word);
        }
    }
    mem.write_u32(head, specs[0].tcb + off_parent + off_olist);
    mem.write_u32(head + 4, specs[2].tcb + off_parent + off_olist);
    mem.write_u32(cpu_sym.address + cpu_curr, specs[0].tcb);

    let report = provider
        .snapshot(&elf, &mut |a, l| mem.read(a, l))
        .expect("rtthread snapshot");
    assert!(report.detected, "warnings={:?}", report.warnings);
    assert_eq!(report.kernel, "rtthread");
    assert_eq!(report.rtos_kind.as_deref(), Some("rtthread"));
    assert_eq!(report.task_count, 3, "warnings={:?}", report.warnings);
    assert_eq!(report.tick_count, Some(54321));

    let find = |n: &str| report.tasks.iter().find(|t| t.name == n).unwrap();
    let sensor = find("SensorTask");
    assert!(sensor.is_current);
    assert_eq!(sensor.state, "running");
    assert_eq!(sensor.priority, 10);
    assert_eq!(sensor.state_raw, Some(3));
    assert_eq!(sensor.stack_size, Some(1024));
    assert_eq!(sensor.stack_free_bytes, Some(180 * 4));

    let worker = find("WorkerTask");
    assert_eq!(worker.priority, 8);
    assert_eq!(worker.state, "ready");
    assert_eq!(worker.stack_size, Some(2048));
    assert_eq!(worker.stack_free_bytes, Some(350 * 4));

    let fault = find("FaultTask");
    assert_eq!(fault.priority, 12);
    assert_eq!(fault.state, "suspend");
    assert_eq!(fault.state_raw, Some(4));

    let frame = psp_frame(0x2000_6800 + 512);
    let corr = correlate_fault_task(&report, Some(&frame));
    assert_eq!(corr.rtos_kind.as_deref(), Some("rtthread"));
    assert_eq!(corr.match_method, "psp_in_task_stack");
    assert_eq!(corr.confidence, "high");
    assert_eq!(
        corr.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );

    // Cycle protection: point FaultTask.next at WorkerTask instead of head
    mem.write_u32(
        specs[2].tcb + off_parent + off_olist,
        specs[1].tcb + off_parent + off_olist,
    );
    let rep_cyc = provider.snapshot(&elf, &mut |a, l| mem.read(a, l)).unwrap();
    assert_eq!(rep_cyc.task_count, 3);
    assert!(rep_cyc
        .warnings
        .iter()
        .any(|w| w.contains("成环") || w.contains("重复")));

    // Auto-detect and mismatched filter
    let auto = snapshot_rtos(
        &elf,
        SRAM_BASE,
        SRAM_SIZE as u32,
        RtosFilter::Auto,
        &mut |a, l| mem.read(a, l),
    )
    .unwrap();
    assert!(auto.detected);
    assert_eq!(auto.rtos_kind.as_deref(), Some("rtthread"));

    for wrong in [
        RtosFilter::Freertos,
        RtosFilter::Rtx5,
        RtosFilter::ThreadX,
        RtosFilter::Zephyr,
    ] {
        let mis = snapshot_rtos(&elf, SRAM_BASE, SRAM_SIZE as u32, wrong, &mut |a, l| {
            mem.read(a, l)
        })
        .unwrap();
        assert!(!mis.detected, "mismatched filter must not detect");
        assert_eq!(mis.task_count, 0);
    }

    // Vector table checks
    let bin = std::fs::read(dir.join("rtthread_fixture.bin")).expect("read rtthread_fixture.bin");
    let word_at = |idx: usize| -> u32 {
        let o = idx * 4;
        u32::from_le_bytes([bin[o], bin[o + 1], bin[o + 2], bin[o + 3]])
    };
    assert_eq!(word_at(0), 0x2001_8000);
    assert_eq!(
        word_at(1) & !1,
        elf.find_symbol("Reset_Handler").unwrap().address & !1
    );
    assert_eq!(
        word_at(14) & !1,
        elf.find_symbol("PendSV_Handler").unwrap().address & !1
    );
    assert_eq!(
        word_at(15) & !1,
        elf.find_symbol("SysTick_Handler").unwrap().address & !1
    );
    assert_eq!(
        word_at(16 + 37) & !1,
        elf.find_symbol("USART1_IRQHandler").unwrap().address & !1
    );
    assert_eq!(
        word_at(11) & !1,
        elf.find_symbol("SVC_Handler").unwrap().address & !1
    );

    let fdiv = elf.find_symbol("faulty_task_div").unwrap().address & !1;
    let mut found_div_line = false;
    for delta in (0..48).step_by(2) {
        if let Some(loc) = elf.resolve_address(fdiv + delta).location {
            if loc.file.ends_with("main.c") && loc.line > 0 {
                found_div_line = true;
            }
        }
    }
    assert!(found_div_line, "faulty_task_div must resolve to main.c");
}
