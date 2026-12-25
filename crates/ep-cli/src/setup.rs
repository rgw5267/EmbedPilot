//! `embedpilot setup`：纯本地环境初始化辅助（默认 dry-run 只读预览，`--apply` 才写入）。
//!
//! 只操作 HKCU 用户环境变量（或调用方注入的临时注册表子键）与本地 skills 目录，
//! 绝不连接 daemon、不枚举 USB 探针、不启动 GDB Server、不打开串口。

use std::path::{Path, PathBuf};

use ep_core::ErrorInfo;
use serde_json::{json, Value};

use crate::args::SetupArgs;

const DEFAULT_PATH_SUBKEY: &str = "Environment";
const SVD_HINT: &str = "EmbedPilot 不做 SVD 自动绑定：请显式通过全局 --svd <芯片.SVD>（或 --file）传入 SVD 路径；缺少芯片 Flash 算法时先用 `embedpilot pack import <芯片DFP.pack> --target <型号>` 导入 CMSIS-Pack 缓存。";

#[derive(Debug, Clone)]
pub struct SetupContext {
    /// HKCU 下的注册表子键（生产为 `Environment`，测试注入临时子键）。
    pub reg_subkey: String,
    /// 用户 home 目录（测试可注入临时目录，避免读取/改动真实用户目录）。
    pub home_dir: Option<PathBuf>,
    /// `embedpilot.exe` 完整路径。
    pub current_exe: PathBuf,
    /// 是否向系统广播 WM_SETTINGCHANGE（测试临时子键时关闭）。
    pub broadcast_change: bool,
}

impl SetupContext {
    pub fn from_env() -> Result<Self, ErrorInfo> {
        let current_exe = std::env::current_exe()
            .map_err(|err| ErrorInfo::internal(format!("获取当前可执行文件路径失败：{err}")))?;
        Ok(Self {
            reg_subkey: DEFAULT_PATH_SUBKEY.to_owned(),
            home_dir: home_dir(),
            current_exe,
            broadcast_change: true,
        })
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// 规范化 PATH 单条目用于大小写不敏感比较（去首尾空白与末尾斜杠/反斜杠）。
pub fn normalize_path_entry(entry: &str) -> String {
    entry
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

pub fn path_list_contains(path_value: &str, dir: &Path) -> bool {
    let target = normalize_path_entry(&dir.to_string_lossy());
    if target.is_empty() {
        return false;
    }
    path_value
        .split(';')
        .any(|part| normalize_path_entry(part) == target)
}

pub fn append_path_entry(path_value: &str, dir: &Path) -> String {
    let dir_str = dir.to_string_lossy();
    if path_list_contains(path_value, dir) {
        return path_value.to_owned();
    }
    let base = path_value.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
    if base.is_empty() {
        dir_str.into_owned()
    } else {
        format!("{base};{dir_str}")
    }
}

pub fn remove_path_entry(path_value: &str, dir: &Path) -> String {
    let target = normalize_path_entry(&dir.to_string_lossy());
    path_value
        .split(';')
        .filter(|part| normalize_path_entry(part) != target)
        .collect::<Vec<_>>()
        .join(";")
}

/// 计算 `--install-skill` 未指定 `--skill-dir` 时的目标 skills 根目录列表。
/// 主目标 `~/.claude/skills`（当 `~/.claude` 存在时），以及已存在的其它客户端 skills 目录。
pub fn default_setup_skill_roots(home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let Some(home) = home else {
        return roots;
    };
    let claude_home = home.join(".claude");
    let claude_skills = claude_home.join("skills");
    if claude_home.is_dir() || claude_skills.is_dir() {
        roots.push(claude_skills);
    }
    for rel in [".gemini/skills", ".codex/skills", ".cursor/skills"] {
        let candidate = home.join(rel);
        if candidate.is_dir() {
            roots.push(candidate);
        }
    }
    roots
}

pub fn run_setup(args: &SetupArgs) -> Result<Value, ErrorInfo> {
    let ctx = SetupContext::from_env()?;
    run_setup_with_context(args, &ctx)
}

pub fn run_setup_with_context(args: &SetupArgs, ctx: &SetupContext) -> Result<Value, ErrorInfo> {
    let exe_dir = ctx
        .current_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    let explicit_path_action = args.add_to_path || args.remove_from_path;
    let explicit_skill_action = args.install_skill || args.skill_dir.is_some();
    let bare_invocation = !explicit_path_action && !explicit_skill_action;

    // 读取用户 Path（只读）。非 Windows 或临时键不存在时返回空串。
    let (user_path_raw, _path_type) = read_user_path(&ctx.reg_subkey)?;
    let path_already_configured = path_list_contains(&user_path_raw, &exe_dir);

    let skill_roots = if let Some(dir) = args
        .skill_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        vec![PathBuf::from(dir)]
    } else {
        default_setup_skill_roots(ctx.home_dir.as_deref())
    };

    let mut warnings: Vec<String> = Vec::new();
    let mut actions: Vec<Value> = Vec::new();

    if bare_invocation {
        warnings.push(
            "当前为预览摘要：未指定 --add-to-path / --remove-from-path / --install-skill（或 --skill-dir），即使加 --apply 也不会修改 PATH 或安装 Skill。"
                .to_owned(),
        );
        // 在裸 setup 预览里给出默认建议动作清单（均标记为建议/未选中）。
        actions.push(json!({
            "kind": "add_to_path",
            "status": if path_already_configured { "already_present" } else { "suggested" },
            "dir": exe_dir.display().to_string(),
            "detail": if path_already_configured {
                "用户 PATH 已包含该目录（如需加入 PATH 请显式传 --add-to-path）".to_owned()
            } else {
                format!("建议执行 `embedpilot setup --apply --add-to-path` 将 `{}` 加入 HKCU\\Environment\\Path", exe_dir.display())
            }
        }));
        if skill_roots.is_empty() {
            actions.push(json!({
                "kind": "install_skill",
                "status": "skipped",
                "detail": "未检测到已存在的客户端 skills 目录，建议显式指定 --skill-dir"
            }));
        } else {
            for root in &skill_roots {
                actions.push(json!({
                    "kind": "install_skill",
                    "status": "suggested",
                    "target_dir": root.join("embedpilot").display().to_string(),
                    "skills_root": root.display().to_string(),
                    "detail": "建议执行 `embedpilot setup --apply --install-skill`（或加 --skill-dir）安装"
                }));
            }
        }
    } else {
        if args.add_to_path {
            actions.push(plan_or_apply_add_path(
                args.apply,
                ctx,
                &exe_dir,
                &user_path_raw,
                path_already_configured,
            )?);
        }
        if args.remove_from_path {
            actions.push(plan_or_apply_remove_path(
                args.apply,
                ctx,
                &exe_dir,
                &user_path_raw,
                path_already_configured,
            )?);
        }
        if explicit_skill_action {
            if skill_roots.is_empty() {
                warnings.push(
                    "未检测到可写的默认客户端 skills 目录（~/.claude、~/.gemini/skills、~/.codex/skills、~/.cursor/skills），未自动创建任何目录；请用 --skill-dir <目录> 显式指定。"
                        .to_owned(),
                );
                actions.push(json!({
                    "kind": "install_skill",
                    "status": "skipped",
                    "detail": "无默认客户端 skills 目标，跳过安装；请指定 --skill-dir"
                }));
            } else {
                for root in &skill_roots {
                    actions.push(apply_one_skill(args.apply, root)?);
                }
            }
        }
    }

    if args.apply
        && (args.add_to_path || args.remove_from_path)
        && actions.iter().any(|a| {
            (a["kind"] == "add_to_path" || a["kind"] == "remove_from_path")
                && a["status"] == "applied"
        })
    {
        warnings.push(
            "用户 PATH 已更新并广播 WM_SETTINGCHANGE：已打开的终端不会自动继承新 PATH，请新开终端后验证 `embedpilot --version`。"
                .to_owned(),
        );
    } else if args.apply
        && actions.iter().any(|a| {
            (a["kind"] == "add_to_path" || a["kind"] == "remove_from_path")
                && a["status"] == "already_present"
        })
    {
        warnings
            .push("PATH 无需变更；如当前终端仍找不到 embedpilot，请新开终端后重试。".to_owned());
    }

    // 纯文件/工具可用性只读摘要（不启动任何进程、不枚举 USB 探针）。
    let jlink_gdb = ep_probe::find_jlink_gdb_server();
    let jlink_exe = ep_probe::find_jlink_exe();
    let openocd = ep_probe::find_openocd();
    let environment_tools = json!({
        "jlink_gdb_server": { "found": jlink_gdb.found, "path": jlink_gdb.path },
        "jlink_exe": { "found": jlink_exe.found, "path": jlink_exe.path },
        "openocd": { "found": openocd.found, "path": openocd.path },
        "note": "仅检查本地可执行文件是否存在（不启动 GDB Server、不打开探针、不枚举 USB）。如需完整主机自检可运行 `embedpilot doctor --json`（默认也不开 USB）。"
    });

    let applied = args.apply;

    let path_now_configured = if args.apply && !bare_invocation {
        read_user_path(&ctx.reg_subkey)
            .map(|(v, _)| path_list_contains(&v, &exe_dir))
            .unwrap_or(path_already_configured)
    } else {
        path_already_configured
    };

    Ok(json!({
        "dry_run": !args.apply,
        "applied": applied,
        "actions": actions,
        "current_exe": ctx.current_exe.display().to_string(),
        "exe_dir": exe_dir.display().to_string(),
        "path_already_configured": path_now_configured,
        "skill_targets": skill_roots.iter().map(|p| p.join("embedpilot").display().to_string()).collect::<Vec<_>>(),
        "environment_tools": environment_tools,
        "svd_hint": SVD_HINT,
        "warnings": warnings,
    }))
}

fn plan_or_apply_add_path(
    apply: bool,
    ctx: &SetupContext,
    exe_dir: &Path,
    user_path_raw: &str,
    already: bool,
) -> Result<Value, ErrorInfo> {
    #[cfg(not(windows))]
    {
        let _ = (apply, ctx, exe_dir, user_path_raw, already);
        return Ok(unsupported_path_action(
            "add_to_path",
            exe_dir,
            "export PATH=\"<exe_dir>:$PATH\"",
        ));
    }
    #[cfg(windows)]
    {
        if already {
            return Ok(json!({
                "kind": "add_to_path",
                "status": "already_present",
                "dir": exe_dir.display().to_string(),
                "detail": "HKCU\\Environment\\Path 已包含该目录，不重复添加"
            }));
        }
        if !apply {
            return Ok(json!({
                "kind": "add_to_path",
                "status": "planned",
                "dir": exe_dir.display().to_string(),
                "detail": format!("预览：将把 `{}` 追加到用户 PATH（保留原有 %VAR% 不展开）", exe_dir.display())
            }));
        }
        let new_value = append_path_entry(user_path_raw, exe_dir);
        write_user_path(&ctx.reg_subkey, &new_value, false)?;
        if ctx.broadcast_change && ctx.reg_subkey == DEFAULT_PATH_SUBKEY {
            broadcast_environment_change();
        }
        Ok(json!({
            "kind": "add_to_path",
            "status": "applied",
            "dir": exe_dir.display().to_string(),
            "detail": format!("已追加到用户 PATH：{}", exe_dir.display())
        }))
    }
}

fn plan_or_apply_remove_path(
    apply: bool,
    ctx: &SetupContext,
    exe_dir: &Path,
    user_path_raw: &str,
    already: bool,
) -> Result<Value, ErrorInfo> {
    #[cfg(not(windows))]
    {
        let _ = (apply, ctx, exe_dir, user_path_raw, already);
        return Ok(unsupported_path_action(
            "remove_from_path",
            exe_dir,
            "请从 shell 配置文件中手动移除对应 PATH 导出项",
        ));
    }
    #[cfg(windows)]
    {
        if !already {
            return Ok(json!({
                "kind": "remove_from_path",
                "status": "already_present",
                "dir": exe_dir.display().to_string(),
                "detail": "用户 PATH 中本就不含该目录，无需移除"
            }));
        }
        if !apply {
            return Ok(json!({
                "kind": "remove_from_path",
                "status": "planned",
                "dir": exe_dir.display().to_string(),
                "detail": format!("预览：将从用户 PATH 移除 `{}`", exe_dir.display())
            }));
        }
        let new_value = remove_path_entry(user_path_raw, exe_dir);
        write_user_path(&ctx.reg_subkey, &new_value, false)?;
        if ctx.broadcast_change && ctx.reg_subkey == DEFAULT_PATH_SUBKEY {
            broadcast_environment_change();
        }
        Ok(json!({
            "kind": "remove_from_path",
            "status": "applied",
            "dir": exe_dir.display().to_string(),
            "detail": format!("已从用户 PATH 移除：{}", exe_dir.display())
        }))
    }
}

#[cfg(not(windows))]
fn unsupported_path_action(kind: &str, exe_dir: &Path, hint: &str) -> Value {
    json!({
        "kind": kind,
        "status": "unsupported",
        "dir": exe_dir.display().to_string(),
        "detail": format!("非 Windows 平台不修改注册表/dotfile（{hint}）。当前 shell 可执行：export PATH=\"{}:$PATH\"", exe_dir.display())
    })
}

fn apply_one_skill(apply: bool, root: &Path) -> Result<Value, ErrorInfo> {
    let target_dir = root.join("embedpilot");
    if !apply {
        return Ok(json!({
            "kind": "install_skill",
            "status": "planned",
            "skills_root": root.display().to_string(),
            "target_dir": target_dir.display().to_string(),
            "detail": "预览：将把内嵌 SKILL.md 与 references 干净替换到该目录（不影响兄弟 skill）"
        }));
    }
    let root_str = root.to_string_lossy().to_string();
    let res = crate::skill_install::install_skill(Some(&root_str))?;
    Ok(json!({
        "kind": "install_skill",
        "status": "applied",
        "skills_root": root.display().to_string(),
        "target_dir": res["target_dir"].as_str().unwrap_or(""),
        "file_count": res["file_count"].as_u64().unwrap_or(0),
        "detail": format!("已安装内嵌 Skill 到 {}", target_dir.display())
    }))
}

#[cfg(windows)]
fn read_user_path(subkey: &str) -> Result<(String, bool), ErrorInfo> {
    use winreg::enums::{HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ};
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let key = match hkcu.open_subkey(subkey) {
        Ok(k) => k,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok((String::new(), true));
        }
        Err(err) => {
            return Err(ErrorInfo::internal(format!(
                "打开注册表 HKCU\\{subkey} 失败：{err}"
            )))
        }
    };
    match key.get_raw_value("Path") {
        Ok(val) => {
            if val.vtype != REG_SZ && val.vtype != REG_EXPAND_SZ {
                return Err(ErrorInfo::internal(format!(
                    "HKCU\\{subkey}\\Path 类型不是 REG_SZ/REG_EXPAND_SZ"
                )));
            }
            let units: Vec<u16> = val
                .bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let trimmed = units
                .iter()
                .rposition(|u| *u != 0)
                .map(|idx| &units[..=idx])
                .unwrap_or(&[]);
            let s = String::from_utf16_lossy(trimmed);
            Ok((s, val.vtype == REG_EXPAND_SZ))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok((String::new(), true)),
        Err(err) => Err(ErrorInfo::internal(format!(
            "读取 HKCU\\{subkey}\\Path 失败：{err}"
        ))),
    }
}

#[cfg(not(windows))]
fn read_user_path(_subkey: &str) -> Result<(String, bool), ErrorInfo> {
    // 非 Windows 下用当前进程 PATH 做只读展示，不做任何写入。
    Ok((std::env::var("PATH").unwrap_or_default(), false))
}

#[cfg(windows)]
fn write_user_path(subkey: &str, value: &str, is_reg_sz: bool) -> Result<(), ErrorInfo> {
    use winreg::enums::{HKEY_CURRENT_USER, REG_EXPAND_SZ, REG_SZ};
    use winreg::RegKey;
    use winreg::RegValue;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey(subkey).map_err(|err| {
        ErrorInfo::internal(format!("创建/打开注册表 HKCU\\{subkey} 失败：{err}"))
    })?;
    let bytes: Vec<u8> = value
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    let raw = RegValue {
        bytes,
        vtype: if is_reg_sz { REG_SZ } else { REG_EXPAND_SZ },
    };
    key.set_raw_value("Path", &raw)
        .map_err(|err| ErrorInfo::internal(format!("写入 HKCU\\{subkey}\\Path 失败：{err}")))
}

#[cfg(windows)]
#[allow(unsafe_code)]
// 安全说明：仅向系统广播只读 WM_SETTINGCHANGE 消息，lParam 指向本栈帧有效的宽字符串缓冲区，
// 并设置 5 秒 SMTO_ABORTIFHUNG 超时，不读写外部进程内存。
fn broadcast_environment_change() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };

    let wide: Vec<u16> = OsStr::new("Environment")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut result: usize = 0;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            wide.as_ptr() as _,
            SMTO_ABORTIFHUNG,
            5000,
            &mut result,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[cfg(windows)]
    struct RegKeyGuard(String);

    #[cfg(windows)]
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            use winreg::enums::HKEY_CURRENT_USER;
            use winreg::RegKey;
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let _ = hkcu.delete_subkey_all(&self.0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn apply_add_and_remove_path_use_only_injected_temp_subkey() {
        use winreg::enums::{HKEY_CURRENT_USER, REG_SZ};
        use winreg::{RegKey, RegValue};

        let subkey = format!(
            "Software\\EmbedPilot\\Test-{}-{}",
            std::process::id(),
            nonce()
        );
        let _guard = RegKeyGuard(subkey.clone());
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey(&subkey).unwrap();
        let orig = r"%USERPROFILE%\bin;C:\ExistingTool\";
        let bytes: Vec<u8> = orig
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        key.set_raw_value(
            "Path",
            &RegValue {
                bytes,
                vtype: REG_SZ,
            },
        )
        .unwrap();

        let tmp = std::env::temp_dir().join(format!("ep-setup-apply-{}", nonce()));
        fs::create_dir_all(&tmp).unwrap();
        let exe_dir = tmp.join("bin");
        let ctx = SetupContext {
            reg_subkey: subkey.clone(),
            home_dir: Some(tmp.clone()),
            current_exe: exe_dir.join("embedpilot.exe"),
            broadcast_change: false,
        };

        // Dry-run with --add-to-path and --install-skill --skill-dir must not write anything.
        let custom_skills = tmp.join("custom-skills");
        let dry_args = SetupArgs {
            add_to_path: true,
            install_skill: true,
            skill_dir: Some(custom_skills.to_string_lossy().into_owned()),
            ..SetupArgs::default()
        };
        let dry_out = run_setup_with_context(&dry_args, &ctx).unwrap();
        assert_eq!(dry_out["dry_run"], true);
        assert_eq!(read_user_path(&subkey).unwrap().0, orig);
        assert!(!custom_skills.exists());

        // Apply --add-to-path: preserves %VAR% literal, upgrades to REG_EXPAND_SZ.
        let add_args = SetupArgs {
            apply: true,
            add_to_path: true,
            ..SetupArgs::default()
        };
        let add_out = run_setup_with_context(&add_args, &ctx).unwrap();
        assert_eq!(add_out["dry_run"], false);
        assert_eq!(add_out["applied"], true);
        assert_eq!(add_out["path_already_configured"], true);
        let (after_add, is_expand) = read_user_path(&subkey).unwrap();
        assert!(is_expand);
        assert!(after_add.starts_with(r"%USERPROFILE%\bin;C:\ExistingTool\"));
        assert!(path_list_contains(&after_add, &exe_dir));

        // Idempotent second add -> already_present.
        let add_again = run_setup_with_context(&add_args, &ctx).unwrap();
        assert_eq!(add_again["actions"][0]["status"], "already_present");
        assert_eq!(read_user_path(&subkey).unwrap().0, after_add);

        // Apply --remove-from-path removes the dir and leaves rest intact.
        let rm_out = run_setup_with_context(
            &SetupArgs {
                apply: true,
                remove_from_path: true,
                ..SetupArgs::default()
            },
            &ctx,
        )
        .unwrap();
        assert_eq!(rm_out["actions"][0]["status"], "applied");
        let after_rm = read_user_path(&subkey).unwrap().0;
        assert!(!path_list_contains(&after_rm, &exe_dir));
        assert!(after_rm.contains(r"%USERPROFILE%\bin"));

        // Apply --skill-dir installs only <dir>/embedpilot and preserves sibling skill.
        fs::create_dir_all(custom_skills.join("other-skill")).unwrap();
        fs::write(custom_skills.join("other-skill/KEEP.txt"), b"keep").unwrap();
        let sk_out = run_setup_with_context(
            &SetupArgs {
                apply: true,
                skill_dir: Some(custom_skills.to_string_lossy().into_owned()),
                ..SetupArgs::default()
            },
            &ctx,
        )
        .unwrap();
        assert_eq!(sk_out["applied"], true);
        assert!(custom_skills.join("embedpilot/SKILL.md").is_file());
        assert!(custom_skills.join("other-skill/KEEP.txt").is_file());

        let _ = fs::remove_dir_all(&tmp);
    }

    fn nonce() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[test]
    fn path_entry_helpers_are_case_insensitive_and_preserve_vars() {
        let dir = Path::new(r"C:\Tools\EmbedPilot");
        assert!(path_list_contains(
            r"%USERPROFILE%\bin;C:\tools\embedpilot\;C:\other",
            dir
        ));
        let orig = r"%USERPROFILE%\bin;C:\other\";
        assert_eq!(
            append_path_entry(orig, dir),
            r"%USERPROFILE%\bin;C:\other\;C:\Tools\EmbedPilot"
        );
        assert_eq!(remove_path_entry(&append_path_entry(orig, dir), dir), orig);
        assert_eq!(append_path_entry("", dir), dir.to_string_lossy());
    }

    #[test]
    fn dry_run_never_touches_real_hkcu_environment_path() {
        #[cfg(windows)]
        {
            let real_before = read_user_path("Environment").unwrap().0;
            for args in [
                SetupArgs::default(),
                SetupArgs {
                    add_to_path: true,
                    install_skill: true,
                    ..SetupArgs::default()
                },
                SetupArgs {
                    remove_from_path: true,
                    install_skill: true,
                    ..SetupArgs::default()
                },
            ] {
                let tmp_home = std::env::temp_dir().join(format!("ep-setup-home-{}", nonce()));
                fs::create_dir_all(tmp_home.join(".claude/skills")).unwrap();
                let ctx = SetupContext {
                    reg_subkey: format!(
                        "Software\\EmbedPilot\\Test-{}-{}",
                        std::process::id(),
                        nonce()
                    ),
                    home_dir: Some(tmp_home.clone()),
                    current_exe: tmp_home.join("bin/embedpilot.exe"),
                    broadcast_change: false,
                };
                let out = run_setup_with_context(&args, &ctx).unwrap();
                assert_eq!(out["dry_run"], true);
                assert_eq!(out["applied"], false);
                assert!(!tmp_home.join(".claude/skills/embedpilot").exists());
                let _ = fs::remove_dir_all(&tmp_home);
            }
            let real_after = read_user_path("Environment").unwrap().0;
            assert_eq!(real_before, real_after, "dry-run 不得修改真实 HKCU Path");
        }
    }

    #[test]
    fn skill_targets_prefer_claude_and_existing_sibling_clients() {
        let tmp = std::env::temp_dir().join(format!("ep-setup-targets-{}", nonce()));
        let home = tmp.join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".gemini/skills")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap(); // skills 不存在 -> 不列入
        let roots = default_setup_skill_roots(Some(&home));
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0], home.join(".claude/skills"));
        assert_eq!(roots[1], home.join(".gemini/skills"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
