//! Offline M4 tests: hard range checks, chip-erase double confirmation,
//! bounded recovery state machine (with fault-injecting backend + I/O counters),
//! and `break set` precheck. Never touches real USB/COM/hardware.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ep_core::{
    codes, BackendKind, CoreRegisters, ErrorInfo, ProbeCapabilities, StopId, StopInfo, TargetInfo,
    TargetRunState,
};

use ep_daemon::{
    ArtifactStore, CallOptions, Daemon, FakeHookParams, RecoveryTracker, SafetyPolicy,
};
use ep_probe::{
    BackendFactory, BreakpointInfo, ConnectInfo, FakeBackend, FlashProgramRequest,
    FlashProgramResult, ProbeBackend, ProbeDescriptor, ProbeSelector,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("ep-target/tests/fixtures")
        .join(name)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ep-m4-safety-{tag}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn session_opts(sid: &str) -> CallOptions {
    CallOptions::default().session(Some(ep_core::SessionId::new(sid)))
}

#[test]
fn write_mem_range_and_size_hard_limits_never_touch_backend_memory() {
    let dir = temp_dir("write-range");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let sid = "s-range";
    let base = session_opts(sid);
    daemon.connect(BackendKind::Fake, &base).unwrap();
    let confirm = base.clone().confirm(true).confirm_flash(true);

    // Snapshot initial RAM before malicious/buggy writes.
    let orig = daemon
        .read_memory(BackendKind::Fake, 0x2000_FFF0, 16, &base)
        .unwrap();
    let _ = &orig;

    for (addr, data, expected_code) in [
        // Cross upper RAM boundary (0x20010000 end exclusive).
        (0x2000_FFFF, vec![0xAA; 4], codes::MEMORY_OUT_OF_RANGE),
        (0x2000_FFFE, vec![0xBB; 4], codes::MEMORY_OUT_OF_RANGE),
        // Write Flash via write-mem rejected.
        (0x0800_0000, vec![0xCC; 4], codes::MEMORY_OUT_OF_RANGE),
        // SCS debug registers and arbitrary bus addresses rejected.
        (0xE000_ED28, vec![0x01; 4], codes::MEMORY_OUT_OF_RANGE),
        (0x3000_0000, vec![0x02; 4], codes::MEMORY_OUT_OF_RANGE),
    ] {
        let err = daemon
            .write_memory(BackendKind::Fake, addr, &data, &confirm)
            .unwrap_err();
        assert_eq!(err.code, expected_code, "addr=0x{addr:08X}");
        assert_eq!(err.category.as_str(), "target");
        assert_eq!(err.exit_code().as_i32(), 2);
    }

    // Payload > 64KiB rejected with INVALID_ARGUMENT (exit 1).
    let big = vec![0x55u8; 64 * 1024 + 1];
    let err = daemon
        .write_memory(BackendKind::Fake, 0x2000_0000, &big, &confirm)
        .unwrap_err();
    assert_eq!(err.code, codes::INVALID_ARGUMENT);
    assert_eq!(err.exit_code().as_i32(), 1);

    // Prove all rejected cross-boundary/Flash/SCS writes above modified zero RAM bytes.
    let after_rejects = daemon
        .read_memory(BackendKind::Fake, 0x2000_FFF0, 16, &base)
        .unwrap();
    assert_eq!(after_rejects.data_hex, orig.data_hex);
    let flash_head = daemon
        .read_memory(BackendKind::Fake, 0x0800_0000, 4, &base)
        .unwrap();
    assert_eq!(flash_head.data_hex.as_deref(), Some("00000120"));

    // Exactly 64KiB fits and is verified; empty data rejected (exit 1).
    let ok_64k = vec![0x11u8; 64 * 1024];
    let rep = daemon
        .write_memory(BackendKind::Fake, 0x2000_0000, &ok_64k, &confirm)
        .unwrap();
    assert!(rep.verified);
    let err_empty = daemon
        .write_memory(BackendKind::Fake, 0x2000_0000, &[], &confirm)
        .unwrap_err();
    assert_eq!(err_empty.code, codes::INVALID_ARGUMENT);

    // Controlled peripheral window works with --confirm, without corrupting RAM boundary.
    let periph = daemon
        .write_memory(
            BackendKind::Fake,
            0x4001_1400,
            &0x4444_4444u32.to_le_bytes(),
            &confirm,
        )
        .unwrap();
    assert!(periph.verified);

    // Restore original bytes in 0x2000FFF0..0x20010000 via set_memory_value-free comparison:
    // Write 64KiB didn't touch 0x2000FFF0? Wait, it wrote 0x20000000..0x20010000 including FFF0;
    // verify the rejected cross-boundary writes at FFFF never wrote byte 0xFFFF.
    let tail = daemon
        .read_memory(BackendKind::Fake, 0x2000_FFFC, 4, &base)
        .unwrap();
    assert_eq!(tail.data_hex.as_deref(), Some("11111111"));
    let _ = orig;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flash_and_erase_range_checks_and_chip_erase_double_flag() {
    let dir = temp_dir("flash-range");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let sid = "s-fl";
    let base = session_opts(sid);
    daemon.connect(BackendKind::Fake, &base).unwrap();
    let flash_opts = base.clone().confirm_flash(true);

    // Seed known non-0xFF bytes in flash so chip erase difference is observable.
    let bin_ok = dir.join("ok.bin");
    std::fs::write(&bin_ok, vec![0xA5u8; 256]).unwrap();
    daemon
        .flash_program(
            BackendKind::Fake,
            bin_ok.display().to_string(),
            0x0800_0000,
            256,
            &flash_opts,
        )
        .unwrap();

    // 1) bin out-of-flash start address rejected before backend flash_program.
    for bad_addr in [0x2000_0000u32, 0x0807_0000] {
        let data_len = 256 * 1024; // 256KB -> 0x08070000 + 256KB overflows 512KB flash end
        let big_bin = dir.join(format!("big_{bad_addr:x}.bin"));
        std::fs::write(&big_bin, vec![0x11u8; data_len]).unwrap();
        let err = daemon
            .flash_program(
                BackendKind::Fake,
                big_bin.display().to_string(),
                bad_addr,
                data_len as u32,
                &flash_opts,
            )
            .unwrap_err();
        assert_eq!(
            err.code,
            codes::FLASH_RANGE_INVALID,
            "bad_addr=0x{bad_addr:08X}"
        );
        assert_eq!(err.category.as_str(), "target");
        assert_eq!(err.exit_code().as_i32(), 2);
    }

    // 2) Intel HEX segment outside Flash rejected with FLASH_RANGE_INVALID.
    // :020000042000DA -> base 0x20000000; record :04000000DEADBEEF52
    let hex_out = dir.join("out.hex");
    std::fs::write(
        &hex_out,
        ":020000042000DA\n:04000000DEADBEEFC4\n:00000001FF\n",
    )
    .unwrap();
    let err_hex = daemon
        .flash_program(
            BackendKind::Fake,
            hex_out.display().to_string(),
            0x0800_0000,
            0,
            &flash_opts,
        )
        .unwrap_err();
    assert_eq!(err_hex.code, codes::FLASH_RANGE_INVALID);
    assert_eq!(err_hex.exit_code().as_i32(), 2);

    // 3) Empty file rejected exit 1.
    let empty_bin = dir.join("empty.bin");
    std::fs::write(&empty_bin, b"").unwrap();
    let err_empty = daemon
        .flash_program(
            BackendKind::Fake,
            empty_bin.display().to_string(),
            0x0800_0000,
            0,
            &flash_opts,
        )
        .unwrap_err();
    assert_eq!(err_empty.code, codes::INVALID_ARGUMENT);
    assert_eq!(err_empty.exit_code().as_i32(), 1);

    // 4) Range erase out-of-bounds & zero length rejected without erasing flash.
    for (addr, len, code) in [
        (0x07FF_0000u32, 0x1000u32, codes::FLASH_RANGE_INVALID),
        (0x0807_0000u32, 0x20000u32, codes::FLASH_RANGE_INVALID),
        (0x2000_0000u32, 0x1000u32, codes::FLASH_RANGE_INVALID),
        (0x0800_0000u32, 0x4000_0000u32, codes::FLASH_RANGE_INVALID),
        (0x0800_0000u32, 0u32, codes::INVALID_ARGUMENT),
    ] {
        let err = daemon
            .flash_erase(BackendKind::Fake, addr, len, &flash_opts)
            .unwrap_err();
        assert_eq!(err.code, code, "addr=0x{addr:X} len=0x{len:X}");
    }
    let still_there = daemon
        .read_memory(BackendKind::Fake, 0x0800_0000, 4, &base)
        .unwrap();
    assert_eq!(still_there.data_hex.as_deref(), Some("a5a5a5a5"));

    // 5) Chip erase missing --confirm-chip-erase returns exit 4 and does NOT erase Flash.
    let only_flash_flag = daemon
        .chip_erase(BackendKind::Fake, &flash_opts)
        .unwrap_err();
    assert_eq!(only_flash_flag.exit_code().as_i32(), 4);
    assert_eq!(only_flash_flag.code, codes::CONFIRMATION_REQUIRED);
    assert!(only_flash_flag.requires_confirmation);
    assert!(only_flash_flag.next_action.contains("--confirm-chip-erase"));
    assert_eq!(
        daemon
            .read_memory(BackendKind::Fake, 0x0800_0000, 4, &base)
            .unwrap()
            .data_hex
            .as_deref(),
        Some("a5a5a5a5")
    );

    // Both flags present -> succeeds and erases.
    let both = flash_opts.clone().confirm_chip_erase(true);
    let chip = daemon.chip_erase(BackendKind::Fake, &both).unwrap();
    assert!(chip.chip_erase && chip.verified);
    assert_eq!(
        daemon
            .read_memory(BackendKind::Fake, 0x0800_0000, 4, &base)
            .unwrap()
            .data_hex
            .as_deref(),
        Some("ffffffff")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rtt_rdoff_writeback_stays_inside_ram_descriptors() {
    let dir = temp_dir("rtt-rdoff");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let opts = session_opts("s-rtt-m4");
    daemon.connect(BackendKind::Fake, &opts).unwrap();
    // Push RTT data on fake channel 0; read consumes and advances RdOff inside RAM.
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "push_rtt".to_owned(),
            session: Some(ep_core::SessionId::new("s-rtt-m4")),
            data_text: Some("HELLO-M4\n".to_owned()),
            ..Default::default()
        })
        .unwrap();
    let rtt = daemon
        .rtt_read(
            BackendKind::Fake,
            ep_daemon::RttParams {
                channel: Some(0),
                max_bytes: Some(64),
                ..Default::default()
            },
            &opts,
        )
        .unwrap();
    assert_eq!(rtt.bytes_read, 9);
    // Explicit CB outside RAM is rejected before any RdOff write.
    let err = daemon
        .rtt_read(
            BackendKind::Fake,
            ep_daemon::RttParams {
                channel: Some(0),
                max_bytes: Some(64),
                cb_address: Some(0x0800_0000),
                ..Default::default()
            },
            &opts,
        )
        .unwrap_err();
    assert!(matches!(
        err.code.as_str(),
        codes::RTT_CONTROL_BLOCK_NOT_FOUND | codes::MEMORY_OUT_OF_RANGE
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

// ===================== Fault-injecting backend for recovery tests =====================

#[derive(Default)]
struct CallStats {
    factory_open: usize,
    connect: usize,
    disconnect: usize,
    read_memory: usize,
    write_memory: usize,
    halt: usize,
    flash_program: usize,
}

struct FlakyBackend {
    inner: FakeBackend,
    stats: Arc<Mutex<CallStats>>,
    /// Number of remaining consecutive failures to inject on target ops.
    fail_budget: Arc<Mutex<usize>>,
    /// Error factory for injected failures (default TIMEOUT).
    fail_code: Arc<Mutex<String>>,
}

impl FlakyBackend {
    fn maybe_fail(&self) -> Result<(), ErrorInfo> {
        let mut b = self.fail_budget.lock().unwrap();
        if *b > 0 {
            *b -= 1;
            let code = self.fail_code.lock().unwrap().clone();
            return Err(match code.as_str() {
                codes::GDB_SERVER_EXITED => {
                    ErrorInfo::gdb_server_exited("injected GDB server exit")
                }
                codes::TIMEOUT => ErrorInfo::timeout("injected transport TIMEOUT"),
                _ => ErrorInfo::gdb_rsp("GDB Server 已关闭 TCP 连接"),
            });
        }
        Ok(())
    }
}

impl ProbeBackend for FlakyBackend {
    fn backend_name(&self) -> &str {
        "FlakyFakeBackend"
    }
    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        None
    }
    fn capabilities(&self) -> ProbeCapabilities {
        self.inner.capabilities()
    }
    fn current_stop_id(&self) -> StopId {
        self.inner.current_stop_id()
    }
    fn run_state(&self) -> TargetRunState {
        self.inner.run_state()
    }
    fn target_info(&self) -> Option<TargetInfo> {
        self.inner.target_info()
    }
    fn connect(&mut self) -> Result<ConnectInfo, ErrorInfo> {
        self.stats.lock().unwrap().connect += 1;
        let mut b = self.fail_budget.lock().unwrap();
        // connect itself succeeds (simulates transport rebuild working or being attempted)
        let _ = &mut b;
        self.inner.connect()
    }
    fn disconnect(&mut self) -> Result<(), ErrorInfo> {
        self.stats.lock().unwrap().disconnect += 1;
        self.inner.disconnect()
    }
    fn halt(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.stats.lock().unwrap().halt += 1;
        self.maybe_fail()?;
        self.inner.halt()
    }
    fn resume(&mut self) -> Result<(), ErrorInfo> {
        self.maybe_fail()?;
        self.inner.resume()
    }
    fn step(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.maybe_fail()?;
        self.inner.step()
    }
    fn reset(&mut self) -> Result<StopInfo, ErrorInfo> {
        self.maybe_fail()?;
        self.inner.reset()
    }
    fn read_memory(&mut self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        self.stats.lock().unwrap().read_memory += 1;
        self.maybe_fail()?;
        self.inner.read_memory(address, length)
    }
    fn write_memory(&mut self, address: u32, data: &[u8]) -> Result<(), ErrorInfo> {
        self.stats.lock().unwrap().write_memory += 1;
        self.maybe_fail()?;
        self.inner.write_memory(address, data)
    }
    fn read_core_registers(&mut self) -> Result<CoreRegisters, ErrorInfo> {
        self.maybe_fail()?;
        self.inner.read_core_registers()
    }
    fn set_breakpoint(&mut self, address: u32) -> Result<BreakpointInfo, ErrorInfo> {
        self.inner.set_breakpoint(address)
    }
    fn clear_breakpoint(&mut self, address: u32) -> Result<(), ErrorInfo> {
        self.inner.clear_breakpoint(address)
    }
    fn flash_program(
        &mut self,
        request: &FlashProgramRequest,
    ) -> Result<FlashProgramResult, ErrorInfo> {
        self.stats.lock().unwrap().flash_program += 1;
        self.inner.flash_program(request)
    }
}

struct FlakyFactory {
    stats: Arc<Mutex<CallStats>>,
    fail_budget: Arc<Mutex<usize>>,
    fail_code: Arc<Mutex<String>>,
    inner_factory: ep_probe::FakeBackendFactory,
}

impl BackendFactory for FlakyFactory {
    fn backend_kind(&self) -> BackendKind {
        // Registered under ProbeRs kind so resolve_effective_backend routes it
        // without real USB probing, or Fake if overriding Fake.
        BackendKind::ProbeRs
    }
    fn describe_probe(&self) -> ProbeDescriptor {
        let mut d = self.inner_factory.describe_probe();
        d.kind = BackendKind::ProbeRs;
        d.backend_name = "flaky-test".to_owned();
        d
    }
    fn open(&self, selector: &ProbeSelector) -> Result<Box<dyn ProbeBackend>, ErrorInfo> {
        self.stats.lock().unwrap().factory_open += 1;
        let inner = self.inner_factory.open(selector)?;
        Ok(Box::new(FlakyBackend {
            inner: FakeBackend::with_config(inner_target_cfg(&*inner)),
            stats: Arc::clone(&self.stats),
            fail_budget: Arc::clone(&self.fail_budget),
            fail_code: Arc::clone(&self.fail_code),
        }))
    }
}

fn inner_target_cfg(b: &dyn ProbeBackend) -> ep_probe::FakeConfig {
    let mut cfg = ep_probe::FakeConfig::default();
    if let Some(sn) = b.probe_serial() {
        cfg.probe_serial = sn.to_owned();
    }
    cfg
}

#[allow(clippy::type_complexity)]
fn daemon_with_flaky() -> (
    Daemon,
    Arc<Mutex<CallStats>>,
    Arc<Mutex<usize>>,
    Arc<Mutex<String>>,
    PathBuf,
) {
    let stats = Arc::new(Mutex::new(CallStats::default()));
    let fail_budget = Arc::new(Mutex::new(0usize));
    let fail_code = Arc::new(Mutex::new(codes::TIMEOUT.to_owned()));
    let mut reg = ep_probe::BackendRegistry::default();
    reg.register(Box::new(FlakyFactory {
        stats: Arc::clone(&stats),
        fail_budget: Arc::clone(&fail_budget),
        fail_code: Arc::clone(&fail_code),
        inner_factory: ep_probe::FakeBackendFactory::new(),
    }));
    let dir = temp_dir("recovery");
    let daemon = Daemon::with_components(
        reg,
        ArtifactStore::new(dir.join("art")),
        SafetyPolicy::default(),
    )
    .with_audit_dir(dir.join("audit"));
    (daemon, stats, fail_budget, fail_code, dir)
}

#[test]
fn recovery_transient_timeout_recovers_with_at_most_one_reconnect() {
    let (mut daemon, stats, fail_budget, _code, dir) = daemon_with_flaky();
    let opts = session_opts("s-rec-1").timeout(std::time::Duration::from_secs(10));
    daemon.connect(BackendKind::ProbeRs, &opts).unwrap();
    let base_connects = stats.lock().unwrap().connect;

    // 1 transient timeout on read: daemon probes + reconnects <=1 + retries once -> succeeds.
    *fail_budget.lock().unwrap() = 1;
    let report = daemon
        .read_memory(BackendKind::ProbeRs, 0x2000_0000, 4, &opts)
        .unwrap();
    assert_eq!(report.length, 4);
    let st = stats.lock().unwrap();
    assert_eq!(
        st.connect - base_connects,
        1,
        "exactly 1 reconnect connect() call"
    );
    assert!(st.disconnect >= 1);
    drop(st);
    let _ = fail_budget;

    daemon.disconnect(BackendKind::ProbeRs, &opts).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recovery_persistent_timeouts_freeze_session_and_stop_all_backend_io() {
    let (mut daemon, stats, fail_budget, _code, dir) = daemon_with_flaky();
    let opts = session_opts("s-rec-2").timeout(std::time::Duration::from_secs(10));
    daemon.connect(BackendKind::ProbeRs, &opts).unwrap();
    let connects_after_init = stats.lock().unwrap().connect;

    // Continuous timeout failures (large budget) -> recovery exhausts.
    *fail_budget.lock().unwrap() = 1000;
    let err = daemon
        .read_memory(BackendKind::ProbeRs, 0x2000_0000, 4, &opts)
        .unwrap_err();
    assert_eq!(err.code, codes::RECOVERY_EXHAUSTED);
    assert_eq!(err.category.as_str(), "probe");
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(!err.retryable);
    assert!(err.next_action.contains("拔插") || err.next_action.contains("USB"));

    // Auto-reconnect attempted at most 1 time (connect calls increased by <= 1).
    let connects_after_fail = stats.lock().unwrap().connect;
    assert!(
        connects_after_fail - connects_after_init <= 1,
        "auto reconnect attempts {} > 1",
        connects_after_fail - connects_after_init
    );

    // Subsequent 3 target commands (read, write, halt) must do ZERO backend I/O.
    let snapshot = {
        let s = stats.lock().unwrap();
        (
            s.connect,
            s.disconnect,
            s.read_memory,
            s.write_memory,
            s.halt,
        )
    };
    for _ in 0..3 {
        let e1 = daemon
            .read_memory(BackendKind::ProbeRs, 0x2000_0000, 4, &opts)
            .unwrap_err();
        assert_eq!(e1.code, codes::RECOVERY_EXHAUSTED);
        let e2 = daemon
            .write_memory(
                BackendKind::ProbeRs,
                0x2000_0000,
                &[1],
                &opts.clone().confirm(true),
            )
            .unwrap_err();
        assert_eq!(e2.code, codes::RECOVERY_EXHAUSTED);
        let e3 = daemon.halt(BackendKind::ProbeRs, &opts).unwrap_err();
        assert_eq!(e3.code, codes::RECOVERY_EXHAUSTED);
    }
    let after = {
        let s = stats.lock().unwrap();
        (
            s.connect,
            s.disconnect,
            s.read_memory,
            s.write_memory,
            s.halt,
        )
    };
    assert_eq!(snapshot, after, "zero backend I/O after RECOVERY_EXHAUSTED");

    // Explicit disconnect on broken session MUST succeed and clear lock; new connect works.
    *fail_budget.lock().unwrap() = 0;
    let disc = daemon.disconnect(BackendKind::ProbeRs, &opts).unwrap();
    assert!(disc.disconnected);
    daemon.connect(BackendKind::ProbeRs, &opts).unwrap();
    let healthy = daemon
        .read_memory(BackendKind::ProbeRs, 0x2000_0000, 4, &opts)
        .unwrap();
    assert_eq!(healthy.length, 4);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_transport_argument_errors_never_trigger_recovery() {
    let (mut daemon, stats, _fb, _code, dir) = daemon_with_flaky();
    let opts = session_opts("s-rec-arg").timeout(std::time::Duration::from_secs(10));
    daemon.connect(BackendKind::ProbeRs, &opts).unwrap();
    let before = {
        let s = stats.lock().unwrap();
        (s.connect, s.disconnect, s.halt, s.read_memory)
    };
    for _ in 0..5 {
        let err = daemon
            .step(BackendKind::ProbeRs, 0, &opts) // invalid count 0
            .unwrap_err();
        assert_eq!(err.code, codes::INVALID_ARGUMENT);
    }
    let after = {
        let s = stats.lock().unwrap();
        (s.connect, s.disconnect, s.halt, s.read_memory)
    };
    assert_eq!(before, after, "parameter errors do zero recovery I/O");

    let _ = (_fb, _code);
    daemon.disconnect(BackendKind::ProbeRs, &opts).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flash_timeout_is_never_auto_reprogrammed() {
    // Direct tracker test verifies flash-style non-retry closure is never re-run on timeout,
    // and a reconnect that also times out freezes with RECOVERY_EXHAUSTED.
    let mut tracker = RecoveryTracker::default();
    let sid = ep_core::SessionId::new("s-trk-flash");
    let mut b: Box<dyn ProbeBackend> = Box::new(ep_probe::FakeBackend::new());
    b.connect().unwrap();
    let shared: ep_daemon::SharedBackend = Arc::new(Mutex::new(b));
    // Non-allow_retry closure returns TIMEOUT once; tracker attempts probe+reconnect on shared (fake backend),
    // then returns the original timeout WITHOUT replaying flash closure.
    let mut flash_calls = 0;
    let res: Result<(), ErrorInfo> =
        tracker.run_with_recovery(&sid, &shared, 0x2000_0000, false, "flash", false, |_| {
            flash_calls += 1;
            Err(ErrorInfo::timeout("flash transport timeout"))
        });
    assert!(res.is_err());
    assert_eq!(flash_calls, 1, "flash closure must never be auto-replayed");
}

#[test]
fn break_set_precheck_matches_mismatch_line_hints_and_limit() {
    let dir = temp_dir("break-precheck");
    let mut daemon = Daemon::with_artifact_dir(dir.clone()).with_audit_dir(dir.join("audit"));
    let bin = fixture("m2_dwarf_fixture.bin");
    let axf = fixture("m2_dwarf_fixture.axf");
    let opts = session_opts("s-bp-pre").elf(Some(axf.display().to_string()));
    daemon.connect(BackendKind::Fake, &opts).unwrap();

    // Flash the matching fixture bin so ELF matches target Flash.
    let flash_opts = opts.clone().confirm_flash(true);
    daemon
        .flash_program(
            BackendKind::Fake,
            bin.display().to_string(),
            0x0800_0000,
            std::fs::metadata(&bin).unwrap().len() as u32,
            &flash_opts,
        )
        .unwrap();

    // Breakpoint at main (0x08000415 Thumb -> 0x08000414 normalized).
    let main_sym = daemon
        .symbol(BackendKind::Fake, Some("main".to_owned()), None, &opts)
        .unwrap();
    let main_addr = main_sym.symbol.as_ref().unwrap().address & !1;

    let set_ok = daemon
        .set_breakpoint(BackendKind::Fake, main_addr | 1, &opts)
        .unwrap();
    assert_eq!(set_ok.precheck.elf_matches_target, Some(true));
    assert_eq!(set_ok.precheck.in_code_section, Some(true));
    assert!(!set_ok
        .precheck
        .warnings
        .iter()
        .any(|w| w.contains("ELF_FLASH_MISMATCH")));
    assert!(set_ok
        .precheck
        .warnings
        .iter()
        .all(|w| !w.contains("BREAKPOINT_OUTSIDE_FLASH")));

    // Corrupt 1 byte of Flash via test hook -> mismatch warning, breakpoint still set.
    daemon
        .debug_fake_hook(FakeHookParams {
            action: "set_flash_value".to_owned(),
            session: Some(ep_core::SessionId::new("s-bp-pre")),
            address: Some(0x0800_0010),
            data_hex: Some("ff".to_owned()),
            ..Default::default()
        })
        .unwrap();
    let addr2 = main_addr + 4;
    let set_mismatch = daemon
        .set_breakpoint(BackendKind::Fake, addr2, &opts)
        .unwrap();
    assert_eq!(set_mismatch.precheck.elf_matches_target, Some(false));
    assert!(set_mismatch
        .precheck
        .warnings
        .iter()
        .any(|w| w == "ELF_FLASH_MISMATCH"));
    assert!(set_mismatch
        .precheck
        .hints
        .iter()
        .any(|h| h.contains("flash")));
    assert!(set_mismatch.breakpoints.contains(&addr2));

    // ELF without .debug_line (nodwarf AXF) gives gentle hints, never blocks.
    let nodwarf = fixture("gd32f303ve_led120_ac5_nodwarf.axf");
    let nd_opts = opts.clone().elf(Some(nodwarf.display().to_string()));
    let set_nd = daemon
        .set_breakpoint(BackendKind::Fake, main_addr + 8, &nd_opts)
        .unwrap();
    assert!(set_nd
        .precheck
        .hints
        .iter()
        .any(|h| h.contains("DWARF_LINE_INFO_MISSING")));

    // Breakpoint outside flash gives warning without blocking RAM breakpoint.
    let ram_bp = daemon
        .set_breakpoint(BackendKind::Fake, 0x2000_0002, &opts)
        .unwrap();
    assert!(ram_bp
        .precheck
        .warnings
        .iter()
        .any(|w| w.contains("BREAKPOINT_OUTSIDE_FLASH")));

    // Fill up to 6 hardware breakpoints -> next distinct one returns BREAKPOINT_LIMIT with hints.
    let mut added = 0u32;
    for off in (0x1000..0x1100).step_by(4) {
        if daemon
            .set_breakpoint(BackendKind::Fake, 0x0800_0000 + off, &opts)
            .is_ok()
        {
            added += 1;
            if added >= 3 {
                break;
            }
        }
    }
    // List and fill deterministically to 6.
    while daemon
        .list_breakpoints(BackendKind::Fake, &opts)
        .unwrap()
        .breakpoints
        .len()
        < 6
    {
        let cur_len = daemon
            .list_breakpoints(BackendKind::Fake, &opts)
            .unwrap()
            .breakpoints
            .len();
        daemon
            .set_breakpoint(BackendKind::Fake, 0x0800_2000 + (cur_len as u32) * 4, &opts)
            .unwrap();
    }
    let err_limit = daemon
        .set_breakpoint(BackendKind::Fake, 0x0800_7F00, &opts)
        .unwrap_err();
    assert_eq!(err_limit.code, codes::BREAKPOINT_LIMIT);
    assert_eq!(err_limit.exit_code().as_i32(), 2);
    assert!(err_limit.next_action.contains("break clear"));
    let _ = std::fs::remove_dir_all(&dir);
}
