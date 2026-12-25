//! Offline integration tests for multi-RTOS (`--rtos`, `rtos_kind`, diagnose correlation,
//! and core dump manifest) using FakeBackend + DWARF fixtures. Never touches real hardware.

use std::fs;
use std::path::{Path, PathBuf};

use ep_core::{codes, BackendKind, SessionId};
use ep_daemon::{CallOptions, CoreDumpArgs, Daemon, FakeHookParams};
use ep_target::{load_elf_file, LoadedElf, RtosFilter};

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
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ep-multi-rtos-{tag}-{}-{}-{seq}",
        std::process::id(),
        ep_core::time::now_unix_ms()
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

fn set_mem_flash_u32(daemon: &mut Daemon, session: &str, addr: u32, val: u32) {
    let b = val.to_le_bytes();
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_flash_value".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(addr),
            data_hex: Some(format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])),
            ..FakeHookParams::default()
        })
        .unwrap();
}

fn write_cstr(daemon: &mut Daemon, session: &str, addr: u32, s: &str) {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    set_mem_bytes(daemon, session, addr, &b);
}

#[test]
fn rtos_filter_and_rtos_kind_on_non_rtos_and_forced_mismatch() {
    let dir = temp_dir("filter");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-mfilter";
    let m3 = fixture("m3_fixture.axf");
    let c_opts = opts(session, Some(m3));
    daemon.connect(BackendKind::Fake, &c_opts).unwrap();

    for filter in [
        RtosFilter::Auto,
        RtosFilter::Freertos,
        RtosFilter::Rtx5,
        RtosFilter::ThreadX,
        RtosFilter::RtThread,
        RtosFilter::Zephyr,
    ] {
        let rep = daemon
            .rtos_tasks_with_filter(BackendKind::Fake, false, filter, &c_opts)
            .unwrap();
        assert!(!rep.detected);
        assert_eq!(rep.task_count, 0);
        assert!(rep.tasks.is_empty());
        assert!(rep.rtos_kind.is_none());
    }

    // Non-RTOS ELF with --rtos threadx vs mismatched --rtos on real RTX5 ELF
    daemon.disconnect(BackendKind::Fake, &c_opts).unwrap();
    let rtx_elf = fixture("rtx5_fixture.axf");
    let rtx_opts = opts(session, Some(rtx_elf));
    daemon.connect(BackendKind::Fake, &rtx_opts).unwrap();
    let mismatch = daemon
        .rtos_tasks_with_filter(BackendKind::Fake, true, RtosFilter::ThreadX, &rtx_opts)
        .unwrap();
    assert!(!mismatch.detected);
    assert_eq!(mismatch.kernel, "threadx");
    assert!(mismatch.rtos_kind.is_none());
    assert!(!mismatch.warnings.is_empty());

    let auto_rep = daemon
        .rtos_tasks_with_filter(BackendKind::Fake, false, RtosFilter::Auto, &rtx_opts)
        .unwrap();
    assert!(auto_rep.detected);
    assert_eq!(auto_rep.kernel, "rtx5");
    assert_eq!(auto_rep.rtos_kind.as_deref(), Some("rtx5"));
    let _ = fs::remove_dir_all(&dir);
}

fn seed_rtx5_tasks(daemon: &mut Daemon, session: &str, elf: &LoadedElf) -> (u32, u32, u32) {
    let tcb = elf
        .struct_layout(&["osRtxThread_t", "osRtxThread_s"])
        .unwrap();
    let info_addr = elf.find_symbol("osRtxInfo").unwrap().address;
    let cfg_addr = elf.find_symbol("osRtxConfig").unwrap().address;
    let curr_off = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.run.curr")
        .unwrap();
    let ready_off = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.ready.thread_list")
        .unwrap();
    let delay_off = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.delay_list")
        .unwrap();
    let wait_off = elf
        .struct_member_offset(&["osRtxInfo_t"], "thread.wait_list")
        .unwrap();

    set_mem_flash_u32(daemon, session, cfg_addr, 1 << 2);

    let stacks = [
        (0x2000_4000u32, 1024u32, 180u32),
        (0x2000_5000, 2048, 310),
        (0x2000_6000, 1024, 210),
    ];
    let tcbs = [0x2000_2000u32, 0x2000_2200, 0x2000_2400];
    let names = ["SensorTask", "WorkerTask", "FaultTask"];
    let prios = [20i8, 28, 12];
    let states = [1u8, 2, 0x13];

    for i in 0..3 {
        let (sb, sz, free_w) = stacks[i];
        let free_bytes = free_w * 4;
        set_mem_bytes(daemon, session, sb, &vec![0xCCu8; free_bytes as usize]);
        set_mem_u32(daemon, session, sb, 0xE25A_2EA5);
        let used_len = sz - free_bytes;
        if used_len > 0 {
            set_mem_bytes(
                daemon,
                session,
                sb + free_bytes,
                &vec![0x44u8; used_len as usize],
            );
        }
        let nptr = 0x2000_0100 + (i as u32) * 32;
        write_cstr(daemon, session, nptr, names[i]);
        set_mem_u32(
            daemon,
            session,
            tcbs[i] + tcb.member_offset("name").unwrap(),
            nptr,
        );
        set_mem_bytes(
            daemon,
            session,
            tcbs[i] + tcb.member_offset("priority").unwrap(),
            &[prios[i] as u8],
        );
        set_mem_bytes(
            daemon,
            session,
            tcbs[i] + tcb.member_offset("state").unwrap(),
            &[states[i]],
        );
        set_mem_u32(
            daemon,
            session,
            tcbs[i] + tcb.member_offset("stack_mem").unwrap(),
            sb,
        );
        set_mem_u32(
            daemon,
            session,
            tcbs[i] + tcb.member_offset("stack_size").unwrap(),
            sz,
        );
        set_mem_u32(
            daemon,
            session,
            tcbs[i] + tcb.member_offset("sp").unwrap(),
            sb + sz - 160,
        );
    }
    // Ready list: Worker (curr) -> Sensor
    let next_off = tcb.member_offset("thread_next").unwrap();
    let dnext_off = tcb.member_offset("delay_next").unwrap();
    set_mem_u32(daemon, session, info_addr + ready_off, tcbs[1]);
    set_mem_u32(daemon, session, tcbs[1] + next_off, tcbs[0]);
    set_mem_u32(daemon, session, tcbs[0] + next_off, 0);
    // FaultTask in delay_list via delay_next (state=0x13 delay)
    set_mem_u32(daemon, session, info_addr + delay_off, tcbs[2]);
    set_mem_u32(daemon, session, tcbs[2] + dnext_off, 0);
    set_mem_u32(daemon, session, info_addr + wait_off, 0);
    set_mem_u32(daemon, session, info_addr + curr_off, tcbs[1]);
    (tcbs[0], tcbs[1], tcbs[2])
}

#[test]
fn rtx5_daemon_diagnose_fault_task_and_core_dump_manifest() {
    let elf_path = fixture("rtx5_fixture.axf");
    let elf = load_elf_file(Path::new(&elf_path)).unwrap();
    let dir = temp_dir("rtx5-diag");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-rtx5-diag";
    let c_opts = opts(session, Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &c_opts).unwrap();

    seed_rtx5_tasks(&mut daemon, session, &elf);

    let psp = 0x2000_6000 + 420;
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_psp".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(psp),
            ..FakeHookParams::default()
        })
        .unwrap();
    let fdiv_pc = elf.find_symbol("faulty_task_div").unwrap().address & !1;
    let hook = daemon
        .debug_fake_hook(FakeHookParams {
            action: "inject_fault".to_owned(),
            session: Some(SessionId::new(session)),
            mode: Some("divzero".to_owned()),
            stacked_pc: Some(fdiv_pc + 4),
            use_psp: Some(true),
            extended_fp: Some(false),
            ..FakeHookParams::default()
        })
        .unwrap();
    let fault_stop = hook["stop_id"].as_u64().unwrap();

    let diag = daemon.diagnose(BackendKind::Fake, &c_opts).unwrap();
    assert!(diag.active_fault);
    assert_eq!(diag.stop_id.get(), fault_stop);
    let d = diag.diagnosis.as_ref().unwrap();
    assert_eq!(
        d.hypotheses[0].code, "DIVBYZERO",
        "hypotheses={:?}",
        d.hypotheses
    );
    let rtos = d.rtos.as_ref().expect("diagnosis.rtos");
    assert_eq!(rtos.rtos_kind.as_deref(), Some("rtx5"));
    assert_eq!(rtos.kernel, "rtx5");
    assert_eq!(rtos.match_method, "psp_in_task_stack");
    assert_eq!(rtos.confidence, "high");
    assert_eq!(
        rtos.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    assert_eq!(
        d.fault_location.stacked_pc.map(|pc| (pc & !1)),
        Some(fdiv_pc + 4)
    );
    let loc = d
        .fault_location
        .pc_resolution
        .as_ref()
        .and_then(|r| r.location.as_ref())
        .expect("pc line");
    assert!(loc.file.ends_with("main.c"));

    let core_out = dir.join("rtx5.core");
    let core_rep = daemon
        .core_dump(
            BackendKind::Fake,
            &CoreDumpArgs {
                out: Some(core_out.to_string_lossy().to_string()),
                ..CoreDumpArgs::default()
            },
            &c_opts,
        )
        .unwrap();
    assert_eq!(core_rep.rtos_kind.as_deref(), Some("rtx5"));
    let core_bytes = fs::read(&core_rep.file).unwrap();
    assert_eq!(&core_bytes[0..4], b"\x7fELF");
    assert_eq!(core_bytes[16], 4); // ET_CORE
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&core_rep.manifest_file).unwrap()).unwrap();
    assert_eq!(manifest["rtos_kind"], "rtx5");
    assert_eq!(manifest["rtos"]["rtos_kind"], "rtx5");
    assert!(manifest["rtos"]["tasks"].as_array().unwrap().len() >= 3);
    assert_eq!(manifest["stop_id"], diag.stop_id.get());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn threadx_daemon_tasks_and_diagnose_honest_watermark() {
    let elf_path = fixture("threadx_fixture.axf");
    let elf = load_elf_file(Path::new(&elf_path)).unwrap();
    let tcb = elf
        .struct_layout(&["TX_THREAD", "TX_THREAD_STRUCT"])
        .unwrap();
    let dir = temp_dir("tx-diag");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-tx-diag";
    let c_opts = opts(session, Some(elf_path.clone()));
    daemon.connect(BackendKind::Fake, &c_opts).unwrap();

    let created_sym = elf.find_symbol("_tx_thread_created_ptr").unwrap().address;
    let cur_sym = elf.find_symbol("_tx_thread_current_ptr").unwrap().address;
    let tcbs = [0x2000_2000u32, 0x2000_2200, 0x2000_2400];
    let stacks = [
        (0x2000_4000u32, 1024u32),
        (0x2000_5000, 2048),
        (0x2000_6000, 1024),
    ];
    let names = ["SensorTask", "WorkerTask", "FaultTask"];
    let prios = [10u32, 5, 15];
    let states = [0u32, 4, 6];

    for i in 0..3 {
        let (sb, sz) = stacks[i];
        set_mem_bytes(&mut daemon, session, sb, &vec![0xEFu8; sz as usize]);
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_created_next").unwrap(),
            tcbs[(i + 1) % 3],
        );
        let nptr = 0x2000_0100 + (i as u32) * 32;
        write_cstr(&mut daemon, session, nptr, names[i]);
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_name").unwrap(),
            nptr,
        );
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_priority").unwrap(),
            prios[i],
        );
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_state").unwrap(),
            states[i],
        );
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_stack_start").unwrap(),
            sb,
        );
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_stack_end").unwrap(),
            sb + sz - 1,
        );
        set_mem_u32(
            &mut daemon,
            session,
            tcbs[i] + tcb.member_offset("tx_thread_stack_ptr").unwrap(),
            sb + sz - 256,
        );
    }
    set_mem_u32(&mut daemon, session, created_sym, tcbs[0]);
    set_mem_u32(&mut daemon, session, cur_sym, tcbs[0]);

    let rep = daemon
        .rtos_tasks_with_filter(BackendKind::Fake, false, RtosFilter::ThreadX, &c_opts)
        .unwrap();
    assert!(rep.detected);
    assert_eq!(rep.rtos_kind.as_deref(), Some("threadx"));
    assert_eq!(rep.task_count, 3);
    for t in &rep.tasks {
        assert_eq!(t.stack_free_bytes, None);
        assert!(t.stack_free_note.is_some());
    }

    // Inject fault on PSP inside FaultTask
    let psp = 0x2000_6000 + 360;
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_psp".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(psp),
            ..FakeHookParams::default()
        })
        .unwrap();
    let fdiv_pc = elf.find_symbol("faulty_task_div").unwrap().address & !1;
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "inject_fault".to_owned(),
            session: Some(SessionId::new(session)),
            mode: Some("divzero".to_owned()),
            stacked_pc: Some(fdiv_pc + 4),
            use_psp: Some(true),
            extended_fp: Some(false),
            ..FakeHookParams::default()
        })
        .unwrap();
    let diag = daemon.diagnose(BackendKind::Fake, &c_opts).unwrap();
    assert!(diag.active_fault);
    let d = diag.diagnosis.as_ref().unwrap();
    assert_eq!(d.hypotheses[0].code, "DIVBYZERO");
    let rtos = d.rtos.as_ref().unwrap();
    assert_eq!(rtos.rtos_kind.as_deref(), Some("threadx"));
    assert_eq!(rtos.match_method, "psp_in_task_stack");
    assert_eq!(
        rtos.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    assert_eq!(rtos.fault_task.as_ref().unwrap().stack_free_bytes, None);
    // ThreadX must NOT add RTOS_STACK_LOW hypothesis (stack_free_bytes is None)
    assert!(d.hypotheses.iter().all(|h| h.code != "RTOS_STACK_LOW"));

    // Ensure error code unused warnings avoided by touching codes
    assert_eq!(codes::TARGET_RUNNING, "TARGET_RUNNING");
    let _ = fs::remove_dir_all(&dir);
}
