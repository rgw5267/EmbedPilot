#!/usr/bin/env python3
"""EmbedPilot 绿色发布包打包脚本（仅 Python 标准库，跨平台可运行）。

用法：
  python scripts/package_release.py
  python scripts/package_release.py --skip-build --profile debug --out-dir target/pkg-smoke

stdout 最后一行输出 JSON：
  {"ok": true, "zip": ..., "sha256": ..., "size_bytes": ..., "files": [...], "project_license_present": bool}
"""

from __future__ import annotations

import argparse
import fnmatch
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile

REPO_ROOT = Path(__file__).resolve().parents[1]

FORBIDDEN_EXACT_NAMES = {"jlinkarm.dll"}
FORBIDDEN_GLOBS = ("jlink*.dll", "jlinkgdbserver*", "*.pack", "*.flm")
FORBIDDEN_DIR_NAMES = {".git", "target"}


def find_repo_root(start: Path | None = None) -> Path:
    cur = (start or Path(__file__)).resolve()
    for candidate in [cur, *cur.parents]:
        if (candidate / "Cargo.toml").is_file() and (candidate / "crates").is_dir():
            return candidate
    return REPO_ROOT


def parse_workspace_version(repo_root: Path) -> str:
    cargo_toml = repo_root / "Cargo.toml"
    text = cargo_toml.read_text(encoding="utf-8")
    try:
        import tomllib

        data = tomllib.loads(text)
        version = data.get("workspace", {}).get("package", {}).get("version")
        if isinstance(version, str) and version.strip():
            return version.strip()
    except Exception:
        pass
    in_section = False
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if line.startswith("["):
            in_section = line == "[workspace.package]"
            continue
        if in_section and line.startswith("version"):
            m = re.search(r'version\s*=\s*"([^"]+)"', line)
            if m:
                return m.group(1)
    raise RuntimeError(f"无法从 {cargo_toml} 的 [workspace.package] 解析 version")


def find_project_license(repo_root: Path) -> Path | None:
    for name in ("LICENSE", "LICENSE.md"):
        p = repo_root / name
        if p.is_file():
            return p
    return None


def cargo_metadata(repo_root: Path) -> dict:
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1"],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0:
        raise RuntimeError(f"cargo metadata 失败（exit {proc.returncode}）：{proc.stderr.strip()}")
    return json.loads(proc.stdout)


def _collect_license_files(pkg_dir: Path) -> list[Path]:
    found: list[Path] = []
    if not pkg_dir.is_dir():
        return found
    for child in sorted(pkg_dir.iterdir(), key=lambda p: p.name.lower()):
        if not child.is_file():
            continue
        upper = child.name.upper()
        if upper.startswith("LICENSE") or upper.startswith("COPYING") or upper.startswith("NOTICE"):
            found.append(child)
    return found


def build_third_party_licenses_text(metadata: dict, repo_root: Path) -> str:
    workspace_ids = set(metadata.get("workspace_members", []))
    packages = metadata.get("packages", [])
    lines: list[str] = [
        "# EmbedPilot 第三方许可证与组件政策汇总",
        "",
        "## 许可与第三方组件政策",
        "",
        "- **项目本体许可证**：由项目 owner 在正式发布前指定；若仓库根目录含 `LICENSE`/`LICENSE.md`，已随包附上。本文件不替代项目许可证。",
        "- **Rust crate 依赖**：下列各 crate 保留其各自的开源许可证（以各 crate 包内 LICENSE/COPYING/NOTICE 原文为准，下方附包名、版本、`license` 字段与许可证文件原文）。",
        "- **SEGGER J-Link 软件**（`JLinkGDBServerCL.exe`、`JLink.exe`、`JLinkARM.dll` 等）**不随本包分发**：J-Link 用户须自行安装 SEGGER 官方 J-Link Software and Documentation Pack。",
        "- **厂商 CMSIS-Pack / `.FLM` Flash 算法 / 厂商 SDK / SVD 文件不随本包分发**：用户通过 `embedpilot pack import` 自行导入厂商官方 DFP 获取。",
        "- **第三方 RTOS 内核源码不随二进制分发**：例程引用的内核由仓库 `scripts/fetch-rtos-kernels.ps1` 拉取到仓库外缓存目录。",
        "",
        "## 示例固件引用的第三方 RTOS 内核许可证",
        "",
        "| RTOS 内核 | 参考版本 | 许可证 | 说明 |",
        "|---|---|---|---|",
        "| FreeRTOS | V10.4.3（厂商套件内）/ Kernel v11.x | MIT | 内核源码未随二进制分发；可由 `examples/freertos-fixture` 配合 `FREERTOS_KERNEL_DIR` 构建 |",
        "| CMSIS-RTOS RTX5 | v5.9.0 | Apache-2.0 | 内核源码未随二进制分发；拉取脚本见仓库 `scripts/fetch-rtos-kernels.ps1` |",
        "| Eclipse ThreadX | v6.4.2_rel | MIT | 内核源码未随二进制分发；拉取脚本见仓库 `scripts/fetch-rtos-kernels.ps1` |",
        "| RT-Thread | v5.2.2 | Apache-2.0 | 内核源码未随二进制分发；拉取脚本见仓库 `scripts/fetch-rtos-kernels.ps1` |",
        "| Zephyr | v4.1.0 | Apache-2.0（另含模块 cmsis Apache-2.0、hal_gigadevice BSD-3-Clause） | 内核源码未随二进制分发；拉取脚本见仓库 `scripts/fetch-rtos-kernels.ps1` |",
        "",
        "## Rust 依赖 crate 许可证明细",
        "",
    ]

    external = [p for p in packages if p.get("id") not in workspace_ids and p.get("source")]
    external.sort(key=lambda p: (p["name"].lower(), p["version"]))
    for pkg in external:
        manifest_path = pkg.get("manifest_path")
        pkg_dir = Path(manifest_path).parent if manifest_path else Path("")
        lic_files = _collect_license_files(pkg_dir)
        lic_field = pkg.get("license") or pkg.get("license_file") or "（未声明 license 字段）"
        lines.append(f"### {pkg['name']} {pkg['version']}（license: `{lic_field}`）")
        lines.append("")
        if not lic_files:
            lines.append("（该 crate 包目录内未找到 LICENSE*/COPYING*/NOTICE* 文件，请以其上游仓库声明为准。）")
            lines.append("")
        for lf in lic_files:
            try:
                raw = lf.read_text(encoding="utf-8", errors="replace")
            except OSError as exc:
                raw = f"（读取失败：{exc}）"
            if len(raw) > 131072:
                raw = raw[:131072] + "\n...（单文件超长，已截断）\n"
            lines.append(f"#### 文件 `{lf.name}`")
            lines.append("")
            lines.append("```text")
            lines.append(raw.rstrip())
            lines.append("```")
            lines.append("")
    return "\n".join(lines)


def is_forbidden_rel_path(rel_posix: str) -> str | None:
    parts = rel_posix.split("/")
    for part in parts[:-1]:
        if part.lower() in FORBIDDEN_DIR_NAMES:
            return f"禁止包含目录 `{part}`"
    name = parts[-1]
    lower = name.lower()
    if lower in FORBIDDEN_EXACT_NAMES:
        return f"禁止包含文件 `{name}`"
    for pat in FORBIDDEN_GLOBS:
        if fnmatch.fnmatch(lower, pat):
            return f"命中禁入模式 `{pat}`"
    if lower.endswith(".obj") or lower.endswith(".o"):
        return "禁止包含目标中间文件"
    return None


def assert_staging_clean(staging_dir: Path) -> None:
    violations: list[str] = []
    for p in sorted(staging_dir.rglob("*")):
        rel = p.relative_to(staging_dir).as_posix()
        reason = is_forbidden_rel_path(rel)
        if reason:
            violations.append(f"{rel}: {reason}")
    if violations:
        raise RuntimeError("发布包暂存目录包含禁入内容，已中止打包：\n" + "\n".join(violations))


def locate_binary(repo_root: Path, profile: str, metadata: dict | None = None) -> Path:
    target_dir = Path(metadata["target_directory"]) if metadata and metadata.get("target_directory") else repo_root / "target"
    if os.environ.get("CARGO_TARGET_DIR"):
        ct = Path(os.environ["CARGO_TARGET_DIR"])
        target_dir = ct if ct.is_absolute() else repo_root / ct
    exe_name = "embedpilot.exe"
    exe = target_dir / profile / exe_name
    if not exe.is_file() and os.name == "nt":
        exe = target_dir / profile / "embedpilot.exe"
    if not exe.is_file():
        raise FileNotFoundError(f"找不到 {profile} 二进制 `{exe}`；请先执行对应 cargo build 或去掉 --skip-build。")
    return exe


def build_staging(
    repo_root: Path,
    out_dir: Path,
    version: str,
    binary_path: Path,
    metadata: dict,
) -> tuple[Path, bool]:
    stage_name = f"EmbedPilot-{version}-windows-x86_64"
    staging_dir = out_dir / stage_name
    if staging_dir.exists():
        shutil.rmtree(staging_dir)
    staging_dir.mkdir(parents=True, exist_ok=True)

    shutil.copy2(binary_path, staging_dir / "embedpilot.exe")

    readme_src = repo_root / "packaging" / "README-快速上手.md"
    if not readme_src.is_file():
        raise FileNotFoundError(f"缺少绿色包 README 模板：{readme_src}")
    shutil.copy2(readme_src, staging_dir / "README.md")

    docs_dst = staging_dir / "docs"
    docs_dst.mkdir(parents=True, exist_ok=True)
    tutorial_src = repo_root / "docs" / "用户指南与实战教程.md"
    if tutorial_src.is_file():
        shutil.copy2(tutorial_src, docs_dst / "用户指南与实战教程.md")

    rtos_readme = repo_root / "examples" / "rtos" / "README.md"
    if rtos_readme.is_file():
        shutil.copy2(rtos_readme, staging_dir / "examples-rtos-README.md")

    skill_src_root = repo_root / "skills" / "embedpilot"
    skill_dst_root = staging_dir / "skills" / "embedpilot"
    (skill_dst_root / "references").mkdir(parents=True, exist_ok=True)
    shutil.copy2(skill_src_root / "SKILL.md", skill_dst_root / "SKILL.md")
    for ref in sorted((skill_src_root / "references").glob("*.md")):
        shutil.copy2(ref, skill_dst_root / "references" / ref.name)

    lic_text = build_third_party_licenses_text(metadata, repo_root)
    (staging_dir / "THIRD_PARTY_LICENSES.md").write_text(lic_text, encoding="utf-8", newline="\n")

    project_license = find_project_license(repo_root)
    if project_license is not None:
        shutil.copy2(project_license, staging_dir / "LICENSE")
        project_license_present = True
    else:
        project_license_present = False
        print(
            "=" * 72
            + "\n[醒目警告] 仓库根目录未找到 LICENSE 或 LICENSE.md：本包不附带项目许可证。\n"
            + "请由项目 owner 选定许可证后放入根目录再重新打包（脚本不会伪造许可证）。\n"
            + "=" * 72,
            file=sys.stderr,
            flush=True,
        )

    assert_staging_clean(staging_dir)
    return staging_dir, project_license_present


def write_zip(staging_dir: Path, out_dir: Path) -> tuple[Path, str, int, list[str]]:
    zip_path = out_dir / f"{staging_dir.name}.zip"
    if zip_path.exists():
        zip_path.unlink()
    files: list[str] = []
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for p in sorted(staging_dir.rglob("*")):
            if not p.is_file():
                continue
            rel_inside = p.relative_to(staging_dir).as_posix()
            arcname = f"{staging_dir.name}/{rel_inside}"
            reason = is_forbidden_rel_path(arcname)
            if reason:
                raise RuntimeError(f"写入 zip 前自检发现禁入项 {arcname}: {reason}")
            # Fixed timestamp makes zip bytes (and SHA-256) reproducible across runs.
            info = zipfile.ZipInfo(arcname, date_time=(2024, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = 0o100644 << 16
            zf.writestr(info, p.read_bytes(), compress_type=zipfile.ZIP_DEFLATED, compresslevel=6)
            files.append(arcname)
    with zipfile.ZipFile(zip_path, "r") as zf:
        for info in zf.infolist():
            reason = is_forbidden_rel_path(info.filename)
            if reason:
                raise RuntimeError(f"zip 内禁入自检失败 {info.filename}: {reason}")
    digest = hashlib.sha256(zip_path.read_bytes()).hexdigest()
    sha_path = Path(str(zip_path) + ".sha256")
    sha_path.write_text(f"{digest}  {zip_path.name}\n", encoding="ascii", newline="\n")
    size_bytes = zip_path.stat().st_size
    files.sort()
    return zip_path, digest, size_bytes, files


def package_release(
    out_dir: Path,
    skip_build: bool = False,
    profile: str = "release",
    version: str | None = None,
    repo_root: Path | None = None,
) -> dict:
    repo_root = (repo_root or find_repo_root()).resolve()
    out_dir = out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    if profile not in ("release", "debug"):
        raise ValueError(f"不支持的 profile：{profile}（可选 release|debug）")

    version = version or parse_workspace_version(repo_root)

    if not skip_build:
        cmd = ["cargo", "build", "--bin", "embedpilot"]
        if profile == "release":
            cmd.append("--release")
        print(f"执行构建：{' '.join(cmd)}（cwd={repo_root}）", file=sys.stderr, flush=True)
        proc = subprocess.run(cmd, cwd=str(repo_root))
        if proc.returncode != 0:
            raise RuntimeError(f"cargo build 失败（exit {proc.returncode}）")

    metadata = cargo_metadata(repo_root)
    binary_path = locate_binary(repo_root, profile, metadata)

    # 先清理上次残留的同名 zip/sha256，避免误解
    stage_name = f"EmbedPilot-{version}-windows-x86_64"
    for stale in [out_dir / f"{stage_name}.zip", out_dir / f"{stage_name}.zip.sha256"]:
        if stale.exists():
            stale.unlink()

    staging_dir, project_license_present = build_staging(
        repo_root, out_dir, version, binary_path, metadata
    )
    zip_path, digest, size_bytes, files = write_zip(staging_dir, out_dir)
    return {
        "ok": True,
        "zip": str(zip_path),
        "sha256": digest,
        "size_bytes": size_bytes,
        "files": files,
        "project_license_present": project_license_present,
    }


def main(argv: list[str] | None = None) -> int:
    # Windows 英文区域默认 stdout/stderr 为 cp1252，输出中文文件名 JSON/警告前固定按 UTF-8 写出。
    for stream in (sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if callable(reconfigure):
            reconfigure(encoding="utf-8", errors="replace")

    parser = argparse.ArgumentParser(description="打包 EmbedPilot Windows x86_64 绿色发布 zip（仅标准库）")
    parser.add_argument("--out-dir", default="target/release-packages", help="输出目录（默认 target/release-packages）")
    parser.add_argument("--skip-build", action="store_true", help="跳过 cargo build，直接使用现成二进制")
    parser.add_argument("--profile", choices=["release", "debug"], default="release", help="cargo profile（默认 release）")
    parser.add_argument("--version", default=None, help="版本号（默认解析根 Cargo.toml [workspace.package] version）")
    args = parser.parse_args(argv)

    repo_root = find_repo_root()
    out_dir = Path(args.out_dir)
    if not out_dir.is_absolute():
        out_dir = repo_root / out_dir

    result = package_release(
        out_dir=out_dir,
        skip_build=args.skip_build,
        profile=args.profile,
        version=args.version,
        repo_root=repo_root,
    )
    print(json.dumps(result, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
