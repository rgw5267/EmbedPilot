//! M4 CLI integration tests: JSONL audit + `audit list`, `skill install` (embedded,
//! clean idempotency, cwd-independent, clap consistency), and range confirmations.
//! All tests are offline, use isolated `--pipe` and `tempdir` directories, and
//! clean up any daemon they start.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::Duration;

use clap::CommandFactory;
use ep_cli::args::Cli;
use ep_daemon::{Daemon, DaemonClient, DaemonServerConfig, RunningDaemonServer};
use serde_json::Value;

fn init_env() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        std::env::set_var("EMBEDPILOT_SKIP_USB_ENUM", "1");
    });
}

fn unique_pipe(tag: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    format!(
        "ep-m4-cli-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "ep-m4-cli-tmp-{tag}-{}-{}-{}",
        std::process::id(),
        ep_core::time::now_unix_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestDaemon {
    pipe: String,
    audit_dir: PathBuf,
    _root: PathBuf,
    server: Option<RunningDaemonServer>,
}

impl TestDaemon {
    fn start(tag: &str) -> Self {
        Self::start_with_audit(tag, false)
    }

    fn start_with_audit(tag: &str, pre_existing: bool) -> Self {
        init_env();
        let root = temp_dir(tag);
        let audit_dir = root.join(if pre_existing { "audit-pre" } else { "audit" });
        let pipe = unique_pipe(tag);
        let daemon = Daemon::new().with_audit_dir(audit_dir.clone());
        let server = RunningDaemonServer::start(DaemonServerConfig {
            pipe_name: pipe.clone(),
            daemon,
        })
        .expect("start isolated m4 daemon");
        Self {
            pipe,
            audit_dir,
            _root: root,
            server: Some(server),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut full = vec!["--pipe", self.pipe.as_str(), "--audit-dir"];
        let audit_str = self.audit_dir.display().to_string();
        full.push(audit_str.as_str());
        full.extend_from_slice(args);
        run_raw(&full, None)
    }

    fn run_json(&self, args: &[&str]) -> (i32, Value) {
        let mut with_json = args.to_vec();
        if !with_json.contains(&"--json") {
            with_json.push("--json");
        }
        let out = self.run(&with_json);
        let code = out.status.code().unwrap_or(-1);
        let text = String::from_utf8_lossy(&out.stdout);
        let v: Value = serde_json::from_str(text.trim()).unwrap_or_else(|e| {
            panic!(
                "non-JSON stdout ({e}): {text}\nstderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (code, v)
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown();
        }
    }
}

fn run_raw(args: &[&str], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    cmd.args(args)
        .env("EMBEDPILOT_SKIP_USB_ENUM", "1")
        .env_remove("EMBEDPILOT_SESSION")
        .env_remove("EMBEDPILOT_DAEMON_PIPE")
        .env_remove("EMBEDPILOT_NO_AUTO_DAEMON")
        .env_remove("EMBEDPILOT_AUDIT_DIR");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.output().expect("spawn embedpilot")
}

#[test]
fn audit_records_success_and_safety_denials_and_filters_work() {
    let td = TestDaemon::start("audit-basic");

    // Missing audit file initially -> count=0, entries=[], exit 0.
    let (code, empty) = td.run_json(&["audit", "list"]);
    assert_eq!(code, 0);
    assert_eq!(empty["count"], 0);
    assert_eq!(empty["entries"].as_array().unwrap().len(), 0);

    // Success L1 connect + L2 write without confirm (exit 4) + write with confirm (ok) + chip erase missing flag (exit 4).
    let (c1, conn) = td.run_json(&["connect", "--backend", "fake", "--session", "sess-a"]);
    assert_eq!(c1, 0, "connect failed: {conn}");
    let (c2, _) = td.run_json(&[
        "write-mem",
        "--backend",
        "fake",
        "--session",
        "sess-a",
        "--address",
        "0x20000000",
        "--data",
        "deadbeefcafebabe0102030405060708090a0b0c0d",
    ]);
    assert_eq!(c2, 4);

    let (c3, _) = td.run_json(&[
        "write-mem",
        "--backend",
        "fake",
        "--session",
        "sess-a",
        "--address",
        "0x20000000",
        "--data",
        "deadbeef",
        "--confirm",
    ]);
    assert_eq!(c3, 0);

    let (c4, _) = td.run_json(&[
        "erase",
        "--backend",
        "fake",
        "--session",
        "sess-a",
        "--all",
        "--confirm-flash",
    ]);
    assert_eq!(c4, 4);

    // Different session for filter verification.
    let (c5, _) = td.run_json(&[
        "connect",
        "--backend",
        "fake",
        "--probe",
        "fake-probe-b",
        "--session",
        "sess-b",
    ]);
    assert_eq!(c5, 0);

    let (lc, list) = td.run_json(&["audit", "list", "--limit", "50"]);
    assert_eq!(lc, 0);
    let entries = list["entries"].as_array().unwrap();
    assert!(entries.len() >= 6, "entries={entries:#?}");

    // Chronological order within returned page (ts_ms non-decreasing).
    for pair in entries.windows(2) {
        assert!(pair[0]["ts_ms"].as_u64().unwrap() <= pair[1]["ts_ms"].as_u64().unwrap());
    }

    // Safety-denied exit 4 records exist with accurate fields and compact args_summary.
    let denied_write = entries
        .iter()
        .find(|e| e["method"] == "write_mem" && e["exit_code"] == 4)
        .expect("denied write_mem audited");
    assert_eq!(denied_write["outcome"], "CONFIRMATION_REQUIRED");
    assert_eq!(denied_write["safety_level"], "L2");
    assert_eq!(denied_write["confirmed"], false);
    assert_eq!(denied_write["session_id"], "sess-a");
    assert_eq!(denied_write["args_summary"]["data_len"], 21);
    assert!(
        denied_write["args_summary"]["data_prefix_hex"]
            .as_str()
            .unwrap()
            .len()
            <= 32
    );
    assert!(denied_write["ts"].as_str().unwrap().contains('T'));

    let ok_write = entries
        .iter()
        .find(|e| e["method"] == "write_mem" && e["exit_code"] == 0)
        .expect("ok write_mem audited");
    assert_eq!(ok_write["outcome"], "ok");
    assert_eq!(ok_write["confirmed"], true);

    let denied_chip = entries
        .iter()
        .find(|e| e["method"] == "erase" && e["exit_code"] == 4)
        .expect("denied chip erase audited");
    assert_eq!(denied_chip["safety_level"], "L3");
    assert_eq!(denied_chip["confirm_flash"], true);

    // Filter by --session sess-b
    let (_, sess_b_list) = td.run_json(&["audit", "list", "--session", "sess-b"]);
    let sess_b_entries = sess_b_list["entries"].as_array().unwrap();
    assert!(!sess_b_entries.is_empty());
    assert!(sess_b_entries.iter().all(|e| e["session_id"] == "sess-b"));

    // Filter by --limit 2
    let (_, lim_list) = td.run_json(&["audit", "list", "--limit", "2"]);
    assert_eq!(lim_list["count"], 2);
    assert_eq!(lim_list["entries"].as_array().unwrap().len(), 2);

    // Filter by --safety-level L2 (only L2 entries)
    let (_, l2_list) = td.run_json(&["audit", "list", "--safety-level", "L2", "--limit", "100"]);
    assert!(l2_list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["safety_level"] == "L2"));

    // Invalid --safety-level -> exit 1 INVALID_ARGUMENT
    let (bad_code, bad) = td.run_json(&["audit", "list", "--safety-level", "L9"]);
    assert_eq!(bad_code, 1);
    assert_eq!(bad["code"], "INVALID_ARGUMENT");

    // Audit file on disk has one valid JSON object per line.
    let raw_file = fs::read_to_string(td.audit_dir.join("audit.jsonl")).unwrap();
    for line in raw_file.lines() {
        let _: Value = serde_json::from_str(line).expect("each JSONL line is valid JSON");
    }

    let _ = td.run(&["daemon", "stop"]);
}

#[test]
fn audit_auto_spawned_daemon_honors_env_audit_dir_and_cleans_up() {
    init_env();
    let root = temp_dir("audit-auto-spawn");
    let audit_dir = root.join("env-audit");
    let pipe = unique_pipe("auto-spawn");

    // No daemon running on `pipe`; first command auto-spawns a background daemon
    // passing EMBEDPILOT_AUDIT_DIR via env (we set it on child env explicitly here too).
    let audit_env = audit_dir.display().to_string();
    let run_auto = |extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
        cmd.arg("--pipe")
            .arg(&pipe)
            .args(extra)
            .env("EMBEDPILOT_SKIP_USB_ENUM", "1")
            .env("EMBEDPILOT_AUDIT_DIR", &audit_env)
            .env_remove("EMBEDPILOT_SESSION");
        cmd.output().unwrap()
    };

    let out1 = run_auto(&["halt", "--backend", "fake", "--session", "s-auto", "--json"]);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "stdout={}",
        String::from_utf8_lossy(&out1.stdout)
    );

    // Background daemon inherited EMBEDPILOT_AUDIT_DIR -> audit.jsonl written there.
    let list_out = run_auto(&["audit", "list", "--limit", "10", "--json"]);
    assert_eq!(list_out.status.code(), Some(0));
    let val: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(val["count"].as_u64().unwrap(), 1);
    assert_eq!(val["entries"][0]["method"], "halt");
    assert!(audit_dir.join("audit.jsonl").exists());

    // Always stop ONLY this isolated daemon pipe (never default daemon).
    let stop_out = run_auto(&["daemon", "stop", "--json"]);
    assert_eq!(stop_out.status.code(), Some(0));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn write_mem_and_flash_and_erase_range_rules_via_cli() {
    let td = TestDaemon::start("range-cli");
    let (c, _) = td.run_json(&["connect", "--backend", "fake", "--session", "s-r"]);
    assert_eq!(c, 0);

    for bad_addr in ["0x2000FFFF", "0x08000000", "0xE000ED28"] {
        let (code, val) = td.run_json(&[
            "write-mem",
            "--backend",
            "fake",
            "--session",
            "s-r",
            "--address",
            bad_addr,
            "--data",
            "aabbccdd",
            "--confirm",
        ]);
        assert_eq!(code, 2, "write-mem to {bad_addr} should exit 2: {val}");
        assert_eq!(val["code"], "MEMORY_OUT_OF_RANGE");
        assert_eq!(val["category"], "target");
    }

    // Help texts document exact range and confirmation rules.
    for (cmd, needles) in [
        (
            "write-mem",
            &["64KiB", "0x40000000..0x40100000", "MEMORY_OUT_OF_RANGE"][..],
        ),
        (
            "erase",
            &["--confirm-chip-erase", "FLASH_RANGE_INVALID"][..],
        ),
        ("audit", &["L0", "audit.jsonl", "entries"][..]),
        ("skill", &["--dest", "embedpilot"][..]),
    ] {
        let out = td.run(&[cmd, "--help"]);
        assert_eq!(out.status.code(), Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        for n in needles {
            assert!(text.contains(n), "`{cmd} --help` missing `{n}`:\n{text}");
        }
    }
}

#[test]
fn skill_install_embedded_clean_idempotent_and_cwd_independent() {
    let root = temp_dir("skill-embed");
    let root_str = root.display().to_string();

    // 1) Install via `run_with_args` into temp skills root; sibling skill untouched.
    let sibling = root.join("other-skill");
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("keep.txt"), "keep").unwrap();

    let mut buf = Vec::new();
    let mut err_buf = Vec::new();
    let rc = ep_cli::run_with_args(
        [
            "embedpilot",
            "skill",
            "install",
            "--dir",
            &root.display().to_string(),
            "--json",
        ],
        &mut buf,
        &mut err_buf,
    );
    assert_eq!(rc, 0, "stderr={}", String::from_utf8_lossy(&err_buf));
    let val: Value = serde_json::from_slice(&buf).unwrap();
    assert_eq!(val["installed"], true);
    assert_eq!(val["file_count"], 3);
    assert!(root.join("embedpilot/SKILL.md").exists());
    assert!(root
        .join("embedpilot/references/troubleshooting.md")
        .exists());
    assert!(root.join("embedpilot/references/safety.md").exists());

    // Compare exact embedded byte content from compiled include_str! constants.
    for (rel, expected) in ep_cli::skill_install::EMBEDDED_FILES {
        let actual = fs::read_to_string(root.join("embedpilot").join(rel)).unwrap();
        assert_eq!(&actual, expected, "embedded content mismatch for {rel}");
    }

    // 2) Put stale file inside managed dir, re-install via subprocess in a cwd WITHOUT skills/ and WITHOUT daemon.
    fs::write(
        root.join("embedpilot/references/stale_old_file.md"),
        "stale",
    )
    .unwrap();
    let cwd_isolated = temp_dir("skill-cwd");
    let alias_root = root.join("alias-skills");
    let alias_str = alias_root.display().to_string();
    let out = Command::new(env!("CARGO_BIN_EXE_embedpilot"))
        .current_dir(&cwd_isolated)
        .args([
            "--pipe",
            "nonexistent-isolated-pipe-for-skill-install",
            "--no-auto-daemon",
            "skill",
            "install",
            "--dest",
            &alias_str,
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["installed"], true);
    assert!(alias_root.join("embedpilot/SKILL.md").exists());

    // Re-install into first root via subprocess --dest alias: stale file removed, sibling kept.
    let out2 = Command::new(env!("CARGO_BIN_EXE_embedpilot"))
        .current_dir(&cwd_isolated)
        .args(["skill", "install", "--dir", &root_str, "--json"])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    assert!(!root
        .join("embedpilot/references/stale_old_file.md")
        .exists());
    assert!(root.join("embedpilot/references/safety.md").exists());
    assert!(
        sibling.join("keep.txt").exists(),
        "sibling skill must not be touched"
    );

    // Root directory as --dir rejected without touching root.
    let bad = run_raw(&["skill", "install", "--dir", "C:\\", "--json"], None);
    assert_eq!(bad.status.code(), Some(1));

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&cwd_isolated);
}

#[test]
fn skill_md_commands_and_flags_match_real_clap_definitions() {
    let skill_md = include_str!("../../../skills/embedpilot/SKILL.md");
    let line_count = skill_md.lines().count();
    assert!(
        (150..=250).contains(&line_count),
        "SKILL.md lines={line_count} outside 150..=250"
    );

    let cmd = Cli::command();
    let top_names: std::collections::HashSet<String> = cmd
        .get_subcommands()
        .map(|s| s.get_name().to_owned())
        .collect();
    assert!(top_names.contains("audit"));
    assert!(top_names.contains("skill"));

    // Scan both inline backticked spans and fenced code blocks for `embedpilot <cmd>`
    // invocations and verify every subcommand token exists in real clap Commands.
    let mut found_cmds = std::collections::HashSet::new();
    for line in skill_md.lines() {
        let trimmed = line.trim();
        // Skip pure prose table rows that mention `embedpilot` only in prose unless backticked;
        // extract inline `...` spans first:
        for span in line.split('`').skip(1).step_by(2) {
            let mut s = span.trim();
            if let Some(rest) = s.strip_prefix("embedpilot ") {
                s = rest;
                let token = s.split_whitespace().next().unwrap_or("");
                if !token.starts_with('-') && !token.starts_with('<') && !token.is_empty() {
                    let clean = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
                    found_cmds.insert(clean.to_owned());
                    assert!(
                        top_names.contains(clean),
                        "SKILL.md inline backtick references non-existent `embedpilot {clean}` (span `{span}`)"
                    );
                }
            }
        }
        // Check command lines inside bash blocks (start with `embedpilot `):
        if let Some(rest) = trimmed.strip_prefix("embedpilot ") {
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
            if !token.is_empty() {
                found_cmds.insert(token.to_owned());
                assert!(
                    top_names.contains(token),
                    "SKILL.md code line references non-existent `embedpilot {token}` (line `{line}`)"
                );
            }
        }
    }
    // Verify skill covers the required commands (subcommands checked too).
    for expected in [
        "doctor",
        "connect",
        "disconnect",
        "run",
        "halt",
        "state",
        "diagnose",
        "flash",
        "erase",
        "rtt",
        "serial",
        "sample",
        "break",
        "audit",
        "skill",
        "symbol",
        "svd",
        "periph",
        "read-mem",
        "write-mem",
        "step",
        "reset",
    ] {
        assert!(
            found_cmds.contains(expected),
            "SKILL.md missing backticked embedpilot {expected}"
        );
    }

    // Verify key flags exist on the clap root/global args.
    let arg_ids: std::collections::HashSet<String> = cmd
        .get_arguments()
        .map(|a| a.get_id().as_str().to_owned())
        .collect();
    assert!(
        arg_ids.contains("confirm"),
        "missing --confirm in GlobalArgs"
    );
    assert!(arg_ids.contains("confirm_flash"), "missing --confirm-flash");
    assert!(
        arg_ids.contains("confirm_chip_erase"),
        "missing --confirm-chip-erase"
    );

    // Audit list RPC-only test using DaemonClient directly (cover local socket RPC shape).
    init_env();
    let dir = temp_dir("audit-rpc");
    let pipe = unique_pipe("rpc-audit");
    let daemon = Daemon::new().with_audit_dir(dir.clone());
    let server = RunningDaemonServer::start(DaemonServerConfig {
        pipe_name: pipe.clone(),
        daemon,
    })
    .unwrap();
    let client = DaemonClient::new(&pipe);
    let val = client
        .request(
            "audit_list",
            serde_json::json!({"limit": 5}),
            Duration::from_secs(3),
        )
        .unwrap();
    assert_eq!(val["count"], 0);
    drop(server);
    let _ = fs::remove_dir_all(&dir);
}
