//! `embedpilot setup` 子进程与库级离线测试：
//! 验证 dry-run 默认零写入、参数互斥、纯本地运行（不拉起 daemon、不碰硬件）。
//! 绝不以 `--apply` 运行真实二进制去改真实 `HKCU\Environment`。

use std::process::Command;

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_embedpilot"))
        .args(args)
        .env("EMBEDPILOT_NO_AUTO_DAEMON", "1")
        .env("EMBEDPILOT_SKIP_USB_ENUM", "1")
        .output()
        .expect("spawn embedpilot")
}

#[test]
fn setup_help_documents_dry_run_and_flags() {
    let out = run_cli(&["setup", "--help"]);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "--apply",
        "--add-to-path",
        "--remove-from-path",
        "--install-skill",
        "--skill-dir",
        "dry-run",
        "HKCU",
        "新开终端",
        "退出码",
        "安全级别",
        "示例",
    ] {
        assert!(
            text.contains(needle),
            "setup --help missing `{needle}`:\n{text}"
        );
    }
}

#[test]
fn setup_dry_run_json_shape_and_no_daemon() {
    let out = run_cli(&["setup", "--json"]);
    assert_eq!(out.status.code(), Some(0), "stderr={:?}", out.stderr);
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["applied"], false);
    assert!(v["current_exe"].as_str().unwrap().contains("embedpilot"));
    assert!(v["exe_dir"].is_string());
    assert!(v["path_already_configured"].is_boolean());
    assert!(v["actions"].is_array());
    assert!(v["skill_targets"].is_array());
    assert!(v["warnings"].is_array());
    assert!(v["svd_hint"].as_str().unwrap().contains("--svd"));
}

#[test]
fn setup_add_and_remove_path_are_mutually_exclusive() {
    let out = run_cli(&["setup", "--add-to-path", "--remove-from-path", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["code"], "INVALID_ARGUMENT");
}
