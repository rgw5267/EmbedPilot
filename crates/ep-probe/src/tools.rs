//! Host tool discovery for J-Link GDB Server, J-Link Commander and OpenOCD.
//!
//! Discovery is strictly read-only: it inspects environment variables, `PATH`
//! and common installation directories. It never runs installers, never
//! switches USB drivers (no Zadig / pnputil) and never executes the located
//! executables just to query their version.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Result of locating one external tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolLookup {
    pub name: String,
    pub found: bool,
    pub path: Option<String>,
    pub source: Option<String>,
    pub install_hint: String,
    pub candidates_checked: Vec<String>,
}

impl ToolLookup {
    pub fn not_found(name: &str, install_hint: &str, candidates: Vec<String>) -> Self {
        Self {
            name: name.to_owned(),
            found: false,
            path: None,
            source: None,
            install_hint: install_hint.to_owned(),
            candidates_checked: candidates,
        }
    }

    pub fn found(name: &str, path: PathBuf, source: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            found: true,
            path: Some(path.display().to_string()),
            source: Some(source.into()),
            install_hint: String::new(),
            candidates_checked: Vec::new(),
        }
    }
}

const JLINK_GDB_INSTALL_HINT: &str = "安装 SEGGER J-Link Software and Documentation Pack（保留官方驱动即可，无需 WinUSB），或设置环境变量 EMBEDPILOT_JLINK_GDB_SERVER 指向 JLinkGDBServerCL.exe；官方 jlink-gdb-server 后端不执行任何驱动替换";
const JLINK_EXE_INSTALL_HINT: &str = "安装 SEGGER J-Link Software and Documentation Pack（提供 JLink.exe 供 flash/erase 批处理使用），或设置 EMBEDPILOT_JLINK_EXE";
const OPENOCD_INSTALL_HINT: &str = "安装 OpenOCD（例如 xPack OpenOCD）并把 openocd 加入 PATH，或设置环境变量 EMBEDPILOT_OPENOCD 指向可执行文件";

/// Locate `JLinkGDBServerCL` via env override -> PATH -> common SEGGER dirs.
pub fn find_jlink_gdb_server() -> ToolLookup {
    let exe_names = if cfg!(windows) {
        vec!["JLinkGDBServerCL.exe", "JLinkGDBServerCL"]
    } else {
        vec!["JLinkGDBServerCL", "JLinkGDBServerCL.exe"]
    };
    find_tool(
        "JLinkGDBServerCL.exe",
        "EMBEDPILOT_JLINK_GDB_SERVER",
        &exe_names,
        jlink_common_dirs(),
        JLINK_GDB_INSTALL_HINT,
    )
}

/// Locate SEGGER `JLink.exe` (used for flash/erase batch scripts).
pub fn find_jlink_exe() -> ToolLookup {
    // If JLinkGDBServerCL was found via env/config, prefer a sibling JLink.exe
    // before scanning common directories.
    let mut common = Vec::new();
    if let Some(gdb) = lookup_existing_tool(
        "JLinkGDBServerCL.exe",
        "EMBEDPILOT_JLINK_GDB_SERVER",
        &["JLinkGDBServerCL.exe", "JLinkGDBServerCL"],
        Vec::new(),
    ) {
        if let Some(path) = gdb.path.as_deref() {
            if let Some(parent) = Path::new(path).parent() {
                common.push(parent.to_path_buf());
            }
        }
    }
    common.extend(jlink_common_dirs());
    let exe_names = if cfg!(windows) {
        vec!["JLink.exe", "JLink"]
    } else {
        vec!["JLinkExe", "JLink.exe"]
    };
    find_tool(
        "JLink.exe",
        "EMBEDPILOT_JLINK_EXE",
        &exe_names,
        common,
        JLINK_EXE_INSTALL_HINT,
    )
}

/// Locate `openocd` via env override -> PATH -> common directories.
pub fn find_openocd() -> ToolLookup {
    let exe_names = if cfg!(windows) {
        vec!["openocd.exe", "openocd"]
    } else {
        vec!["openocd", "openocd.exe"]
    };
    find_tool(
        "openocd",
        "EMBEDPILOT_OPENOCD",
        &exe_names,
        openocd_common_dirs(),
        OPENOCD_INSTALL_HINT,
    )
}

/// Locate a tool by environment override, `PATH` entries and extra directories.
fn find_tool(
    name: &str,
    env_key: &str,
    exe_names: &[&str],
    common_dirs: Vec<PathBuf>,
    install_hint: &str,
) -> ToolLookup {
    if let Some(found) = lookup_existing_tool(name, env_key, exe_names, common_dirs.clone()) {
        return found;
    }
    let mut checked = Vec::new();
    if let Ok(value) = std::env::var(env_key) {
        if !value.trim().is_empty() {
            checked.push(format!("{env_key}={value}"));
        }
    }
    for dir in std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        for exe in exe_names {
            checked.push(dir.join(exe).display().to_string());
        }
    }
    for dir in common_dirs {
        for exe in exe_names {
            checked.push(dir.join(exe).display().to_string());
        }
    }
    ToolLookup::not_found(name, install_hint, checked)
}

fn lookup_existing_tool(
    name: &str,
    env_key: &str,
    exe_names: &[&str],
    common_dirs: Vec<PathBuf>,
) -> Option<ToolLookup> {
    if let Ok(value) = std::env::var(env_key) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_file() {
                return Some(ToolLookup::found(name, candidate, format!("env:{env_key}")));
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for exe in exe_names {
                let candidate = dir.join(exe);
                if candidate.is_file() {
                    return Some(ToolLookup::found(name, candidate, "PATH"));
                }
            }
        }
    }
    for dir in common_dirs {
        for exe in exe_names {
            let candidate = dir.join(exe);
            if candidate.is_file() {
                return Some(ToolLookup::found(name, candidate, "common_dir"));
            }
        }
    }
    None
}

fn jlink_common_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        for base in [r"C:\Program Files\SEGGER", r"C:\Program Files (x86)\SEGGER"] {
            scan_versioned_subdirs(Path::new(base), "JLink", &mut dirs);
        }
    }
    #[cfg(target_os = "macos")]
    {
        scan_versioned_subdirs(Path::new("/Applications/SEGGER"), "JLink", &mut dirs);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for base in ["/opt/SEGGER", "/usr/local/SEGGER"] {
            scan_versioned_subdirs(Path::new(base), "JLink", &mut dirs);
        }
    }
    dirs
}

fn openocd_common_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    {
        for base in [
            r"C:\Program Files",
            r"C:\Program Files (x86)",
            r"C:\",
            r"C:\tools",
            r"C:\xpack-openocd",
        ] {
            let base_path = Path::new(base);
            scan_versioned_subdirs(base_path, "OpenOCD", &mut dirs);
            let xpack_bin = base_path.join("xpack-openocd").join("bin");
            if xpack_bin.is_dir() {
                dirs.push(xpack_bin);
            }
        }
        let userprofile = std::env::var_os("USERPROFILE").map(PathBuf::from);
        if let Some(home) = userprofile {
            let xpack_root = home.join(".espressif").join("tools");
            scan_versioned_subdirs(&xpack_root, "openocd", &mut dirs);
            for dir in dirs.clone() {
                if dir.ends_with("openocd") {
                    let bin = dir.join("bin");
                    if bin.join("openocd.exe").is_file() {
                        dirs.push(bin);
                    }
                }
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for base in ["/opt", "/usr/local", "/usr"] {
            scan_versioned_subdirs(Path::new(base), "openocd", &mut dirs);
        }
    }
    dirs
}

fn scan_versioned_subdirs(base: &Path, prefix: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut matched: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir()
                && name
                    .to_ascii_lowercase()
                    .starts_with(&prefix.to_ascii_lowercase())
            {
                Some(path)
            } else {
                None
            }
        })
        .collect();
    // Newest version stems sort last; check them first.
    matched.sort();
    matched.reverse();
    out.extend(matched);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn env_override_resolves_fake_jlink_gdb_server() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!(
            "embedpilot-tooltest-{}-{}",
            std::process::id(),
            crate::gdbrsp::GdbRspClient::checksum(b"tool")
        ));
        let _ = fs::create_dir_all(&dir);
        let exe_name = if cfg!(windows) {
            "JLinkGDBServerCL.exe"
        } else {
            "JLinkGDBServerCL"
        };
        let fake = dir.join(exe_name);
        fs::write(&fake, b"fake").unwrap();
        let prev = std::env::var_os("EMBEDPILOT_JLINK_GDB_SERVER");
        std::env::set_var("EMBEDPILOT_JLINK_GDB_SERVER", &fake);
        let lookup = find_jlink_gdb_server();
        match prev {
            Some(value) => std::env::set_var("EMBEDPILOT_JLINK_GDB_SERVER", value),
            None => std::env::remove_var("EMBEDPILOT_JLINK_GDB_SERVER"),
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(lookup.found);
        assert_eq!(
            lookup.source.as_deref(),
            Some("env:EMBEDPILOT_JLINK_GDB_SERVER")
        );
        assert!(lookup
            .path
            .as_deref()
            .is_some_and(|path| path.ends_with(exe_name)));
    }

    #[test]
    fn missing_tool_returns_install_hint_without_panicking() {
        let _guard = ENV_LOCK.lock().unwrap();
        let prev = std::env::var_os("EMBEDPILOT_OPENOCD");
        std::env::set_var(
            "EMBEDPILOT_OPENOCD",
            r"Z:\definitely-not-a-real-path\openocd.exe",
        );
        let lookup = find_openocd();
        match prev {
            Some(value) => std::env::set_var("EMBEDPILOT_OPENOCD", value),
            None => std::env::remove_var("EMBEDPILOT_OPENOCD"),
        }
        if !lookup.found {
            assert!(!lookup.install_hint.is_empty());
            assert!(lookup.install_hint.contains("EMBEDPILOT_OPENOCD"));
        }
    }
}
