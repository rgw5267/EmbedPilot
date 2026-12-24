//! M2 daemon integration tests: FakeBackend fault injection through the
//! daemon facade, ELF/DWARF/SVD analysis, evidence packaging, mixed-stop-state
//! rejection and periph decoding. All tests are fully offline.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ep_core::{
    codes, BackendKind, ErrorCategory, ErrorInfo, EvidenceData, SessionId, TargetRunState,
};
use ep_daemon::{CallOptions, Daemon, FakeHookParams};
use ep_target::load_elf_file;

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
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "embedpilot-m2-{tag}-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn session_opts(session: &str, elf: Option<String>, svd: Option<String>) -> CallOptions {
    CallOptions::default()
        .session(Some(SessionId::new(session)))
        .elf(elf)
        .svd(svd)
        .depth(Some(3))
}

fn hook_inject(
    daemon: &mut Daemon,
    session: &str,
    mode: &str,
    stacked_pc: u32,
    stacked_lr: u32,
) -> u64 {
    let params = FakeHookParams {
        action: "inject_fault".to_owned(),
        session: Some(SessionId::new(session)),
        mode: Some(mode.to_owned()),
        stacked_pc: Some(stacked_pc),
        stacked_lr: Some(stacked_lr),
        ..FakeHookParams::default()
    };
    let value = daemon.debug_fake_hook(params).unwrap();
    value["stop_id"].as_u64().expect("stop_id in hook result")
}

fn assert_mixed_stop_state(err: &ErrorInfo) {
    assert_eq!(err.code, codes::MIXED_STOP_STATE, "err={err:?}");
    assert_eq!(err.category, ErrorCategory::Target);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.retryable);
    assert!(
        err.message.contains("stop_id_before=") && err.message.contains("stop_id_after="),
        "message should include before/after: {}",
        err.message
    );
    assert!(err.next_action.contains("halt"));
}

#[test]
fn fake_divzero_fault_diagnose_and_state_share_one_stop_id() {
    let mut daemon = Daemon::new();
    let elf_path = fixture("m2_dwarf_fixture.axf");
    let svd_path = fixture("GD32F30x_HD.svd");
    let opts = session_opts("s-divzero", Some(elf_path.clone()), Some(svd_path.clone()));
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    let elf = load_elf_file(Path::new(&elf_path)).unwrap();
    let trigger = elf.find_symbol("trigger_hardfault").unwrap().address & !1;
    let main = elf.find_symbol("main").unwrap().address & !1;
    let stacked_pc = trigger + 0x1C;
    let stacked_lr = main + 0x10;

    let hook_stop_id = {
        let params = FakeHookParams {
            action: "inject_fault".to_owned(),
            session: Some(SessionId::new("s-divzero")),
            mode: Some("divzero".to_owned()),
            stacked_pc: Some(stacked_pc | 1),
            stacked_lr: Some(stacked_lr | 1),
            ccr: Some(0x0000_0010),
            cpacr: Some(0x00F0_0000),
            shcsr: Some(0x0007_0000),
            ..FakeHookParams::default()
        };
        let value = daemon.debug_fake_hook(params).unwrap();
        assert_eq!(value["reason"], "hard_fault");
        value["stop_id"].as_u64().unwrap()
    };

    let diag = daemon.diagnose(BackendKind::Fake, &opts).unwrap();
    assert_eq!(diag.stop_id.get(), hook_stop_id);
    assert_eq!(diag.evidence.stop_id, diag.stop_id);
    assert_eq!(diag.state, TargetRunState::Halted);
    assert_eq!(diag.run_state, TargetRunState::Halted);
    assert!(diag.fault_detected && diag.active_fault);
    assert_eq!(diag.fault_registers.cfsr, 0x0200_0000);
    assert_eq!(diag.fault_registers.hfsr, 0x4000_0000);
    assert!(diag.exception_frame.is_some());
    assert_eq!(diag.pc, Some(0x0800_0500));
    assert!(diag.note.contains("HardFault"));
    assert!(diag
        .elf_path
        .as_deref()
        .is_some_and(|p| p.ends_with("m2_dwarf_fixture.axf")));
    assert!(diag
        .svd_path
        .as_deref()
        .is_some_and(|p| p.ends_with("GD32F30x_HD.svd")));
    assert!(diag.elf_check.is_some());

    let diagnosis = diag.diagnosis.as_ref().expect("diagnosis");
    assert!(diagnosis.active_fault);
    assert_eq!(diagnosis.exception.number, 3);
    assert_eq!(diagnosis.exception.name, "HardFault");
    assert!(diagnosis
        .fault_registers
        .decoded_bits
        .iter()
        .any(|b| b.name == "DIVBYZERO"));
    let frame = diagnosis.exception_frame.as_ref().expect("diagnosis frame");
    assert_eq!(frame.frame_type, "basic");
    assert_eq!(frame.exc_return, Some(0xFFFF_FFF9));
    assert_eq!(frame.frame.pc, stacked_pc | 1);
    assert_eq!(diagnosis.fault_location.stacked_pc, Some(stacked_pc | 1));
    assert_eq!(diagnosis.fault_location.caller_lr, Some(stacked_lr | 1));
    let pc_res = diagnosis
        .fault_location
        .pc_resolution
        .as_ref()
        .expect("pc resolution");
    assert_eq!(pc_res.function.as_deref(), Some("trigger_hardfault"));
    let loc = pc_res.location.as_ref().expect("source location");
    assert!(loc.file.ends_with("main.c"));
    assert!((40..=54).contains(&loc.line), "line={}", loc.line);

    assert!(!diagnosis.hypotheses.is_empty());
    assert!(diagnosis.hypotheses.len() <= 3);
    let top = &diagnosis.hypotheses[0];
    assert_eq!(top.rank, 1);
    assert_eq!(top.code, "DIVBYZERO");
    assert_eq!(top.confidence, ep_core::Confidence::High);
    assert!(top.next_action.command.contains("state"));
    assert!(!top.supporting_evidence.is_empty());

    assert!(!diagnosis.stack_trace.frames.is_empty());
    let trace0 = &diagnosis.stack_trace.frames[0];
    assert_eq!(trace0.function.as_deref(), Some("trigger_hardfault"));
    assert_eq!(trace0.pc, stacked_pc);

    // `state` under the same stop_id exposes the compact fault summary + locals.
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.stop_id, diag.stop_id);
    assert_eq!(state.evidence.stop_id, diag.stop_id);
    assert_eq!(state.state, TargetRunState::Halted);
    assert_eq!(state.run_state, TargetRunState::Halted);
    let regs = state.registers.as_ref().expect("registers");
    assert_eq!(regs.pc, 0x0800_0500);
    assert_eq!(regs.lr, 0xFFFF_FFF9);
    let fault_regs = state.fault_registers.as_ref().expect("fault regs");
    assert_eq!(fault_regs.cfsr, 0x0200_0000);
    let summary = state.fault_summary.as_ref().expect("fault summary");
    assert_eq!(summary.stop_id, state.stop_id);
    assert!(summary.active_fault);
    assert_eq!(summary.exception_name, "HardFault");
    assert_eq!(summary.top_hypothesis_code.as_deref(), Some("DIVBYZERO"));
    assert_eq!(summary.hypotheses_count, diagnosis.hypotheses.len());
    assert!(state.stack_trace.is_some());
    assert!(
        !state.locals.is_empty(),
        "expected locals for trigger_hardfault, got {:?}",
        state.locals
    );
    let local_names: Vec<_> = state.locals.iter().map(|v| v.name.as_str()).collect();
    assert!(
        local_names.contains(&"denominator") || local_names.contains(&"numerator"),
        "unexpected locals: {local_names:?}"
    );
    assert!(state.elf_check.is_some());
    assert!(state.pc_resolution.is_some());
}

#[test]
fn precise_bus_error_bfar_svd_flash_match_and_mismatch() {
    let artifacts = temp_dir("artifacts");
    let mut daemon = Daemon::with_artifact_dir(artifacts.clone());
    let elf_path = fixture("m2_dwarf_fixture.axf");
    let bin_path = fixture("m2_dwarf_fixture.bin");
    let svd_path = fixture("GD32F30x_HD.svd");
    let opts = session_opts("s-bus", Some(elf_path.clone()), Some(svd_path.clone()));
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Program the fixture .bin into fake flash so ELF↔Flash comparison matches.
    let bin = fs::read(&bin_path).unwrap();
    let flash_opts = opts.clone().confirm_flash(true);
    let flash = daemon
        .flash_program(
            BackendKind::Fake,
            bin_path.clone(),
            0x0800_0000,
            bin.len() as u32,
            &flash_opts,
        )
        .unwrap();
    assert!(flash.verified);
    assert_eq!(flash.bytes_written, bin.len());

    let sym = daemon
        .symbol(
            BackendKind::Fake,
            Some("trigger_hardfault".to_owned()),
            None,
            &opts,
        )
        .unwrap();
    assert_eq!(sym.session_id, Some(SessionId::new("s-bus")));
    let stop_before = sym.stop_id.expect("symbol stop_id");
    assert_eq!(sym.query, "name:trigger_hardfault");
    assert_eq!(sym.function.as_deref(), Some("trigger_hardfault"));
    assert!(sym.line_info_available);
    assert_eq!(sym.location.as_ref().unwrap().line, 39);
    assert!(sym.symbol.is_some());
    let check = sym.elf_check.as_ref().expect("symbol elf_check");
    assert!(check.elf_matches_target, "check={check:?}");
    assert_eq!(check.mismatches_count, 0);
    assert!(!sym
        .warnings
        .iter()
        .any(|w| w.contains("ELF_TARGET_MISMATCH")));

    // Address query inside trigger_hardfault.
    let elf = load_elf_file(Path::new(&elf_path)).unwrap();
    let trigger = elf.find_symbol("trigger_hardfault").unwrap().address & !1;
    let main = elf.find_symbol("main").unwrap().address & !1;
    let by_addr = daemon
        .symbol(BackendKind::Fake, None, Some(trigger + 6), &opts)
        .unwrap();
    assert_eq!(by_addr.query, format!("address:0x{:08X}", trigger + 6));
    assert_eq!(by_addr.function.as_deref(), Some("trigger_hardfault"));
    assert_eq!(by_addr.symbol_offset, Some(6));
    assert_eq!(by_addr.stop_id, sym.stop_id);

    // Inject a precise bus error whose BFAR points at GPIOD.OCTL (0x4001140C).
    let stacked_pc = trigger + 0x38;
    let stacked_lr = main + 0x10;
    let params = FakeHookParams {
        action: "inject_fault".to_owned(),
        session: Some(SessionId::new("s-bus")),
        mode: Some("preciserr_bfar".to_owned()),
        stacked_pc: Some(stacked_pc | 1),
        stacked_lr: Some(stacked_lr | 1),
        bfar: Some(0x4001_140C),
        ..FakeHookParams::default()
    };
    let hook = daemon.debug_fake_hook(params).unwrap();
    let fault_stop_id = hook["stop_id"].as_u64().unwrap();
    assert!(fault_stop_id > stop_before.get());

    let diag = daemon.diagnose(BackendKind::Fake, &opts).unwrap();
    assert_eq!(diag.stop_id.get(), fault_stop_id);
    assert_eq!(diag.evidence.stop_id, diag.stop_id);
    assert!(diag.fault_detected && diag.active_fault);
    assert_eq!(diag.fault_registers.cfsr, 0x0000_8200);
    assert_eq!(diag.fault_registers.bfar, 0x4001_140C);
    let elf_check = diag.elf_check.as_ref().expect("diagnose elf_check");
    assert!(elf_check.elf_matches_target);
    let diagnosis = diag.diagnosis.as_ref().unwrap();
    assert!(diagnosis.fault_registers.bfar_valid);
    let hit = diagnosis
        .fault_location
        .bfar_svd
        .as_ref()
        .expect("BFAR SVD hit");
    assert_eq!(hit.peripheral, "GPIOD");
    assert_eq!(hit.register.as_deref(), Some("OCTL"));
    assert_eq!(hit.register_address, Some(0x4001_140C));
    let top = &diagnosis.hypotheses[0];
    assert_eq!(top.code, "PRECISERR_BFARVALID");
    assert!(top.next_action.command.contains("read-mem"));
    assert!(top.next_action.command.contains("0x4001140C"));
    let pc_res = diagnosis.fault_location.pc_resolution.as_ref().unwrap();
    assert_eq!(pc_res.function.as_deref(), Some("trigger_hardfault"));
    let line = pc_res.location.as_ref().unwrap().line;
    assert!((44..=49).contains(&line), "unexpected fault line {line}");

    // Corrupt one flash byte (L3 write with --confirm-flash) -> mismatch detected.
    daemon
        .debug_fake_hook(ep_daemon::FakeHookParams {
            action: "set_flash_value".to_owned(),
            session: Some(SessionId::new("s-bus")),
            address: Some(0x0800_0010),
            data_hex: Some("ff".to_owned()),
            ..Default::default()
        })
        .unwrap();
    let state = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(state.stop_id.get(), fault_stop_id);
    let state_check = state.elf_check.as_ref().expect("state elf_check");
    assert!(!state_check.elf_matches_target);
    assert_eq!(state_check.mismatches_count, 1);
    let first = state_check.first_mismatch.as_ref().expect("first mismatch");
    assert_eq!(first.address, 0x0800_0010);
    assert!(state
        .warnings
        .iter()
        .any(|w| w.contains("ELF_TARGET_MISMATCH")));

    let sym_after = daemon
        .symbol(BackendKind::Fake, Some("main".to_owned()), None, &opts)
        .unwrap();
    assert_eq!(sym_after.stop_id, Some(state.stop_id));
    assert!(!sym_after.elf_check.as_ref().unwrap().elf_matches_target);

    let _ = fs::remove_dir_all(&artifacts);
}

#[test]
fn running_state_and_mixed_stop_state_handling() {
    let mut daemon = Daemon::new();
    let opts = session_opts(
        "s-mix",
        Some(fixture("m2_dwarf_fixture.axf")),
        Some(fixture("GD32F30x_HD.svd")),
    );
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Running target: structured running state, null registers, explicit warning.
    let halt_before = daemon.state(BackendKind::Fake, &opts).unwrap();
    let halted_stop = halt_before.stop_id;
    daemon.resume(BackendKind::Fake, &opts).unwrap();
    let running = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert_eq!(running.state, TargetRunState::Running);
    assert_eq!(running.run_state, TargetRunState::Running);
    assert_eq!(running.stop_id, halted_stop);
    assert!(running.registers.is_none());
    assert!(running.fault_registers.is_none());
    assert!(running.exception_frame.is_none());
    assert!(running.stack_trace.is_none());
    assert!(running.fault_summary.is_none());
    assert!(running.breakpoints.is_empty());
    assert!(running
        .warnings
        .iter()
        .any(|w| w.contains("目标运行中") && w.contains("halt")));
    assert_eq!(running.evidence.stop_id, halted_stop);
    assert_eq!(
        running.evidence.data,
        EvidenceData::Inline(serde_json::json!({
            "state": "running",
            "run_state": "running",
            "stop_id": halted_stop.get(),
            "registers": null,
            "warnings": ["目标运行中，读取完整现场请先 halt"],
        }))
    );

    // diagnose / periph refuse to run while target is running.
    let err = daemon.diagnose(BackendKind::Fake, &opts).unwrap_err();
    assert_eq!(err.code, codes::TARGET_RUNNING);
    assert_eq!(err.exit_code().as_i32(), 2);
    let err = daemon
        .periph_read(BackendKind::Fake, "GPIOD", Some("CTL0"), &opts)
        .unwrap_err();
    assert_eq!(err.code, codes::TARGET_RUNNING);
    assert_eq!(err.exit_code().as_i32(), 2);

    let halted = daemon.halt(BackendKind::Fake, &opts).unwrap();
    assert_eq!(halted.state, TargetRunState::Halted);
    assert_eq!(halted.stop_id.get(), halted_stop.get() + 1);
    let restored = daemon.state(BackendKind::Fake, &opts).unwrap();
    assert!(restored.registers.is_some());

    // Bump stop_id after 1 backend read -> state rejects mixed snapshot.
    let arm = |daemon: &mut Daemon, action: &str| {
        daemon
            .debug_fake_hook(FakeHookParams {
                action: action.to_owned(),
                session: Some(SessionId::new("s-mix")),
                reads: Some(1),
                ..FakeHookParams::default()
            })
            .unwrap();
    };
    arm(&mut daemon, "bump_stop_id_after_reads");
    let err = daemon.state(BackendKind::Fake, &opts).unwrap_err();
    assert_mixed_stop_state(&err);
    assert!(daemon.state(BackendKind::Fake, &opts).is_ok());

    arm(&mut daemon, "bump_stop_id_after_reads");
    let err = daemon.diagnose(BackendKind::Fake, &opts).unwrap_err();
    assert_mixed_stop_state(&err);

    arm(&mut daemon, "bump_stop_id_after_reads");
    let err = daemon
        .periph_read(BackendKind::Fake, "GPIOD", Some("CTL0"), &opts)
        .unwrap_err();
    assert_mixed_stop_state(&err);

    arm(&mut daemon, "bump_stop_id_after_reads");
    let err = daemon
        .symbol(BackendKind::Fake, Some("main".to_owned()), None, &opts)
        .unwrap_err();
    assert_mixed_stop_state(&err);

    // Target resumes mid-read -> mixed-state with run-state change note.
    arm(&mut daemon, "resume_after_reads");
    let err = daemon.state(BackendKind::Fake, &opts).unwrap_err();
    assert_mixed_stop_state(&err);
    assert!(
        err.message.contains("目标运行状态也发生变化"),
        "message={}",
        err.message
    );
    // Halt again so the session is left in a clean halted state.
    daemon.halt(BackendKind::Fake, &opts).unwrap();
    assert!(daemon.state(BackendKind::Fake, &opts).is_ok());
}

#[test]
fn periph_read_decodes_online_and_large_evidence_becomes_artifact() {
    let artifacts = temp_dir("periph-artifacts");
    let mut daemon = Daemon::with_artifact_dir(artifacts.clone());
    let svd_path = fixture("GD32F30x_HD.svd");
    let opts = session_opts("s-periph", None, Some(svd_path.clone()));
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Write GPIOD.CTL0 = 0x44444444 into fake peripheral memory (L2 -> --confirm).
    daemon
        .write_memory(
            BackendKind::Fake,
            0x4001_1400,
            &0x4444_4444u32.to_le_bytes(),
            &opts.clone().confirm(true),
        )
        .unwrap();

    let report = daemon
        .periph_read(BackendKind::Fake, "GPIOD", Some("CTL0"), &opts)
        .unwrap();
    assert_eq!(report.session_id, Some(SessionId::new("s-periph")));
    let stop_id = report.stop_id.expect("stop_id");
    assert_eq!(
        report.evidence.as_ref().unwrap().stop_id.get(),
        stop_id.get()
    );
    assert_eq!(report.peripheral, "GPIOD");
    assert_eq!(report.base_address, 0x4001_1400);
    assert_eq!(report.registers.len(), 1);
    let reg = &report.registers[0];
    assert_eq!(reg.name, "CTL0");
    assert_eq!(reg.address, 0x4001_1400);
    assert_eq!(reg.address_offset, 0);
    assert_eq!(reg.raw_value, Some(0x4444_4444));
    assert_eq!(reg.raw_hex.as_deref(), Some("0x44444444"));
    assert!(reg.read_error.is_none());
    let decoded = reg.decoded.as_ref().expect("decoded");
    assert_eq!(decoded.fields.len(), 16);
    let field = |name: &str| {
        decoded
            .fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("missing field {name}"))
    };
    assert_eq!(field("MD0").value, 0);
    assert_eq!(field("CTL0").value, 1);
    assert_eq!(field("CTL7").value, 1);
    assert_eq!((field("CTL7").bit_offset, field("CTL7").bit_width), (30, 2));

    // Without --register: reads all 8 registers of GPIOD under the same stop_id.
    let all = daemon
        .periph_read(BackendKind::Fake, "GPIOD", None, &opts)
        .unwrap();
    assert_eq!(all.stop_id, report.stop_id);
    assert_eq!(all.registers.len(), 8);
    assert!(all.registers.iter().all(|r| r.decoded.is_some()));
    assert_eq!(all.registers[0].raw_value, Some(0x4444_4444));
    assert_eq!(all.registers[1].raw_value, Some(0));

    // Unknown peripheral / register are structured errors (exit 2).
    let err = daemon
        .periph_read(BackendKind::Fake, "NOPE", None, &opts)
        .unwrap_err();
    assert_eq!(err.code, codes::PERIPHERAL_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);
    let err = daemon
        .periph_read(BackendKind::Fake, "GPIOD", Some("NOPE"), &opts)
        .unwrap_err();
    assert_eq!(err.code, codes::REGISTER_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);

    // Invalid SVD path -> SVD_NOT_FOUND (exit 2).
    let bad_svd_opts = opts
        .clone()
        .svd(Some("Z:/definitely/not/a/file.svd".to_owned()));
    let err = daemon
        .periph_read(BackendKind::Fake, "GPIOD", Some("CTL0"), &bad_svd_opts)
        .unwrap_err();
    assert_eq!(err.code, codes::SVD_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);
    daemon.disconnect(BackendKind::Fake, &opts).unwrap();

    // Synthetic SVD with 40 registers x 40 fields: truncation to 32 + artifact evidence.
    let big_dir = temp_dir("big-svd");
    let mut xml = String::from(
        r#"<device><name>BIGDEV</name><peripherals><peripheral><name>BIG</name><baseAddress>0x40000000</baseAddress><registers>"#,
    );
    for r in 0..40 {
        xml.push_str(&format!(
            "<register><name>R{r}</name><addressOffset>0x{:X}</addressOffset><size>32</size><fields>",
            r * 4
        ));
        for f in 0..40 {
            xml.push_str(&format!(
                "<field><name>R{r}_F{f}</name><bitOffset>{}</bitOffset><bitWidth>1</bitWidth><description>register {r} field {f} description padding</description></field>",
                f % 32
            ));
        }
        xml.push_str("</fields></register>");
    }
    xml.push_str("</registers></peripheral></peripherals></device>");
    let big_svd = big_dir.join("big.svd");
    fs::write(&big_svd, xml).unwrap();
    let big_opts = session_opts("s-big", None, Some(big_svd.display().to_string()));
    daemon.connect(BackendKind::Fake, &big_opts).unwrap();
    let big = daemon
        .periph_read(BackendKind::Fake, "BIG", None, &big_opts)
        .unwrap();
    assert_eq!(big.registers.len(), 32);
    assert_eq!(big.registers[0].name, "R0");
    assert!(big
        .warnings
        .iter()
        .any(|w| w.contains("32") && w.contains("截断")));
    let evidence = big.evidence.as_ref().expect("evidence");
    let artifact = match &evidence.data {
        EvidenceData::Artifact(artifact) => artifact,
        other => panic!("expected artifact evidence for large payload, got {other:?}"),
    };
    assert!(!artifact.summary.is_empty());
    assert!(!artifact.file.is_empty());
    assert!(Path::new(&artifact.file).is_file());
    let serialized = serde_json::to_value(evidence).unwrap();
    assert!(serialized["data"]["artifact_id"].is_string());
    assert!(serialized["data"]["summary"].is_string());
    assert!(serialized["data"]["file"].is_string());

    let _ = fs::remove_dir_all(&artifacts);
    let _ = fs::remove_dir_all(&big_dir);
}

#[test]
fn symbol_and_artifact_validation_errors_are_structured() {
    let mut daemon = Daemon::new();
    let valid_elf = fixture("m2_dwarf_fixture.axf");
    let opts = session_opts("s-val", Some(valid_elf.clone()), None);
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Both / neither name+address -> INVALID_ARGUMENT exit 1.
    let err = daemon
        .symbol(
            BackendKind::Fake,
            Some("main".to_owned()),
            Some(0x0800_0000),
            &opts,
        )
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_ARGUMENT);
    assert_eq!(err.exit_code().as_i32(), 1);
    let err = daemon
        .symbol(BackendKind::Fake, None, None, &opts)
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_ARGUMENT);
    assert_eq!(err.exit_code().as_i32(), 1);

    // Missing symbol -> SYMBOL_NOT_FOUND exit 2.
    let err = daemon
        .symbol(
            BackendKind::Fake,
            Some("no_such_symbol_xyz".to_owned()),
            None,
            &opts,
        )
        .unwrap_err();
    assert_eq!(err.code, codes::SYMBOL_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);

    // Invalid ELF path -> INVALID_FIRMWARE exit 2 on load.
    let bad_elf_opts = opts.clone().elf(Some("Z:/no/such/firmware.axf".to_owned()));
    let err = daemon.state(BackendKind::Fake, &bad_elf_opts).unwrap_err();
    assert_eq!(err.code, codes::INVALID_FIRMWARE);
    assert_eq!(err.exit_code().as_i32(), 2);

    let wrong_ext_dir = temp_dir("bad-ext");
    let wrong_ext = wrong_ext_dir.join("firmware.txt");
    fs::write(&wrong_ext, b"not an elf").unwrap();
    let err = daemon
        .state(
            BackendKind::Fake,
            &opts.clone().elf(Some(wrong_ext.display().to_string())),
        )
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_FIRMWARE);
    assert_eq!(err.exit_code().as_i32(), 2);

    let garbage = wrong_ext_dir.join("garbage.axf");
    fs::write(&garbage, b"still not an elf").unwrap();
    let err = daemon
        .state(
            BackendKind::Fake,
            &opts.clone().elf(Some(garbage.display().to_string())),
        )
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_FIRMWARE);
    assert_eq!(err.exit_code().as_i32(), 2);

    // Symbol without --elf -> INVALID_ARGUMENT exit 1.
    daemon.disconnect(BackendKind::Fake, &opts).unwrap();
    let no_elf_opts = session_opts("s-no-elf", None, None);
    daemon.connect(BackendKind::Fake, &no_elf_opts).unwrap();
    let err = daemon
        .symbol(
            BackendKind::Fake,
            Some("main".to_owned()),
            None,
            &no_elf_opts,
        )
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_ARGUMENT);
    assert_eq!(err.exit_code().as_i32(), 1);

    let _ = fs::remove_dir_all(&wrong_ext_dir);
}

// Keep the unused helper referenced in case future tests need custom injection.
#[allow(dead_code)]
fn _unused_hook_inject(daemon: &mut Daemon, session: &str) -> u64 {
    hook_inject(daemon, session, "divzero", 0x0800_02D0, 0x0800_022D)
}
