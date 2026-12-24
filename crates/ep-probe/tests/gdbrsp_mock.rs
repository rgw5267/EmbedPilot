mod support;

use std::time::{Duration, Instant};

use ep_core::{codes, ErrorCategory};
use ep_probe::{GdbBreakKind, GdbRspClient};
use support::{MockGdbServer, MockLog, MockServerConfig};

fn connect(server: &MockGdbServer, timeout: Duration) -> GdbRspClient {
    server
        .connect_client(timeout)
        .expect("client should connect to mock GDB server")
}

#[test]
fn framing_checksum_ack_and_qsupported_negotiation() {
    let server = MockGdbServer::start(MockServerConfig::default()).unwrap();
    let mut client = connect(&server, Duration::from_secs(2));

    let supported = client.query_supported().unwrap();
    assert_eq!(supported.packet_size, Some(0x400));
    assert_eq!(client.max_packet_size(), 0x400);
    assert!(supported.has_feature("swbreak+"));
    assert!(supported.has_feature("hwbreak+"));

    let stop = client.query_stop_reply().unwrap();
    assert_eq!(stop.kind, 'T');
    assert_eq!(stop.signal, 0x05);
    assert_eq!(stop.thread_id, Some(1));
    assert!(!stop.stopped_by_breakpoint);

    let actions = client.query_vcont().unwrap();
    assert_eq!(actions, vec!["c", "C", "s", "S"]);

    let log: MockLog = server.log();
    assert!(log.raw_frames.len() >= 3);
    let first = &log.raw_frames[0];
    assert!(first.starts_with("$qSupported"));
    let hash = first
        .rfind('#')
        .expect("frame must carry checksum delimiter");
    let body = &first[1..hash];
    let expected = GdbRspClient::checksum(body.as_bytes());
    assert_eq!(&first[hash + 1..], format!("{expected:02x}"));
    assert_eq!(log.requests[0].split(':').next(), Some("qSupported"));
    assert!(log.requests.contains(&"?".to_owned()));
    assert!(log.requests.contains(&"vCont?".to_owned()));
}

#[test]
fn nack_and_checksum_mismatch_retransmit_with_bounded_retries() {
    let server = MockGdbServer::start(MockServerConfig {
        nack_requests: 1,
        corrupt_replies: 1,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));

    let supported = client.query_supported().unwrap();
    assert_eq!(supported.packet_size, Some(0x400));
    let log = server.log();
    assert_eq!(log.nacks_sent, 1);
    assert_eq!(log.corrupt_sent, 1);
    assert_eq!(log.nacks_received, 1);
    assert_eq!(
        log.requests.len(),
        1,
        "NACKed frame must not be processed twice"
    );
    assert!(
        log.raw_frames.len() >= 2,
        "expected retransmission on the wire"
    );
    drop(client);

    // Bounded retransmission: NACK every request frame forever.
    let stubborn = MockGdbServer::start(MockServerConfig {
        nack_requests: usize::MAX,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&stubborn, Duration::from_secs(2));
    let err = client.request("?").unwrap_err();
    assert_eq!(err.code, codes::GDB_RSP_ERROR);
    assert_eq!(err.category, ErrorCategory::Probe);
    assert_eq!(err.exit_code().as_i32(), 2);
    let log = stubborn.log();
    assert!(log.nacks_sent >= 2);
    assert!(log.requests.is_empty());
}

#[test]
fn registers_memory_and_register_packets() {
    let server = MockGdbServer::start(
        MockServerConfig::default().with_memory(0x0800_0000, &[0x00, 0x04, 0x00, 0x08]),
    )
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));

    // g: 17 little-endian 32-bit registers; slot 15 is PC (0x08000400).
    let raw = client.read_registers_raw().unwrap();
    assert_eq!(raw.len(), 17 * 4);
    let pc = u32::from_le_bytes(raw[15 * 4..16 * 4].try_into().unwrap());
    assert_eq!(pc, 0x0800_0400);
    let sp = u32::from_le_bytes(raw[13 * 4..14 * 4].try_into().unwrap());
    assert_eq!(sp, 0x2001_0000);

    // G: write all registers back with a new PC.
    let mut modified = raw.clone();
    modified[15 * 4..16 * 4].copy_from_slice(&0x0800_0500u32.to_le_bytes());
    client.write_registers_raw(&modified).unwrap();
    let reread = client.read_registers_raw().unwrap();
    assert_eq!(
        u32::from_le_bytes(reread[15 * 4..16 * 4].try_into().unwrap()),
        0x0800_0500
    );

    // p / P single register (PC is GDB register 0x0f on Cortex-M).
    let pc_bytes = client.read_register(0x0f).unwrap();
    assert_eq!(
        u32::from_le_bytes(pc_bytes[..4].try_into().unwrap()),
        0x0800_0500
    );
    client
        .write_register(0x0f, &0x0800_0600u32.to_le_bytes())
        .unwrap();
    let pc_after = client.read_register(0x0f).unwrap();
    assert_eq!(
        u32::from_le_bytes(pc_after[..4].try_into().unwrap()),
        0x0800_0600
    );

    // m / M memory round-trip.
    assert_eq!(
        client.read_memory(0x0800_0000, 4).unwrap(),
        vec![0x00, 0x04, 0x00, 0x08]
    );
    client
        .write_memory(0x2000_0000, &[0xDE, 0xAD, 0xBE, 0xEF])
        .unwrap();
    assert_eq!(
        client.read_memory(0x2000_0000, 4).unwrap(),
        vec![0xDE, 0xAD, 0xBE, 0xEF]
    );
    // Empty transfers do not hit the wire.
    let before = server.log().requests.len();
    assert!(client.read_memory(0x2000_0000, 0).unwrap().is_empty());
    client.write_memory(0x2000_0000, &[]).unwrap();
    assert_eq!(server.log().requests.len(), before);

    let log = server.log();
    for expected in [
        "g",
        "G",
        "p0f",
        "P0f=",
        "m8000000,4",
        "M20000000,4:deadbeef",
    ] {
        assert!(
            log.requests.iter().any(|req| req.starts_with(expected)),
            "missing request `{expected}` in {:?}",
            log.requests
        );
    }
}

#[test]
fn memory_error_reply_maps_to_target_error() {
    let server = MockGdbServer::start(MockServerConfig {
        memory_error: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));
    let err = client.read_memory(0x2000_0000, 4).unwrap_err();
    assert_eq!(err.code, codes::MEMORY_OUT_OF_RANGE);
    assert_eq!(err.category, ErrorCategory::Target);
    assert_eq!(err.exit_code().as_i32(), 2);
    let err = client.write_memory(0x2000_0000, &[1, 2, 3, 4]).unwrap_err();
    assert_eq!(err.code, codes::MEMORY_OUT_OF_RANGE);
}

#[test]
fn packet_size_negotiation_chunks_large_reads_and_writes() {
    let server = MockGdbServer::start(MockServerConfig {
        packet_size: 64,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));
    let supported = client.query_supported().unwrap();
    assert_eq!(supported.packet_size, Some(64));
    assert_eq!(client.max_packet_size(), 64);

    let payload: Vec<u8> = (0..60).map(|i| (i * 3) as u8).collect();
    client.write_memory(0x2000_0100, &payload).unwrap();
    let readback = client.read_memory(0x2000_0100, payload.len()).unwrap();
    assert_eq!(readback, payload);

    let log = server.log();
    let reads = log
        .requests
        .iter()
        .filter(|req| req.starts_with('m'))
        .count();
    let writes = log
        .requests
        .iter()
        .filter(|req| req.starts_with('M'))
        .count();
    // 64-byte packets: 24-byte read chunks (3 requests) and 16-byte write chunks (4 requests).
    assert_eq!(reads, 3, "requests={:?}", log.requests);
    assert_eq!(writes, 4, "requests={:?}", log.requests);
    // Every m/M request frame stayed within the negotiated packet size.
    assert!(log
        .raw_frames
        .iter()
        .filter(|frame| frame.starts_with("$m") || frame.starts_with("$M"))
        .all(|frame| frame.len() <= 64 + 4));
}

#[test]
fn continue_step_monitor_and_interrupt_flows() {
    let server = MockGdbServer::start(MockServerConfig {
        stop_on_continue: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));
    let actions = client.query_vcont().unwrap();
    assert!(actions.contains(&"c".to_owned()));
    assert!(actions.contains(&"s".to_owned()));

    let stopped = client.continue_and_wait().unwrap();
    assert_eq!(stopped.kind, 'T');
    assert_eq!(stopped.signal, 0x05);
    assert_eq!(server.log().continued, 1);
    assert!(server.log().requests.contains(&"vCont;c".to_owned()));

    let stepped = client.step_and_wait().unwrap();
    assert_eq!(stepped.signal, 0x05);
    assert_eq!(server.log().stepped, 1);
    assert!(server.log().requests.contains(&"vCont;s".to_owned()));
    let pc_after_step =
        u32::from_le_bytes(client.read_register(0x0f).unwrap()[..4].try_into().unwrap());
    assert_eq!(pc_after_step, 0x0800_0402);

    // qRcmd console output (`O` packets) followed by `OK`.
    let monitor = client
        .monitor("reset halt")
        .unwrap_or_else(|err| panic!("monitor failed: {err}; log={:?}", server.log()));
    assert_eq!(monitor.raw_reply, "OK");
    assert!(monitor.output.contains("Executed: reset halt"));
    let pc_after_reset =
        u32::from_le_bytes(client.read_register(0x0f).unwrap()[..4].try_into().unwrap());
    assert_eq!(pc_after_reset, 0x0800_0400);

    // Async continue + 0x03 interrupt returns a T02 stop reply.
    let interrupt_server = MockGdbServer::start(MockServerConfig {
        stop_on_continue: false,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&interrupt_server, Duration::from_secs(2));
    client.query_vcont().unwrap();
    client.continue_async().unwrap();
    assert_eq!(interrupt_server.log().continued, 1);
    let stop = client.interrupt_and_wait().unwrap();
    assert_eq!(stop.kind, 'T');
    assert_eq!(stop.signal, 0x02);
    assert_eq!(stop.reason, "interrupt");
    assert_eq!(interrupt_server.log().interrupts, 1);
}

#[test]
fn continue_and_step_fall_back_to_legacy_c_and_s_packets() {
    let server = MockGdbServer::start(MockServerConfig {
        vcont: false,
        stop_on_continue: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));
    assert!(client.query_vcont().unwrap().is_empty());
    client.continue_and_wait().unwrap();
    client.step_and_wait().unwrap();
    let log = server.log();
    assert!(log.requests.contains(&"c".to_owned()));
    assert!(log.requests.contains(&"s".to_owned()));
    assert!(!log.requests.iter().any(|req| req.starts_with("vCont;")));
}

#[test]
fn breakpoints_z0_z1_install_fallback_and_remove() {
    let server = MockGdbServer::start(MockServerConfig {
        reject_z1: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));
    let used = client
        .insert_breakpoint_with_fallback(0x0800_0411, GdbBreakKind::Hardware)
        .unwrap();
    assert_eq!(used, GdbBreakKind::Software);
    let log = server.log();
    assert!(log.requests.contains(&"Z1,8000410,2".to_owned()));
    assert!(log.requests.contains(&"Z0,8000410,2".to_owned()));

    client
        .remove_breakpoint(GdbBreakKind::Software, 0x0800_0411)
        .unwrap();
    assert!(server.log().requests.contains(&"z0,8000410,2".to_owned()));

    let hardware_ok = MockGdbServer::start(MockServerConfig::default()).unwrap();
    let mut client = connect(&hardware_ok, Duration::from_secs(2));
    assert_eq!(
        client
            .insert_breakpoint_with_fallback(0x0800_0410, GdbBreakKind::Hardware)
            .unwrap(),
        GdbBreakKind::Hardware
    );
    assert!(hardware_ok
        .log()
        .requests
        .contains(&"Z1,8000410,2".to_owned()));
}

#[test]
fn timeout_disconnect_and_cancel_are_structured() {
    // Server reads but never replies -> timeout (exit 3).
    let silent = MockGdbServer::start(MockServerConfig {
        silent: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&silent, Duration::from_millis(180));
    let started = Instant::now();
    let err = client.request("?").unwrap_err();
    assert_eq!(err.code, codes::TIMEOUT);
    assert_eq!(err.category, ErrorCategory::Timeout);
    assert_eq!(err.exit_code().as_i32(), 3);
    assert!(err.retryable);
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(client);

    // Server closes the TCP connection on the first request -> GDB_RSP_ERROR (exit 2).
    let closing = MockGdbServer::start(MockServerConfig {
        close_requests: Some(1),
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&closing, Duration::from_secs(2));
    let err = client.request("?").unwrap_err();
    assert_eq!(err.code, codes::GDB_RSP_ERROR);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(
        err.message.contains("关闭 TCP") || err.message.contains("GDB"),
        "{err}"
    );
    drop(client);

    // Cancellation before/during an operation returns a structured retryable error.
    let server = MockGdbServer::start(MockServerConfig::default()).unwrap();
    let mut client = connect(&server, Duration::from_secs(2));
    client.cancel();
    let err = client.request("?").unwrap_err();
    assert_eq!(err.code, codes::GDB_RSP_ERROR);
    assert!(err.retryable);
    assert!(err.message.contains("取消"), "{err}");
    assert!(server.log().requests.is_empty());

    // Non-loopback endpoints are rejected before any socket is opened.
    let err = GdbRspClient::connect(
        "192.0.2.1:1234".parse().unwrap(),
        Duration::from_millis(50),
        Duration::from_millis(50),
    )
    .unwrap_err();
    assert_eq!(err.code, codes::INVALID_ARGUMENT);
    assert_eq!(err.exit_code().as_i32(), 1);
}

#[test]
fn segger_monitor_single_packet_hex_and_no_trailing_ok() {
    let server = MockGdbServer::start(MockServerConfig {
        segger_monitor: true,
        ..MockServerConfig::default()
    })
    .unwrap();
    let mut client = connect(&server, Duration::from_secs(2));

    assert!(client.query_vcont().unwrap().is_empty());

    // (a) `monitor reset` returns bare hex without trailing OK; next command must not misalign.
    let reset = client.monitor("reset").unwrap();
    assert_eq!(reset.output, "Resetting target\r\n");
    assert!(!reset.has_error_text());
    assert_eq!(
        reset.raw_reply,
        ep_probe::gdbrsp::encode_hex(b"Resetting target\r\n")
    );

    let regs = client.read_registers_raw().unwrap();
    assert_eq!(regs.len(), 17 * 4);
    let stop = client.query_stop_reply().unwrap();
    assert_eq!(stop.raw, "S05");
    assert!(client.monitor("halt").unwrap().raw_reply == "OK");
    assert_eq!(client.monitor("IsHalted").unwrap().output, "Halted\r\n");

    // (b) `monitor reset halt` decodes J-Link's bare hex error text.
    let bad = client.monitor("reset halt").unwrap();
    assert_eq!(bad.output, "Expected an decimal digit (0-9)\r\n");
    assert!(bad.has_error_text());
    assert!(!client
        .monitor_checked("halt", true)
        .unwrap()
        .has_error_text());

    // Stream remains synchronized after all bare-hex / literal-OK responses.
    assert_eq!(client.query_stop_reply().unwrap().raw, "S05");
    let log = server.log();
    assert!(log.requests.iter().all(|req| !req.starts_with("vCont;")));
}
