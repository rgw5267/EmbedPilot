//! Daemon integration tests for RT-Thread and Zephyr providers using FakeBackend (no hardware).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ep_core::{SessionId, TargetRunState};
use ep_daemon::FakeHookParams;
use ep_daemon::{CoreDumpArgs, Daemon};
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
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ep-b2-rtos-{tag}-{}-{seq}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn opts(session: &str, elf: Option<String>) -> ep_daemon::CallOptions {
    ep_daemon::CallOptions::default()
        .session(Some(SessionId::new(session)))
        .elf(elf)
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

fn set_mem_u32(daemon: &mut Daemon, session: &str, addr: u32, val: u32) {
    set_mem_bytes(daemon, session, addr, &val.to_le_bytes());
}

#[test]
fn rtthread_daemon_tasks_diagnose_and_core_manifest() {
    let elf_path = fixture("rtthread_fixture.axf");
    let elf: LoadedElf = load_elf_file(Path::new(&elf_path)).unwrap();
    let dir = temp_dir("rt-diag");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-rt-diag";
    let c_opts = opts(session, Some(elf_path.clone()));
    daemon.connect(ep_core::BackendKind::Fake, &c_opts).unwrap();

    let thread = elf.struct_layout(&["rt_thread"]).unwrap();
    let object = elf.struct_layout(&["rt_object"]).unwrap();
    let info = elf.struct_layout(&["rt_object_information"]).unwrap();
    let cpu = elf.struct_layout(&["rt_cpu"]).unwrap();

    let off_sp = thread.member_offset("sp").unwrap();
    let off_saddr = thread.member_offset("stack_addr").unwrap();
    let off_ssize = thread.member_offset("stack_size").unwrap();
    let off_stat = elf
        .struct_member_offset(&["rt_thread"], "sched_thread_ctx.stat")
        .unwrap();
    let off_prio = elf
        .struct_member_offset(
            &["rt_thread"],
            "sched_thread_ctx.sched_thread_priv.current_priority",
        )
        .unwrap();
    let off_name = object.member_offset("name").unwrap();
    let off_olist = object.member_offset("list").unwrap();

    let container = elf.find_symbol("_object_container").unwrap().address;
    let head = container + info.member_offset("object_list").unwrap();
    let cpu_cur =
        elf.find_symbol("_cpu").unwrap().address + cpu.member_offset("current_thread").unwrap();

    set_mem_u32(
        &mut daemon,
        session,
        container + info.member_offset("type").unwrap(),
        1,
    );

    let specs = [
        (
            "SensorTask",
            0x2000_2000u32,
            0x2000_4000u32,
            1024u32,
            10u8,
            3u8,
        ),
        ("WorkerTask", 0x2000_2400, 0x2000_4800, 2048, 8, 2),
        ("FaultTask", 0x2000_2800, 0x2000_5800, 1024, 12, 4),
    ];
    for (i, &(name, tcb, sb, sz, prio, stat)) in specs.iter().enumerate() {
        let node = tcb + off_olist;
        let prev = if i == 0 {
            head
        } else {
            specs[i - 1].1 + off_olist
        };
        let next = if i + 1 == specs.len() {
            head
        } else {
            specs[i + 1].1 + off_olist
        };
        set_mem_u32(&mut daemon, session, node, next);
        set_mem_u32(&mut daemon, session, node + 4, prev);
        set_mem_bytes(&mut daemon, session, tcb + off_name, &[0u8; 32]);
        let mut nb = [0u8; 32];
        nb[..name.len()].copy_from_slice(name.as_bytes());
        set_mem_bytes(&mut daemon, session, tcb + off_name, &nb);

        set_mem_bytes(&mut daemon, session, tcb + off_prio, &[prio]);
        set_mem_bytes(&mut daemon, session, tcb + off_stat, &[stat]);
        set_mem_u32(&mut daemon, session, tcb + off_saddr, sb);
        set_mem_u32(&mut daemon, session, tcb + off_ssize, sz);
        set_mem_u32(&mut daemon, session, tcb + off_sp, sb + sz - 128);
        for w in 0..(sz / 4) {
            let val = if w < 160 { 0x2323_2323u32 } else { 0x1111_2222 };
            set_mem_u32(&mut daemon, session, sb + w * 4, val);
        }
    }
    set_mem_u32(&mut daemon, session, head, specs[0].1 + off_olist);
    set_mem_u32(&mut daemon, session, head + 4, specs[2].1 + off_olist);
    set_mem_u32(&mut daemon, session, cpu_cur, specs[0].1);

    let rep = daemon
        .rtos_tasks_with_filter(
            ep_core::BackendKind::Fake,
            false,
            RtosFilter::RtThread,
            &c_opts,
        )
        .unwrap();
    assert!(rep.detected);
    assert_eq!(rep.rtos_kind.as_deref(), Some("rtthread"));
    assert_eq!(rep.task_count, 3);
    assert_eq!(
        rep.tasks
            .iter()
            .find(|t| t.name == "WorkerTask")
            .unwrap()
            .stack_free_bytes,
        Some(640)
    );

    // Mismatched filter on RT-Thread firmware -> detected=false, exit 0
    let mis = daemon
        .rtos_tasks_with_filter(
            ep_core::BackendKind::Fake,
            false,
            RtosFilter::Zephyr,
            &c_opts,
        )
        .unwrap();
    assert!(!mis.detected);
    assert_eq!(mis.task_count, 0);

    // Inject PSP fault inside FaultTask stack
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_psp".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(0x2000_5800 + 400),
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

    let diag = daemon
        .diagnose(ep_core::BackendKind::Fake, &c_opts)
        .unwrap();
    assert!(diag.active_fault);
    assert_eq!(diag.state, TargetRunState::Halted);
    assert_eq!(diag.stop_id.get(), fault_stop);
    let d = diag.diagnosis.as_ref().unwrap();
    assert_eq!(d.hypotheses[0].code, "DIVBYZERO");
    let rtos = d.rtos.as_ref().unwrap();
    assert_eq!(rtos.rtos_kind.as_deref(), Some("rtthread"));
    assert_eq!(rtos.match_method, "psp_in_task_stack");
    assert_eq!(rtos.confidence, "high");
    assert_eq!(
        rtos.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    let loc = d
        .fault_location
        .pc_resolution
        .as_ref()
        .and_then(|r| r.location.as_ref())
        .unwrap();
    assert!(loc.file.ends_with("main.c"));

    let core_rep = daemon
        .core_dump(
            ep_core::BackendKind::Fake,
            &CoreDumpArgs {
                out: Some(dir.join("rt.core").to_string_lossy().to_string()),
                ..CoreDumpArgs::default()
            },
            &c_opts,
        )
        .unwrap();
    assert_eq!(core_rep.rtos_kind.as_deref(), Some("rtthread"));
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&core_rep.manifest_file).unwrap()).unwrap();
    assert_eq!(manifest["rtos_kind"], "rtthread");
    assert_eq!(manifest["rtos"]["rtos_kind"], "rtthread");
    assert_eq!(manifest["rtos"]["tasks"].as_array().unwrap().len(), 3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn zephyr_daemon_tasks_diagnose_thread_monitor_requirement_and_core_manifest() {
    let elf_path = fixture("zephyr_fixture.axf");
    let elf = load_elf_file(Path::new(&elf_path)).expect("load zephyr_fixture.axf");
    let dir = temp_dir("zp-diag");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let session = "s-zp-diag";
    let c_opts = opts(session, Some(elf_path.clone()));
    daemon.connect(ep_core::BackendKind::Fake, &c_opts).unwrap();

    let tcb = elf
        .struct_layout(&["k_thread", "struct k_thread"])
        .expect("k_thread layout");
    let kernel = elf
        .struct_layout(&["z_kernel", "struct z_kernel"])
        .expect("z_kernel layout");
    let cpu = elf
        .struct_layout(&["_cpu", "struct _cpu"])
        .expect("_cpu layout");

    let off_next = tcb.member_offset("next_thread").unwrap();
    let off_name = tcb.member_offset("name").unwrap();
    let off_prio = elf
        .struct_member_offset(&["k_thread"], "base.prio")
        .unwrap();
    let off_state = elf
        .struct_member_offset(&["k_thread"], "base.thread_state")
        .unwrap();
    let off_sstart = elf
        .struct_member_offset(&["k_thread"], "stack_info.start")
        .unwrap();
    let off_ssize = elf
        .struct_member_offset(&["k_thread"], "stack_info.size")
        .unwrap();
    let off_psp = elf
        .struct_member_offset(&["k_thread"], "callee_saved.psp")
        .unwrap();

    let kernel_base = elf.find_symbol("_kernel").unwrap().address;
    let threads_head_addr = kernel_base + kernel.member_offset("threads").unwrap();
    let curr_addr =
        kernel_base + kernel.member_offset("cpus").unwrap() + cpu.member_offset("current").unwrap();

    // z_impl_k_thread_stack_space_get is linked because CONFIG_INIT_STACKS=y and THREAD_STACK_INFO=y.
    assert!(elf.find_symbol("z_impl_k_thread_stack_space_get").is_some());

    let specs = [
        (
            "WorkerTask",
            0x2000_2000u32,
            0x2000_4000u32,
            2048u32,
            6i8,
            0x80u8,
        ),
        ("SensorTask", 0x2000_2400, 0x2000_5000, 1024, 8, 0x80),
        ("FaultTask", 0x2000_2800, 0x2000_6000, 1024, 10, 0x02), // _THREAD_PENDING
    ];
    for (i, &(name, tcba, sb, sz, prio, state)) in specs.iter().enumerate() {
        let next = if i + 1 < specs.len() {
            specs[i + 1].1
        } else {
            0
        };
        set_mem_u32(&mut daemon, session, tcba + off_next, next);
        set_mem_bytes(&mut daemon, session, tcba + off_name, &[0u8; 32]);
        let mut nb = [0u8; 32];
        nb[..name.len()].copy_from_slice(name.as_bytes());
        set_mem_bytes(&mut daemon, session, tcba + off_name, &nb);
        set_mem_bytes(&mut daemon, session, tcba + off_prio, &[prio as u8]);
        set_mem_bytes(&mut daemon, session, tcba + off_state, &[state]);
        set_mem_u32(&mut daemon, session, tcba + off_sstart, sb);
        set_mem_u32(&mut daemon, session, tcba + off_ssize, sz);
        set_mem_u32(&mut daemon, session, tcba + off_psp, sb + sz - 128);
        for w in 0..(sz / 4) {
            let val = if w < 200 { 0xAAAA_AAAAu32 } else { 0xDEAD_BEEF };
            set_mem_u32(&mut daemon, session, sb + w * 4, val);
        }
    }
    set_mem_u32(&mut daemon, session, threads_head_addr, specs[0].1);
    set_mem_u32(&mut daemon, session, curr_addr, specs[0].1);

    let auto_rep = daemon
        .rtos_tasks_with_filter(ep_core::BackendKind::Fake, false, RtosFilter::Auto, &c_opts)
        .unwrap();
    assert!(auto_rep.detected);
    assert_eq!(auto_rep.rtos_kind.as_deref(), Some("zephyr"));
    assert_eq!(auto_rep.task_count, 3);

    let worker = auto_rep
        .tasks
        .iter()
        .find(|t| t.name == "WorkerTask")
        .unwrap();
    assert_eq!(worker.priority, 6);
    assert!(worker.is_current);
    assert_eq!(worker.state, "running");
    assert_eq!(worker.stack_size, Some(2048));
    assert_eq!(worker.stack_free_bytes, Some(800));
    assert_eq!(
        worker.stack_high_watermark_method.as_deref(),
        Some("aa_fill_scan")
    );

    let fault = auto_rep
        .tasks
        .iter()
        .find(|t| t.name == "FaultTask")
        .unwrap();
    assert_eq!(fault.state, "blocked");
    assert_eq!(fault.state_raw, Some(0x02));

    // Fault on PSP inside FaultTask stack
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_psp".to_owned(),
            session: Some(SessionId::new(session)),
            address: Some(0x2000_6000 + 384),
            ..FakeHookParams::default()
        })
        .unwrap();
    let fdiv_pc = elf.find_symbol("faulty_task_div").unwrap().address & !1;
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "inject_fault".to_owned(),
            session: Some(SessionId::new(session)),
            mode: Some("divzero".to_owned()),
            stacked_pc: Some(fdiv_pc + 2),
            use_psp: Some(true),
            extended_fp: Some(false),
            ..FakeHookParams::default()
        })
        .unwrap();

    let diag = daemon
        .diagnose(ep_core::BackendKind::Fake, &c_opts)
        .unwrap();
    assert!(diag.active_fault);
    let d = diag.diagnosis.as_ref().unwrap();
    assert_eq!(d.hypotheses[0].code, "DIVBYZERO");
    let rtos = d.rtos.as_ref().unwrap();
    assert_eq!(rtos.rtos_kind.as_deref(), Some("zephyr"));
    assert_eq!(rtos.match_method, "psp_in_task_stack");
    assert_eq!(
        rtos.fault_task.as_ref().map(|t| t.name.as_str()),
        Some("FaultTask")
    );
    let loc = d
        .fault_location
        .pc_resolution
        .as_ref()
        .and_then(|r| r.location.as_ref())
        .unwrap();
    assert!(loc.file.ends_with("main.c"), "loc={loc:?}");

    let core_rep = daemon
        .core_dump(
            ep_core::BackendKind::Fake,
            &CoreDumpArgs {
                out: Some(dir.join("zp.core").to_string_lossy().to_string()),
                ..CoreDumpArgs::default()
            },
            &c_opts,
        )
        .unwrap();
    assert_eq!(core_rep.rtos_kind.as_deref(), Some("zephyr"));
    let manifest: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&core_rep.manifest_file).unwrap()).unwrap();
    assert_eq!(manifest["rtos_kind"], "zephyr");
    assert_eq!(manifest["rtos"]["rtos_kind"], "zephyr");

    let _ = fs::remove_dir_all(&dir);
}
