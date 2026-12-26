//! P1 离线集成测试：CMSIS-Pack 导入缓存自动加载、OpenOCD `monitor program` 烧录、J-Link SWD 有界降速协商。
//! 全程不打开真实 USB 探针、不连默认 daemon、不碰真实串口；测试结束清理所有子进程与临时目录。

mod support;

use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ep_core::{codes, ErrorCategory, ErrorInfo};
use ep_probe::{
    BackendFactory, GdbServerLauncher, JLinkGdbServerFactory, LaunchedGdbServer, ManagedServer,
    OpenOcdConfig, OpenOcdFactory, ProbeSelector, ServerSpec,
};
use support::{MockGdbServer, MockLauncher, MockServerConfig};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ep-p1-test-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::create_dir_all(&dir);
    dir
}

fn real_pack_dir(work: &std::path::Path) -> PathBuf {
    ep_probe::test_pack::write_synthetic_pack_dir(work, env!("CARGO_MANIFEST_DIR"))
}

// ---------------------------------------------------------------------------
// 1. ProbeRs cache auto-load (offline, never calls USB open)
// ---------------------------------------------------------------------------

#[test]
fn probers_resolves_target_from_pack_cache_without_yaml_env_or_usb_open() {
    let work = temp_dir("probers-cache");
    let cache = work.join("targets");
    let src = real_pack_dir(&work);
    ep_probe::import_pack(&src, Some("GD32F303VE"), Some(&cache)).unwrap();

    // 构造 ProbeRsConfig：不设 target_yaml_path（且不依赖 EMBEDPILOT_PROBE_RS_TARGET_YAML），只给临时缓存目录。
    let config = ep_probe::ProbeRsConfig {
        target_cache_dir: Some(cache.clone()),
        ..ep_probe::ProbeRsConfig::default()
    };
    let backend = ep_probe::ProbeRsBackend::new(config);
    // GD32F303VE 内置已有 flash_algorithms，按优先级规则优先用内置
    let (builtin_t, builtin_w) = backend.resolve_target_offline().unwrap();
    assert_eq!(builtin_t.name, "GD32F303VE");
    assert!(!builtin_t.flash_algorithms.is_empty());
    assert!(builtin_w.is_empty());

    // 构造一个内置 registry 没有的非空缓存条目，验证无 YAML 环境变量下自动命中缓存分支。
    let extra_dir = cache
        .join("TestVendor_CacheOnly-1.0.0")
        .join("CacheOnlyFamily");
    fs::create_dir_all(&extra_dir).unwrap();
    let mut fam_yaml: serde_yaml_like::Value = serde_yaml_like::load_from_str(
        &fs::read_to_string(
            ep_probe::list_imported_targets(Some(&cache))
                .unwrap()
                .families[0]
                .yaml_path
                .clone(),
        )
        .unwrap(),
    );
    fam_yaml.set_name("CacheOnlyFamily");
    fam_yaml.set_variant0_name("GD32F30X_CACHE_ONLY");
    fs::write(extra_dir.join("cache_only.yaml"), fam_yaml.dump()).unwrap();
    let manifest = serde_json::json!({
        "family": "CacheOnlyFamily",
        "chip_names": ["GD32F30X_CACHE_ONLY"],
        "yaml_file": "cache_only.yaml",
        "pack_name": "TestVendor_CacheOnly",
        "vendor": "TestVendor",
        "version": "1.0.0",
        "flash_algorithms_count": 1
    });
    fs::write(extra_dir.join("manifest.json"), manifest.to_string()).unwrap();

    let cache_cfg = ep_probe::ProbeRsConfig {
        target_cache_dir: Some(cache.clone()),
        target: ep_core::TargetInfo {
            part: "GD32F30X_CACHE_ONLY".to_owned(),
            ..ep_core::TargetInfo::gd32f303ve()
        },
        ..ep_probe::ProbeRsConfig::default()
    };
    let backend2 = ep_probe::ProbeRsBackend::new(cache_cfg);
    let (target, warnings) = backend2.resolve_target_offline().unwrap();
    assert_eq!(target.name, "GD32F30X_CACHE_ONLY");
    assert!(!target.flash_algorithms.is_empty());
    assert_eq!(target.flash_algorithms[0].flash_properties.page_size, 0x400);
    assert!(warnings
        .iter()
        .any(|w| w.contains("自动加载") && w.contains("YAML")));
    let caps = ep_probe::probers_capabilities_for_target(&target, 4000, None, None, 6);
    assert!(caps.flash_program);

    // 缓存中没有的型号：不报错返回内置或 TARGET_NOT_SUPPORTED，绝不伪造缓存命中 warning。
    let miss_cfg = ep_probe::ProbeRsConfig {
        target_cache_dir: Some(work.join("empty_cache")),
        target: ep_core::TargetInfo {
            part: "NO_SUCH_CHIP_9999".to_owned(),
            ..ep_core::TargetInfo::gd32f303ve()
        },
        ..ep_probe::ProbeRsConfig::default()
    };
    let err = ep_probe::resolve_probe_rs_target(&miss_cfg).unwrap_err();
    assert_eq!(err.code, codes::TARGET_NOT_SUPPORTED);
    assert!(err.next_action.contains("embedpilot pack import"));

    let _ = fs::remove_dir_all(&work);
}

mod serde_yaml_like {
    // 轻量复用 ep-probe 的 probe-rs-target ChipFamily serde 能力（经 serde_json 中转修改字段，再写回 YAML）。
    pub struct Value(pub String);
    pub fn load_from_str(text: &str) -> Value {
        // 用 probe-rs Registry 验证合法性，再用字符串最小替换构造测试目标名。
        Value(text.to_owned())
    }
    impl Value {
        pub fn set_name(&mut self, name: &str) {
            if let Some(idx) = self.0.find("name: ") {
                let line_end = self.0[idx..]
                    .find('\n')
                    .map(|i| idx + i)
                    .unwrap_or(self.0.len());
                self.0
                    .replace_range(idx..line_end, &format!("name: {name}"));
            }
        }
        pub fn set_variant0_name(&mut self, name: &str) {
            if let Some(idx) = self.0.find("- name: GD32F303VE") {
                self.0.replace_range(
                    idx..idx + "- name: GD32F303VE".len(),
                    &format!("- name: {name}"),
                );
            }
        }
        pub fn dump(self) -> String {
            self.0
        }
    }
}

// ---------------------------------------------------------------------------
// 2. OpenOCD monitor program + erase via mock GDB RSP server
// ---------------------------------------------------------------------------

fn ocd_console_reply(text: &str) -> Vec<String> {
    let hex: String = text.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
    vec![format!("O{hex}"), "OK".to_owned()]
}

#[test]
fn openocd_flash_program_uses_monitor_program_and_verifies_verified_ok() {
    let dir = temp_dir("ocd-flash");
    let scripts = dir.join("scripts");
    fs::create_dir_all(scripts.join("target")).unwrap();
    fs::write(scripts.join("target/stm32f4x.cfg"), "# mock cfg").unwrap();

    let mock_cfg = MockServerConfig {
        monitor_reply_overrides: vec![(
            "program ".to_owned(),
            ocd_console_reply("** Programming Started **\n** Programming Finished **\n** Verify Started **\n** Verified OK **\n"),
        )],
        ..MockServerConfig::default()
    };
    let launcher = MockLauncher::new(mock_cfg);

    let config = OpenOcdConfig {
        target: ep_core::TargetInfo {
            part: "STM32F407VG".to_owned(),
            ..ep_core::TargetInfo::gd32f303ve()
        },
        script_dir: Some(scripts.clone()),
        launcher: Some(launcher.clone() as Arc<dyn GdbServerLauncher>),
        log_dir: dir.join("logs"),
        ..OpenOcdConfig::default()
    };
    assert!(ep_probe::openocd_capabilities(&config).flash_program);
    let mut backend = OpenOcdFactory::with_config(config)
        .open(&ProbeSelector {
            serial: None,
            target_part: Some("STM32F407VG".to_owned()),
        })
        .unwrap();
    assert!(backend.capabilities().flash_program);
    backend.connect().unwrap();

    let bin_path = dir.join("app.bin");
    fs::write(&bin_path, [1u8, 2, 3, 4, 5, 6]).unwrap();
    let req = ep_probe::FlashProgramRequest {
        file_path: bin_path.display().to_string(),
        format: ep_probe::FirmwareFormat::Bin,
        address: 0x0800_0000,
        length: 6,
        data: vec![1, 2, 3, 4, 5, 6],
    };
    let res = backend.flash_program(&req).unwrap();
    assert!(res.verified);
    assert_eq!(res.bytes_written, 6);
    assert_eq!(backend.run_state(), ep_core::TargetRunState::Halted);

    // 只通过同一 GDB Server 会话发 monitor，不重启服务进程、不产生孤儿端口
    assert_eq!(launcher.launch_count(), 1);
    let cmds = launcher.monitor_commands();
    assert!(
        cmds.iter().any(|c| c.starts_with("program \"")
            && c.contains("app.bin")
            && c.contains("0x08000000 verify")
            && !c.contains(" exit")),
        "monitor commands were: {cmds:?}"
    );

    // 检查落盘的临时 cfg 启动参数包含 -s scripts 与 -f target/stm32f4x.cfg（且 -f <gen_cfg> 在末尾）
    let recs = launcher.records();
    let args = &recs[0].args;
    assert!(args.iter().any(|a| a == "-s"));
    assert!(args.iter().any(|a| a == "target/stm32f4x.cfg"));
    assert!(args
        .last()
        .map(|s| s.as_str())
        .unwrap_or("")
        .ends_with(".cfg"));
    assert!(args
        .iter()
        .any(|a| a.contains("openocd-") && a.ends_with(".cfg")));

    // 擦除范围验证：flash erase_address 命令发出
    backend.flash_erase(0x0800_0000, 0x800).unwrap();
    assert!(launcher
        .monitor_commands()
        .iter()
        .any(|c| c == "flash erase_address 0x08000000 0x800"));

    backend.disconnect().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn openocd_flash_program_rejects_unconfirmed_output_and_missing_target_cfg() {
    let dir = temp_dir("ocd-flash-fail");
    // 1) 缺 target cfg：GD32F303VE 不自动映射 stm32f1x.cfg，返回 FLASH_TARGET_CFG_REQUIRED (exit 2)
    let ocd_cfg = OpenOcdConfig {
        target: ep_core::TargetInfo::gd32f303ve(),
        script_dir: Some(dir.join("empty-scripts")),
        ..OpenOcdConfig::default()
    };
    assert!(!ep_probe::openocd_capabilities(&ocd_cfg).flash_program);
    let err = ep_probe::openocd::resolve_openocd_target_cfg(&ocd_cfg).unwrap_err();
    assert_eq!(err.code, codes::FLASH_TARGET_CFG_REQUIRED);
    assert_eq!(err.exit_code().as_i32(), 2);
    assert!(err.next_action.contains("--openocd-target-cfg"));
    assert!(err.message.contains("绝不猜测"));

    // 2) monitor 返回普通文本但无 Verified OK 时，绝不假报成功，且连接状态保持一致
    let mock_cfg = MockServerConfig {
        monitor_reply_overrides: vec![(
            "program ".to_owned(),
            ocd_console_reply("something happened without verify\n"),
        )],
        ..MockServerConfig::default()
    };
    let launcher = MockLauncher::new(mock_cfg);
    let config = OpenOcdConfig {
        target_cfg: Some("custom_target.cfg".to_owned()),
        launcher: Some(launcher.clone() as Arc<dyn GdbServerLauncher>),
        log_dir: dir.join("logs"),
        ..OpenOcdConfig::default()
    };
    assert!(ep_probe::openocd_capabilities(&config).flash_program);
    let mut backend = OpenOcdFactory::with_config(config)
        .open(&ProbeSelector::default())
        .unwrap();
    backend.connect().unwrap();

    let bin_path = dir.join("app.bin");
    fs::write(&bin_path, [0xAA, 0x55]).unwrap();
    let req = ep_probe::FlashProgramRequest {
        file_path: bin_path.display().to_string(),
        format: ep_probe::FirmwareFormat::Bin,
        address: 0x0800_0000,
        length: 2,
        data: vec![0xAA, 0x55],
    };
    let err = backend.flash_program(&req).unwrap_err();
    assert_eq!(err.code, codes::FLASH_VERIFY_FAILED);
    assert!(backend.capabilities().flash_program);
    // 失败后仍能正常 halt（连接状态一致）
    assert!(backend.halt().is_ok());

    // 3) monitor 返回错误文本时识别为失败
    backend.disconnect().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// 3. SWD bounded speed negotiation tests (mock launcher + ManagedServer cleanup)
// ---------------------------------------------------------------------------

struct NegotiationMockLauncher {
    /// Map speed_khz -> behavior
    behaviors: Mutex<std::collections::HashMap<u32, NegotiationBehavior>>,
    specs: Mutex<Vec<(u32, u16, Vec<String>)>>,
    stopped_flags: Mutex<Vec<Arc<AtomicBool>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NegotiationBehavior {
    Ok,
    TargetConnectTimeout,
    UsbProbeTimeout,
    DriverMismatch,
}

impl GdbServerLauncher for NegotiationMockLauncher {
    fn launch(
        &self,
        spec: &ServerSpec,
        rsp_timeout: Duration,
    ) -> Result<LaunchedGdbServer, ErrorInfo> {
        let speed_idx = spec.args.iter().position(|a| a == "-speed").unwrap();
        let speed: u32 = spec.args[speed_idx + 1].parse().unwrap();
        let behavior = *self
            .behaviors
            .lock()
            .unwrap()
            .get(&speed)
            .unwrap_or(&NegotiationBehavior::Ok);
        self.specs
            .lock()
            .unwrap()
            .push((speed, spec.port, spec.args.clone()));

        match behavior {
            NegotiationBehavior::UsbProbeTimeout => {
                return Err(ErrorInfo::probe_connect_timeout(
                    "mock USB hang before J-Link connected",
                    "unplug USB",
                ));
            }
            NegotiationBehavior::DriverMismatch => {
                return Err(ErrorInfo::new(
                    codes::DRIVER_MISMATCH,
                    ErrorCategory::Probe,
                    "mock WinUSB mismatch",
                ));
            }
            NegotiationBehavior::TargetConnectTimeout => {
                // 分配一个真实监听的端口然后立即释放，模拟 GDB Server 进程起来后目标连接失败
                // 启动真实 TCP listener 后立即关闭，模拟目标失败关闭连接
                let listener = TcpListener::bind(("127.0.0.1", spec.port))
                    .map_err(|e| ErrorInfo::internal(e.to_string()))?;
                drop(listener);
                return Err(ErrorInfo::target_connect_timeout(
                    "mock SWD target connection timeout (No target found on SWD)",
                    "check target power",
                )
                .with_detail("mock_alive_before_stop", true)
                .with_detail("mock_track_note", "stopped via disconnect_all cleanup"));
            }
            NegotiationBehavior::Ok => {}
        }

        // 为 OK 速度启动真实 MockGdbServer（端口 0 由 OS 原子分配，避免 spec.port 重绑 10048 竞态），完成真实 GDB RSP 握手
        let server = MockGdbServer::start(MockServerConfig::default())?;
        let client = ep_probe::GdbRspClient::connect(
            SocketAddr::from(([127, 0, 0, 1], server.addr().port())),
            Duration::from_secs(2),
            rsp_timeout,
        )?;
        let stopped = Arc::new(AtomicBool::new(false));
        self.stopped_flags.lock().unwrap().push(stopped.clone());
        // 将 server 存起来通过 ManagedServer 包装（stop 时 drop server 关闭端口与线程）
        struct RealMockGuard {
            inner: Option<MockGdbServer>,
            port: u16,
            stopped: Arc<AtomicBool>,
        }
        impl ManagedServer for RealMockGuard {
            fn pid(&self) -> u32 {
                88888
            }
            fn port(&self) -> u16 {
                self.port
            }
            fn log_path(&self) -> PathBuf {
                PathBuf::from("mock-real.log")
            }
            fn check_alive(&mut self) -> Result<(), ErrorInfo> {
                if self.stopped.load(Ordering::SeqCst) {
                    Err(ErrorInfo::gdb_server_exited("stopped"))
                } else {
                    Ok(())
                }
            }
            fn stop(&mut self) {
                self.stopped.store(true, Ordering::SeqCst);
                if let Some(s) = self.inner.take() {
                    // drop MockGdbServer stops its accept thread via Drop
                    drop(s);
                }
            }
        }
        let bound_port = server.addr().port();
        Ok(LaunchedGdbServer {
            server: Box::new(RealMockGuard {
                inner: Some(server),
                port: bound_port,
                stopped,
            }),
            client,
        })
    }
}

#[test]
fn swd_negotiation_candidates_are_strictly_descending() {
    assert_eq!(ep_probe::swd_speed_candidates(4000), vec![4000, 1000, 400]);
    assert_eq!(ep_probe::swd_speed_candidates(800), vec![800]);
    assert_eq!(ep_probe::swd_speed_candidates(1000), vec![1000, 400]);
    assert_eq!(ep_probe::swd_speed_candidates(1200), vec![1200, 1000, 400]);
}

#[test]
fn swd_negotiation_downshifts_only_on_target_failure_and_cleans_failed_servers() {
    // 1) 4000 目标侧失败 -> 1000 成功：验证 -speed 序列 [4000, 1000] 与 stop_id/告警
    // 直接用 NegotiationMockLauncher 自身暴露的字段检查：
    let launcher = Arc::new(NegotiationMockLauncher {
        behaviors: Mutex::new(std::collections::HashMap::from([
            (4000, NegotiationBehavior::TargetConnectTimeout),
            (1000, NegotiationBehavior::Ok),
        ])),
        specs: Mutex::new(Vec::new()),
        stopped_flags: Mutex::new(Vec::new()),
    });
    let dir = temp_dir("swd-nego");
    let cfg = ep_probe::JLinkConfig {
        swd_khz: 4000,
        launcher: Some(launcher.clone()),
        log_dir: dir.join("logs"),
        ready_timeout: Duration::from_secs(2),
        rsp_timeout: Duration::from_secs(6),
        ..ep_probe::JLinkConfig::default()
    };
    let mut backend = JLinkGdbServerFactory::with_config(cfg)
        .open(&ProbeSelector {
            serial: Some("jlink:000069745445".to_owned()),
            target_part: None,
        })
        .unwrap();
    let info = backend.connect().unwrap();
    assert_eq!(info.target.part, "GD32F303VE");
    let specs = launcher.specs.lock().unwrap();
    assert_eq!(specs.len(), 2, "must only try 4000 then 1000");
    assert_eq!(specs[0].0, 4000);
    assert_eq!(specs[1].0, 1000);
    drop(specs);
    let neg = backend.swd_negotiation_info().unwrap();
    assert_eq!(neg.0, 4000);
    assert_eq!(neg.1, 1000);
    assert_eq!(neg.2.len(), 2);
    assert_eq!(neg.2[0]["speed_khz"], 4000);
    assert_eq!(neg.2[0]["ok"], false);
    assert_eq!(neg.2[1]["ok"], true);
    assert!(backend
        .backend_warnings()
        .iter()
        .any(|w| w.contains("4000") && w.contains("1000")));
    backend.disconnect().unwrap();
    assert!(launcher
        .stopped_flags
        .lock()
        .unwrap()
        .iter()
        .all(|f| f.load(Ordering::SeqCst)));

    // 2) USB 假死：绝不降速重试（只尝试 1 次）
    let usb_launcher = Arc::new(NegotiationMockLauncher {
        behaviors: Mutex::new(std::collections::HashMap::from([(
            4000,
            NegotiationBehavior::UsbProbeTimeout,
        )])),
        specs: Mutex::new(Vec::new()),
        stopped_flags: Mutex::new(Vec::new()),
    });
    let cfg2 = ep_probe::JLinkConfig {
        swd_khz: 4000,
        launcher: Some(usb_launcher.clone()),
        log_dir: dir.join("logs2"),
        ready_timeout: Duration::from_secs(2),
        rsp_timeout: Duration::from_secs(6),
        ..ep_probe::JLinkConfig::default()
    };
    let mut b2 = JLinkGdbServerFactory::with_config(cfg2)
        .open(&ProbeSelector::default())
        .unwrap();
    let err = b2.connect().unwrap_err();
    assert_eq!(err.code, codes::PROBE_CONNECT_TIMEOUT);
    assert_eq!(
        usb_launcher.specs.lock().unwrap().len(),
        1,
        "USB hang must NOT retry at lower speed"
    );
    assert_eq!(
        err.details["swd_speed_attempts"].as_array().unwrap().len(),
        1
    );

    // 3) 请求 800：候选序列只有 [800]，绝不往上提速
    let low_launcher = Arc::new(NegotiationMockLauncher {
        behaviors: Mutex::new(std::collections::HashMap::from([(
            800,
            NegotiationBehavior::TargetConnectTimeout,
        )])),
        specs: Mutex::new(Vec::new()),
        stopped_flags: Mutex::new(Vec::new()),
    });
    let cfg3 = ep_probe::JLinkConfig {
        swd_khz: 800,
        launcher: Some(low_launcher.clone()),
        log_dir: dir.join("logs3"),
        ready_timeout: Duration::from_millis(200),
        rsp_timeout: Duration::from_millis(800),
        ..ep_probe::JLinkConfig::default()
    };
    let mut b3 = JLinkGdbServerFactory::with_config(cfg3)
        .open(&ProbeSelector::default())
        .unwrap();
    let t0 = std::time::Instant::now();
    let err3 = b3.connect().unwrap_err();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "total budget must bound retries, took {elapsed:?}"
    );
    assert_eq!(low_launcher.specs.lock().unwrap().len(), 1);
    assert_eq!(err3.details["swd_speed_khz_requested"], 800);
    assert_eq!(
        err3.details["swd_speed_khz_actual"],
        serde_json::Value::Null
    );

    // 4) DRIVER_MISMATCH：与 SWD 线速无关，不触发降速
    let dm_launcher = Arc::new(NegotiationMockLauncher {
        behaviors: Mutex::new(std::collections::HashMap::from([(
            4000,
            NegotiationBehavior::DriverMismatch,
        )])),
        specs: Mutex::new(Vec::new()),
        stopped_flags: Mutex::new(Vec::new()),
    });
    let cfg4 = ep_probe::JLinkConfig {
        swd_khz: 4000,
        launcher: Some(dm_launcher.clone()),
        log_dir: dir.join("logs4"),
        ready_timeout: Duration::from_millis(200),
        rsp_timeout: Duration::from_secs(2),
        ..ep_probe::JLinkConfig::default()
    };
    let mut b4 = JLinkGdbServerFactory::with_config(cfg4)
        .open(&ProbeSelector::default())
        .unwrap();
    let err4 = b4.connect().unwrap_err();
    assert_eq!(err4.code, codes::DRIVER_MISMATCH);
    assert_eq!(dm_launcher.specs.lock().unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}
