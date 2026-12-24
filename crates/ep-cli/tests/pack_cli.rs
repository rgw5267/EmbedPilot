//! `embedpilot pack import/list` CLI 子进程离线测试：
//! 临时目录内用真实 GD32F30x DFP 素材打包 `.pack` zip，纯本地导入，不走 daemon、不碰硬件、不入库 FLM。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("ep-cli-pack-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&d).unwrap();
    d
}

fn run_pack(args: &[&str], env_cache_dir: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_embedpilot"));
    cmd.args(args)
        .env("EMBEDPILOT_NO_AUTO_DAEMON", "1")
        .env("EMBEDPILOT_SKIP_USB_ENUM", "1")
        // 确保 EMBEDPILOT_PROBE_RS_TARGET_YAML 不影响测试
        .env_remove("EMBEDPILOT_PROBE_RS_TARGET_YAML");
    if let Some(dir) = env_cache_dir {
        cmd.env("EMBEDPILOT_TARGET_CACHE_DIR", dir);
    }
    cmd.output().expect("run embedpilot")
}

#[test]
fn pack_import_and_list_cli_work_offline_from_pack_zip_and_directory() {
    let src = PathBuf::from(r"D:\Documents\Workspaces\EmPilot\assets\packs\GD32F30x_DFP-2.2.1");
    if !src.is_dir() {
        return;
    }
    let work = temp_dir("cli");
    let cache_dir = work.join("cache");
    let zip_path = work.join("GigaDevice.GD32F30x_DFP-2.2.1.pack");

    {
        let f = fs::File::create(&zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for rel in [
            "GigaDevice.GD32F30x_DFP.pdsc",
            "Flash/GD32F30x_HD.FLM",
            "Flash/GD32F30x_CL.FLM",
            "Flash/GD32F30x_XD.FLM",
            "SVD/GD32F30x_HD.svd",
        ] {
            zw.start_file(rel, opts).unwrap();
            zw.write_all(&fs::read(src.join(rel)).unwrap()).unwrap();
        }
        zw.finish().unwrap();
    }

    // 1. `pack import <zip.pack> --target GD32F303VE --dir <cache> --json`
    let out = run_pack(
        &[
            "pack",
            "import",
            zip_path.to_str().unwrap(),
            "--target",
            "GD32F303VE",
            "--dir",
            cache_dir.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "stderr={:?}", out.stderr);
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["imported"][0]["family"], "GD32F30x Series");
    assert_eq!(val["imported"][0]["flash_algorithms_count"], 1);
    assert!(val["imported"][0]["svd_path"]
        .as_str()
        .unwrap()
        .ends_with(".svd"));
    let yaml_path = PathBuf::from(val["imported"][0]["yaml_path"].as_str().unwrap());
    assert!(yaml_path.is_file());

    // 2. `EMBEDPILOT_TARGET_CACHE_DIR` 指定缓存根目录执行 `pack list --json`
    let list_out = run_pack(&["pack", "list", "--json"], Some(&cache_dir));
    assert_eq!(list_out.status.code(), Some(0));
    let lv: serde_json::Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(lv["families"].as_array().unwrap().len(), 1);
    assert_eq!(lv["families"][0]["version"], "2.2.1");

    // 3. 目录导入（无 `--target`，导入整个 DFP）成功
    let dir_cache = work.join("dir_cache");
    let dir_out = run_pack(
        &[
            "pack",
            "import",
            src.to_str().unwrap(),
            "--dir",
            dir_cache.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_eq!(
        dir_out.status.code(),
        Some(0),
        "stderr={:?}",
        dir_out.stderr
    );
    let dv: serde_json::Value = serde_json::from_slice(&dir_out.stdout).unwrap();
    assert!(!dv["imported"].as_array().unwrap().is_empty());

    // 4. 不存在型号返回非 0 退出码与合法 JSON 错误，且不留下半成品缓存目录
    let bad_cache = work.join("bad_cache");
    let bad_out = run_pack(
        &[
            "pack",
            "import",
            src.to_str().unwrap(),
            "--target",
            "GD32F303ZZZ",
            "--dir",
            bad_cache.to_str().unwrap(),
            "--json",
        ],
        None,
    );
    assert_ne!(bad_out.status.code(), Some(0));
    let ev: serde_json::Value = serde_json::from_slice(&bad_out.stdout).unwrap();
    assert_eq!(ev["code"], "TARGET_NOT_SUPPORTED");
    assert!(fs::read_dir(&bad_cache).map(|d| d.count()).unwrap_or(0) == 0);

    let _ = fs::remove_dir_all(&work);
}
