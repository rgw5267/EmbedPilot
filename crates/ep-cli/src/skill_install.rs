//! `embedpilot skill install`: pure local file install of compile-time embedded
//! `skills/embedpilot/` directory. Never contacts the daemon or touches probes.

use std::fs;
use std::path::{Path, PathBuf};

use ep_core::ErrorInfo;
use serde_json::{json, Value};

include!(concat!(env!("OUT_DIR"), "/embedded_skill.rs"));

pub const EMBEDDED_FILES: &[(&str, &str)] = EMBEDDED_SKILL_FILES;

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Auto-detect candidate skills root directory in documented priority order:
/// 1. `<cwd>/.claude/skills` (when `.claude` exists)
/// 2. `~/.claude/skills` (when directory exists)
/// 3. `~/.gemini/skills` (Antigravity / Gemini CLI, when directory exists)
/// 4. `~/.codex/skills` (when directory exists)
/// 5. `~/.cursor/skills` (when directory exists)
pub fn detect_default_skills_dir() -> Option<PathBuf> {
    if let Ok(cwd) = std::env::current_dir() {
        let claude = cwd.join(".claude");
        if claude.is_dir() {
            return Some(claude.join("skills"));
        }
    }
    let home = home_dir()?;
    for sub in [
        ".claude/skills",
        ".gemini/skills",
        ".codex/skills",
        ".cursor/skills",
    ] {
        let candidate = home.join(sub);
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    None
}

/// Install embedded skill into `<skills_root>/embedpilot/`.
pub fn install_skill(dir_arg: Option<&str>) -> Result<Value, ErrorInfo> {
    let skills_root: PathBuf = match dir_arg.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => PathBuf::from(raw),
        None => detect_default_skills_dir().ok_or_else(|| {
            ErrorInfo::invalid_argument_with_next(
                "未检测到已存在的常见客户端 skills 目录（.claude/.gemini/.codex/.cursor），且未指定 --dir",
                "显式指定 skills 根目录：`embedpilot skill install --dir <SKILLS_ROOT> --json`（文件会安装到 <SKILLS_ROOT>/embedpilot/）",
            )
        })?,
    };

    if skills_root.parent().is_none() {
        return Err(
            ErrorInfo::invalid_argument("--dir 不能是磁盘根目录（如 C:\\ 或 /）").next_action(
                "传入具体的客户端 skills 目录路径，例如 `./.claude/skills` 或 `path/to/skills`",
            ),
        );
    }
    if skills_root.exists() && !skills_root.is_dir() {
        return Err(ErrorInfo::invalid_argument(format!(
            "--dir 指向的路径 `{}` 不是目录",
            skills_root.display()
        )));
    }

    let target_dir = skills_root.join("embedpilot");
    // Defense-in-depth: never delete anything outside a leaf named `embedpilot`
    // inside the requested skills root.
    if target_dir.file_name().and_then(|s| s.to_str()) != Some("embedpilot") {
        return Err(ErrorInfo::internal(
            "内部错误：目标 skill 目录名不是 embedpilot",
        ));
    }
    let normalized_root = skills_root
        .canonicalize()
        .unwrap_or_else(|_| skills_root.clone());
    let normalized_target = target_dir
        .canonicalize()
        .unwrap_or_else(|_| target_dir.clone());
    if normalized_target == normalized_root || !normalized_target.starts_with(&normalized_root) {
        // When target doesn't exist yet canonicalize may differ only by leaf; check parent.
        if target_dir.parent() != Some(skills_root.as_path()) {
            return Err(ErrorInfo::invalid_argument(
                "拒绝写入非预期目标目录（路径校验失败）",
            ));
        }
    }

    fs::create_dir_all(&skills_root).map_err(|err| {
        ErrorInfo::invalid_argument(format!(
            "无法创建 skills 根目录 `{}`：{err}",
            skills_root.display()
        ))
    })?;

    if target_dir.exists() {
        fs::remove_dir_all(&target_dir).map_err(|err| {
            ErrorInfo::new(
                ep_core::codes::PROBE_ERROR,
                ep_core::ErrorCategory::Target,
                format!("清理旧 skill 目录 `{}` 失败：{err}", target_dir.display()),
            )
            .next_action("检查目录权限或是否有其它进程占用该目录中的文件后重试")
        })?;
    }
    fs::create_dir_all(&target_dir).map_err(|err| {
        ErrorInfo::new(
            ep_core::codes::PROBE_ERROR,
            ep_core::ErrorCategory::Target,
            format!("创建 skill 目录 `{}` 失败：{err}", target_dir.display()),
        )
    })?;

    let mut written_files = Vec::new();
    for (rel_path, content) in EMBEDDED_FILES {
        let rel = Path::new(rel_path);
        if rel.is_absolute() || rel_path.contains("..") {
            return Err(ErrorInfo::internal(format!("非法内嵌路径 `{rel_path}`")));
        }
        let dest = target_dir.join(rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                ErrorInfo::new(
                    ep_core::codes::PROBE_ERROR,
                    ep_core::ErrorCategory::Target,
                    format!("创建子目录 `{}` 失败：{err}", parent.display()),
                )
            })?;
        }
        fs::write(&dest, content.as_bytes()).map_err(|err| {
            ErrorInfo::new(
                ep_core::codes::PROBE_ERROR,
                ep_core::ErrorCategory::Target,
                format!("写入文件 `{}` 失败：{err}", dest.display()),
            )
        })?;
        written_files.push(rel_path.to_owned());
    }

    Ok(json!({
        "installed": true,
        "skill_name": "embedpilot",
        "target_dir": target_dir.display().to_string(),
        "files": written_files,
        "file_count": written_files.len(),
    }))
}
