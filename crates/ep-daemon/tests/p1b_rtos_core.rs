//! P1-B daemon integration tests (strictly offline on FakeBackend):
//! - `rtos_tasks` list walking, state classification, TARGET_RUNNING & `--halt` discipline
//! - `diagnose` FreeRTOS fault-task correlation, low stack hypothesis, non-RTOS & corrupt-list resilience
//! - `core dump` ELF32 ET_CORE / NT_PRSTATUS byte-exact layout, register & PT_LOAD byte equality,
//!   `--halt` discipline and mixed-stop-state rejection.

use std::fs;
use std::path::{Path, PathBuf};

use ep_core::{codes, BackendKind, ErrorCategory, SessionId, TargetRunState};
use ep_daemon::{CallOptions, CoreDumpArgs, Daemon, FakeHookParams};
use ep_target::{load_elf_file, DwarfStructLayout, LoadedElf};
use object::Object;

fn fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("ep-target/tests/fixtures")
        .join(name)
        .display()
        .to_string()
}

fn temp_dir(tag: &str) -> PathBuf {
    let stamp = ep_core::time::now_unix_ms();
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ep-p1b-daemon-{tag}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn opts(session: &str, elf: Option<String>) -> CallOptions {
    CallOptions::default()
        .session(Some(SessionId::new(session)))
        .elf(elf)
}

fn set_mem_u32(daemon: &mut Daemon, session: &str, addr: u32, val: u32) {
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_memory_value".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(addr),
            data_hex: Some(format!(
                "{:02x}{:02x}{:02x}{:02x}",
                val & 0xff,
                (val >> 8) & 0xff,
                (val >> 16) & 0xff,
                (val >> 24) & 0xff
            )),
            ..FakeHookParams::default()
        })
        .unwrap();
}

fn set_mem_bytes(daemon: &mut Daemon, session: &str, addr: u32, bytes: &[u8]) {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_memory_value".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(addr),
            data_hex: Some(hex),
            ..FakeHookParams::default()
        })
        .unwrap();
}

struct Layouts {
    tcb: DwarfStructLayout,
    list: DwarfStructLayout,
    item: DwarfStructLayout,
}

impl Layouts {
    fn from_elf(elf: &LoadedElf) -> Self {
        Self {
            tcb: elf
                .struct_layout(&["TCB_t", "tskTaskControlBlock"])
                .unwrap(),
            list: elf.struct_layout(&["List_t", "xLIST"]).unwrap(),
            item: elf.struct_layout(&["ListItem_t", "xLIST_ITEM"]).unwrap(),
        }
    }
}

struct MockTask<'a> {
    name: &'a str,
    tcb: u32,
    item: u32,
    stack_base: u32,
    stack_words: u32,
    free_words: u32,
    priority: u32,
}

fn write_mock_task(daemon: &mut Daemon, session: &str, l: &Layouts, t: &MockTask<'_>) {
    let stack_bytes = t.stack_words * 4;
    // Fill entire stack with non-A5 marker then prefix with A5 free words.
    set_mem_bytes(
        daemon,
        session,
        t.stack_base,
        &vec![0x33u8; stack_bytes as usize],
    );
    set_mem_bytes(
        daemon,
        session,
        t.stack_base,
        &vec![0xA5u8; (t.free_words * 4) as usize],
    );

    let tcb_off = |f: &str| l.tcb.member_offset(f).unwrap();
    set_mem_u32(
        daemon,
        session,
        t.tcb + tcb_off("pxTopOfStack"),
        t.stack_base + stack_bytes - 64,
    );
    set_mem_u32(daemon, session, t.tcb + tcb_off("pxStack"), t.stack_base);
    set_mem_u32(
        daemon,
        session,
        t.tcb + tcb_off("pxEndOfStack"),
        t.stack_base + stack_bytes - 4,
    );
    set_mem_u32(daemon, session, t.tcb + tcb_off("uxPriority"), t.priority);
    let mut name_buf = [0u8; 16];
    let nb = t.name.as_bytes();
    name_buf[..nb.len().min(15)].copy_from_slice(&nb[..nb.len().min(15)]);
    set_mem_bytes(daemon, session, t.tcb + tcb_off("pcTaskName"), &name_buf);

    // Zero & wire ListItem_t
    set_mem_u32(
        daemon,
        session,
        t.item + l.item.member_offset("pvOwner").unwrap(),
        t.tcb,
    );
    set_mem_u32(
        daemon,
        session,
        t.item + l.item.member_offset("pvContainer").unwrap_or(16),
        0,
    );
}

fn write_list(daemon: &mut Daemon, session: &str, l: &Layouts, list_addr: u32, items: &[u32]) {
    let ux_off = l.list.member_offset("uxNumberOfItems").unwrap();
    let end_off = l.list.member_offset("xListEnd").unwrap();
    let px_next_in_end = elf_member_next_in_end(l);
    let sentinel = list_addr + end_off;
    let next_field = l.item.member_offset("pxNext").unwrap();
    let prev_field = l.item.member_offset("pxPrevious").unwrap();

    set_mem_u32(daemon, session, list_addr + ux_off, items.len() as u32);
    set_mem_u32(
        daemon,
        session,
        list_addr + px_next_in_end,
        items.first().copied().unwrap_or(sentinel),
    );
    set_mem_u32(
        daemon,
        session,
        sentinel + prev_field,
        items.last().copied().unwrap_or(sentinel),
    );
    for (i, &it) in items.iter().enumerate() {
        let next = items.get(i + 1).copied().unwrap_or(sentinel);
        let prev = if i == 0 { sentinel } else { items[i - 1] };
        set_mem_u32(daemon, session, it + next_field, next);
        set_mem_u32(daemon, session, it + prev_field, prev);
    }
}

fn elf_member_next_in_end(l: &Layouts) -> u32 {
    l.list.member_offset("xListEnd").unwrap() + l.item.member_offset("pxNext").unwrap()
}

#[test]
fn rtos_tasks_halt_discipline_and_states_on_fake_backend() {
    let elf_path = fixture("rtos_fixture.axf");
    let elf = load_elf_file(Path::new(&elf_path)).unwrap();
    let l = Layouts::from_elf(&elf);

    let dir = temp_dir("tasks");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let connect_opts = opts("s-rtos", Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &connect_opts).unwrap();

    let ready_base = elf.find_symbol("pxReadyTasksLists").unwrap().address;
    let list_size = l.list.byte_size;
    let cur_sym = elf.find_symbol("pxCurrentTCB").unwrap().address;
    let delay_ptr = elf.find_symbol("pxDelayedTaskList").unwrap().address;
    let delay1 = elf.find_symbol("xDelayedTaskList1").unwrap().address;
    let susp = elf.find_symbol("xSuspendedTaskList").unwrap().address;

    let t_sensor = MockTask {
        name: "SensorTask",
        tcb: 0x2000_2000,
        item: 0x2000_2100,
        stack_base: 0x2000_3000,
        stack_words: 256,
        free_words: 170,
        priority: 2,
    };
    let t_worker = MockTask {
        name: "WorkerTask",
        tcb: 0x2000_2200,
        item: 0x2000_2300,
        stack_base: 0x2000_4000,
        stack_words: 512,
        free_words: 120,
        priority: 3,
    };
    let t_fault = MockTask {
        name: "FaultTask",
        tcb: 0x2000_2400,
        item: 0x2000_2500,
        stack_base: 0x2000_5000,
        stack_words: 256,
        free_words: 18,
        priority: 1,
    };

    write_mock_task(&mut daemon, "s-rtos", &l, &t_sensor);
    write_mock_task(&mut daemon, "s-rtos", &l, &t_worker);
    write_mock_task(&mut daemon, "s-rtos", &l, &t_fault);

    write_list(
        &mut daemon,
        "s-rtos",
        &l,
        ready_base + 2 * list_size,
        &[t_sensor.item],
    );
    write_list(
        &mut daemon,
        "s-rtos",
        &l,
        ready_base + list_size,
        &[t_fault.item],
    );
    write_list(&mut daemon, "s-rtos", &l, delay1, &[t_worker.item]);
    write_list(&mut daemon, "s-rtos", &l, susp, &[]);
    set_mem_u32(&mut daemon, "s-rtos", delay_ptr, delay1);
    set_mem_u32(&mut daemon, "s-rtos", cur_sym, t_sensor.tcb);

    // Target starts halted after connect in FakeBackend? Verify and resume to test TARGET_RUNNING.
    daemon.resume(BackendKind::Fake, &connect_opts).unwrap();
    assert_eq!(
        daemon
            .state(BackendKind::Fake, &connect_opts)
            .unwrap()
            .run_state,
        TargetRunState::Running
    );

    let err = daemon
        .rtos_tasks(BackendKind::Fake, false, &connect_opts)
        .unwrap_err();
    assert_eq!(err.code, codes::TARGET_RUNNING);
    assert_eq!(err.category, ErrorCategory::Target);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("halt"));

    // With halt=true -> stops and returns consistent snapshot under one stop_id
    let report = daemon
        .rtos_tasks(BackendKind::Fake, true, &connect_opts)
        .unwrap();
    assert!(report.detected);
    assert_eq!(report.task_count, 3, "warnings={:?}", report.warnings);
    assert_eq!(report.stop_id, report.evidence.as_ref().unwrap().stop_id);
    // FakeBackend does not flash rtos_fixture.axf during connect -> elf_matches_target=Some(false).
    assert_eq!(report.elf_matches_target, Some(false));
    let sensor = report
        .tasks
        .iter()
        .find(|t| t.name == "SensorTask")
        .unwrap();
    assert_eq!(sensor.state, "running");
    assert!(sensor.is_current);
    assert_eq!(sensor.stack_size, Some(1024));
    assert_eq!(sensor.stack_free_bytes, Some(170 * 4));

    let worker = report
        .tasks
        .iter()
        .find(|t| t.name == "WorkerTask")
        .unwrap();
    assert_eq!(worker.state, "blocked");
    assert_eq!(worker.stack_free_bytes, Some(120 * 4));

    // Non-RTOS ELF returns detected=false cleanly
    let m3_opts = opts("s-rtos", Some(fixture("m3_fixture.axf")));
    let non = daemon
        .rtos_tasks(BackendKind::Fake, false, &m3_opts)
        .unwrap();
    assert!(!non.detected);
    assert_eq!(non.task_count, 0);
    assert!(non.tasks.is_empty());

    // Session without --elf returns INVALID_ARGUMENT prompting --elf
    daemon.disconnect(BackendKind::Fake, &connect_opts).unwrap();
    daemon
        .connect(BackendKind::Fake, &opts("s-noelf", None))
        .unwrap();
    let err2 = daemon
        .rtos_tasks(BackendKind::Fake, false, &opts("s-noelf", None))
        .unwrap_err();
    assert_eq!(err2.code, codes::INVALID_ARGUMENT);
    assert!(err2.message.contains("--elf"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn diagnose_correlates_fault_task_and_survives_corrupt_lists() {
    let elf_path = fixture("rtos_fixture.axf");
    let elf = load_elf_file(Path::new(&elf_path)).unwrap();
    let l = Layouts::from_elf(&elf);

    let dir = temp_dir("diag");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-fault-rtos";
    let c_opts = opts(session, Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &c_opts).unwrap();

    let ready_base = elf.find_symbol("pxReadyTasksLists").unwrap().address;
    let list_size = l.list.byte_size;
    let cur_sym = elf.find_symbol("pxCurrentTCB").unwrap().address;

    let t_fault = MockTask {
        name: "FaultTask",
        tcb: 0x2000_2400,
        item: 0x2000_2500,
        stack_base: 0x2000_5000,
        stack_words: 256,
        free_words: 16,
        priority: 1,
    };
    write_mock_task(&mut daemon, session, &l, &t_fault);
    write_list(
        &mut daemon,
        session,
        &l,
        ready_base + list_size,
        &[t_fault.item],
    );
    set_mem_u32(&mut daemon, session, cur_sym, t_fault.tcb);

    // Set PSP inside FaultTask stack so HardFault exception frame lands on FaultTask stack.
    let psp_before = t_fault.stack_base + 600;
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_psp".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(psp_before),
            ..FakeHookParams::default()
        })
        .unwrap();

    let hook = daemon
        .debug_fake_hook(FakeHookParams {
            action: "inject_fault".to_owned(),
            session: Some(SessionId::new(session)),
            mode: Some("divzero".to_owned()),
            stacked_pc: Some(0x0800075A),
            stacked_lr: Some(0x080000C1),
            use_psp: Some(true),
            ..FakeHookParams::default()
        })
        .unwrap();
    let fault_stop = hook["stop_id"].as_u64().unwrap();

    let diag = daemon.diagnose(BackendKind::Fake, &c_opts).unwrap();
    assert_eq!(diag.stop_id.get(), fault_stop);
    assert!(diag.active_fault);
    let d = diag.diagnosis.as_ref().unwrap();
    assert!(d.summary.contains("FaultTask"), "summary={}", d.summary);
    let rtos = d.rtos.as_ref().expect("diagnosis.rtos present");
    assert!(rtos.detected);
    assert_eq!(rtos.match_method, "psp_in_task_stack");
    assert_eq!(rtos.confidence, "high");
    assert_eq!(
        rtos.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    assert!(rtos.low_stack_warning);
    // Real CFSR DIVBYZERO hypothesis must come before RTOS_STACK_LOW.
    assert!(d
        .hypotheses
        .iter()
        .any(|h| h.code.contains("DIVBYZERO") || h.summary.contains("除零")));
    let low_idx = d
        .hypotheses
        .iter()
        .position(|h| h.code == "RTOS_STACK_LOW")
        .expect("RTOS_STACK_LOW hypothesis");
    assert!(
        low_idx > 0,
        "low stack hypothesis must be appended after CFSR hypotheses"
    );

    // Corrupt list: uxNumberOfItems = 100000 -> diagnose still succeeds and reports rtos warnings/fallback
    set_mem_u32(&mut daemon, session, ready_base + list_size, 100_000);
    let diag2 = daemon.diagnose(BackendKind::Fake, &c_opts).unwrap();
    assert!(diag2.active_fault);
    assert!(diag2.diagnosis.as_ref().unwrap().rtos.is_some());

    // Non-RTOS fixture diagnose has rtos=None (disconnect first to release Fake probe lease)
    daemon.disconnect(BackendKind::Fake, &c_opts).unwrap();
    let s_m3 = "s-fault-m3";
    let m3_opts = opts(s_m3, Some(fixture("m3_fixture.axf")));
    daemon.connect(BackendKind::Fake, &m3_opts).unwrap();
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "inject_fault".to_owned(),
            session: Some(SessionId::new(s_m3)),
            mode: Some("divzero".to_owned()),
            ..FakeHookParams::default()
        })
        .unwrap();
    let diag_m3 = daemon.diagnose(BackendKind::Fake, &m3_opts).unwrap();
    assert!(diag_m3.active_fault);
    assert!(diag_m3.diagnosis.as_ref().unwrap().rtos.is_none());

    // Non-fault diagnose (healthy MSP running state injected with exception_number=0 / no fault)
    // Re-connect c_opts on fresh session after releasing s-fault-m3.
    daemon.disconnect(BackendKind::Fake, &m3_opts).unwrap();
    let s_idle = "s-rtos-nofault";
    let idle_opts = opts(s_idle, Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &idle_opts).unwrap();
    let idle_diag = daemon.diagnose(BackendKind::Fake, &idle_opts).unwrap();
    assert!(idle_diag.diagnosis.is_some());
    if !idle_diag.active_fault {
        assert!(
            idle_diag.diagnosis.unwrap().rtos.is_none(),
            "active_fault=false must omit rtos"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn core_dump_elf32_nt_prstatus_and_pt_load_bytes_exact() {
    let elf_path = fixture("rtos_fixture.axf");
    let dir = temp_dir("core");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-core";
    let c_opts = opts(session, Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &c_opts).unwrap();

    // Fill known pattern in SRAM
    let pattern: Vec<u8> = (0..65536u32)
        .map(|i| (i.wrapping_mul(31) >> 3) as u8)
        .collect();
    // Write in 2KB chunks to keep hook payloads small.
    for (idx, chunk) in pattern.chunks(2048).enumerate() {
        set_mem_bytes(
            &mut daemon,
            session,
            0x2000_0000 + (idx as u32) * 2048,
            chunk,
        );
    }

    daemon.resume(BackendKind::Fake, &c_opts).unwrap();
    let core_out = dir.join("dump.core");
    let core_out_str = core_out.to_string_lossy().to_string();
    let args_running = CoreDumpArgs {
        out: Some(core_out_str.clone()),
        ..CoreDumpArgs::default()
    };
    let err = daemon
        .core_dump(BackendKind::Fake, &args_running, &c_opts)
        .unwrap_err();
    assert_eq!(err.code, codes::TARGET_RUNNING);
    assert_eq!(err.exit_code().as_i32(), 2);

    // Oversized or non-RAM range rejected (halt target first so range checks execute)
    daemon.halt(BackendKind::Fake, &c_opts).unwrap();
    let too_big = CoreDumpArgs {
        address: Some(0x2000_0000),
        length: Some(17 * 1024 * 1024),
        halt: true,
        ..CoreDumpArgs::default()
    };
    assert_eq!(
        daemon
            .core_dump(BackendKind::Fake, &too_big, &c_opts)
            .unwrap_err()
            .code,
        codes::INVALID_ARGUMENT
    );
    let flash_range = CoreDumpArgs {
        address: Some(0x0800_0000),
        length: Some(256),
        halt: true,
        ..CoreDumpArgs::default()
    };
    assert_eq!(
        daemon
            .core_dump(BackendKind::Fake, &flash_range, &c_opts)
            .unwrap_err()
            .code,
        codes::MEMORY_OUT_OF_RANGE
    );

    // Valid default SRAM dump after --halt
    let args_halt = CoreDumpArgs {
        out: Some(core_out_str.clone()),
        halt: true,
        ..CoreDumpArgs::default()
    };
    let report = daemon
        .core_dump(BackendKind::Fake, &args_halt, &c_opts)
        .unwrap();
    assert_eq!(report.segments_count, 1);
    assert_eq!(report.segments[0].address, 0x2000_0000);
    assert_eq!(report.segments[0].size, 65536);

    let core_bytes = fs::read(&report.file).unwrap();
    assert_eq!(core_bytes.len() as u64, report.size_bytes);
    let manifest_text = fs::read_to_string(&report.manifest_file).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_text).unwrap();
    assert_eq!(manifest["stop_id"].as_u64().unwrap(), report.stop_id.get());
    assert!(manifest["rtos"]["detected"].as_bool().is_some() || manifest["rtos"].is_null());

    // 1) object crate parse
    let obj = object::File::parse(&*core_bytes).expect("object parse core ELF");
    assert_eq!(obj.format(), object::BinaryFormat::Elf);
    assert_eq!(obj.architecture(), object::Architecture::Arm);
    let segs: Vec<_> = obj.segments().collect();
    // `object` crate's segments() iterator exposes PT_LOAD segments (PT_NOTE verified byte-level below).
    assert_eq!(segs.len(), 1, "1 loadable PT_LOAD via object");

    // 2) Precise byte-level ELF32 header & phdr parsing
    let u16_at = |off: usize| u16::from_le_bytes([core_bytes[off], core_bytes[off + 1]]);
    let u32_at = |off: usize| {
        u32::from_le_bytes([
            core_bytes[off],
            core_bytes[off + 1],
            core_bytes[off + 2],
            core_bytes[off + 3],
        ])
    };
    assert_eq!(&core_bytes[0..4], b"\x7FELF");
    assert_eq!(u16_at(16), 4, "e_type = ET_CORE");
    assert_eq!(u16_at(18), 40, "e_machine = EM_ARM");
    assert_eq!(u32_at(20), 1);
    assert_eq!(u32_at(28), 52, "e_phoff");
    assert_eq!(u32_at(32), 0, "e_shoff");
    assert_eq!(
        u32_at(36),
        load_elf_file(Path::new(&elf_path)).unwrap().elf_flags(),
        "e_flags inherited from AXF ELF header"
    );
    assert_eq!(u16_at(40), 52);
    assert_eq!(u16_at(42), 32);
    assert_eq!(u16_at(44), 2);

    // Phdr 0: PT_NOTE
    let note_off = u32_at(52 + 4) as usize;
    let note_filesz = u32_at(52 + 16) as usize;
    assert_eq!(u32_at(52), 4);
    assert_eq!(note_off % 4, 0);
    let note_bytes = &core_bytes[note_off..note_off + note_filesz];
    assert_eq!(u32_from(note_bytes, 0), 5, "n_namesz");
    assert_eq!(u32_from(note_bytes, 4), 148, "n_descsz");
    assert_eq!(u32_from(note_bytes, 8), 1, "n_type NT_PRSTATUS");
    assert_eq!(&note_bytes[12..17], b"CORE\0");
    let desc = &note_bytes[20..20 + 148];
    // desc[72..144] 18 u32 registers: index 13=sp, 14=lr, 15=pc, 16=cpsr(xpsr)
    let reg_words: Vec<u32> = desc[72..144]
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let regs_from_backend = manifest["registers"].as_object().unwrap();
    assert_eq!(
        reg_words[13],
        regs_from_backend["sp"].as_u64().unwrap() as u32
    );
    assert_eq!(
        reg_words[14],
        regs_from_backend["lr"].as_u64().unwrap() as u32
    );
    assert_eq!(
        reg_words[15],
        regs_from_backend["pc"].as_u64().unwrap() as u32
    );
    assert_eq!(
        reg_words[16],
        regs_from_backend["xpsr"].as_u64().unwrap() as u32
    );
    assert_eq!(u32_from(desc, 144), 0, "pr_fpvalid");

    // Phdr 1: PT_LOAD matches FakeBackend pattern byte-for-byte
    let ph1 = 52 + 32;
    assert_eq!(u32_at(ph1), 1, "PT_LOAD");
    let load_off = u32_at(ph1 + 4) as usize;
    let load_vaddr = u32_at(ph1 + 8);
    let load_filesz = u32_at(ph1 + 16) as usize;
    assert_eq!(load_vaddr, 0x2000_0000);
    assert_eq!(load_filesz, 65536);
    assert_eq!(load_off % 4, 0);
    assert_eq!(&core_bytes[load_off..load_off + load_filesz], &pattern[..]);

    // Mixed stop state aborts without writing a corrupt core file
    let mixed_out = dir.join("mixed.core");
    let mixed_str = mixed_out.to_string_lossy().to_string();
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "bump_stop_id_after_reads".to_owned(),
            session: Some(SessionId::new(session)),
            reads: Some(3),
            ..FakeHookParams::default()
        })
        .unwrap();
    let mixed_args = CoreDumpArgs {
        out: Some(mixed_str),
        ..CoreDumpArgs::default()
    };
    let mixed_err = daemon
        .core_dump(BackendKind::Fake, &mixed_args, &c_opts)
        .unwrap_err();
    assert_eq!(mixed_err.code, codes::MIXED_STOP_STATE);
    assert!(
        !mixed_out.exists(),
        "mixed-state core file must not be written"
    );

    // Audit safety level classification
    use ep_daemon::audit::classify_rpc_safety;
    assert_eq!(
        classify_rpc_safety("rtos_tasks", &serde_json::json!({})),
        ep_daemon::SafetyLevel::L0
    );
    assert_eq!(
        classify_rpc_safety("rtos_tasks", &serde_json::json!({"halt": true})),
        ep_daemon::SafetyLevel::L1
    );
    assert_eq!(
        classify_rpc_safety("core_dump", &serde_json::json!({})),
        ep_daemon::SafetyLevel::L0
    );
    assert_eq!(
        classify_rpc_safety("core_dump", &serde_json::json!({"halt": true})),
        ep_daemon::SafetyLevel::L1
    );

    let _ = fs::remove_dir_all(&dir);
}

fn u32_from(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
