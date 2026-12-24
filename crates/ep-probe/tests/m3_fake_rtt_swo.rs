//! M3 FakeBackend RTT simulation and SWO capability gating unit tests.

use ep_core::{codes, ErrorInfo};
use ep_probe::{FakeBackend, ProbeBackend, RttSource, SwoSource};

#[test]
fn fake_backend_simulates_rtt_ring_and_rdoff_consumption() {
    let mut fake = FakeBackend::new();
    fake.connect().unwrap();

    assert_eq!(fake.push_rtt_data(0, b"hello "), 6);
    assert_eq!(fake.push_rtt_data(0, b"world\n"), 6);

    // Read WrOff from CB + 24 + 12 = CB + 36.
    let cb = FakeBackend::FAKE_RTT_CB_ADDR;
    let wr_bytes = fake.read_memory(cb + 36, 4).unwrap();
    let wr = u32::from_le_bytes([wr_bytes[0], wr_bytes[1], wr_bytes[2], wr_bytes[3]]);
    assert_eq!(wr, 12);

    // Host writes RdOff via write_memory.
    fake.write_memory(cb + 24 + 16, &12u32.to_le_bytes())
        .unwrap();
    let rd_bytes = fake.read_memory(cb + 40, 4).unwrap();
    assert_eq!(
        u32::from_le_bytes([rd_bytes[0], rd_bytes[1], rd_bytes[2], rd_bytes[3]]),
        12
    );

    // Fill buffer to trigger target-side NO_BLOCK_SKIP drop accounting.
    fake.simulate_target_rtt_write(&[b'x'; 2000]);
    assert!(fake.simulated_target_dropped() > 0);
    let warnings = fake.backend_warnings();
    assert!(warnings
        .iter()
        .any(|w| w.contains("simulated_target_dropped")));
}

#[test]
fn swo_capability_false_never_returns_silent_empty_success() {
    let mut fake = FakeBackend::new();
    fake.connect().unwrap();
    assert!(!fake.capabilities().trace.swo_itm);

    let err: ErrorInfo = SwoSource::read_swo(&mut fake).unwrap_err();
    assert_eq!(err.code, codes::UNSUPPORTED_CAPABILITY);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.message.contains("SWO") || err.message.contains("swo_itm"));

    // Trait default method on a custom backend with swo_itm=false also fails closed.
    struct NoSwoBackend(FakeBackend);
    impl ProbeBackend for NoSwoBackend {
        fn backend_name(&self) -> &str {
            "NoSwoBackend"
        }
        fn capabilities(&self) -> ep_core::ProbeCapabilities {
            self.0.capabilities()
        }
        fn current_stop_id(&self) -> ep_core::StopId {
            self.0.current_stop_id()
        }
        fn run_state(&self) -> ep_core::TargetRunState {
            self.0.run_state()
        }
        fn connect(&mut self) -> Result<ep_probe::ConnectInfo, ErrorInfo> {
            self.0.connect()
        }
        fn disconnect(&mut self) -> Result<(), ErrorInfo> {
            self.0.disconnect()
        }
        fn halt(&mut self) -> Result<ep_core::StopInfo, ErrorInfo> {
            self.0.halt()
        }
        fn resume(&mut self) -> Result<(), ErrorInfo> {
            self.0.resume()
        }
        fn step(&mut self) -> Result<ep_core::StopInfo, ErrorInfo> {
            self.0.step()
        }
        fn reset(&mut self) -> Result<ep_core::StopInfo, ErrorInfo> {
            self.0.reset()
        }
        fn read_memory(&mut self, a: u32, l: usize) -> Result<Vec<u8>, ErrorInfo> {
            self.0.read_memory(a, l)
        }
        fn write_memory(&mut self, a: u32, d: &[u8]) -> Result<(), ErrorInfo> {
            self.0.write_memory(a, d)
        }
        fn read_core_registers(&mut self) -> Result<ep_core::CoreRegisters, ErrorInfo> {
            self.0.read_core_registers()
        }
        fn set_breakpoint(&mut self, a: u32) -> Result<ep_probe::BreakpointInfo, ErrorInfo> {
            self.0.set_breakpoint(a)
        }
        fn clear_breakpoint(&mut self, a: u32) -> Result<(), ErrorInfo> {
            self.0.clear_breakpoint(a)
        }
    }
    impl SwoSource for NoSwoBackend {}
    let mut ns = NoSwoBackend(FakeBackend::new());
    let err2 = SwoSource::read_swo(&mut ns).unwrap_err();
    assert_eq!(err2.code, codes::UNSUPPORTED_CAPABILITY);
    assert_eq!(err2.exit_code().as_i32(), 2);
    assert!(err2.message.contains("RTT") && err2.message.contains("UART"));

    // RttSource trait default fails closed with native_rtt_source (host RTT uses RAM scan).
    struct DefaultRtt;
    impl RttSource for DefaultRtt {}
    let rtt_err = DefaultRtt.read_rtt(0).unwrap_err();
    assert_eq!(rtt_err.code, codes::UNSUPPORTED_CAPABILITY);
}
