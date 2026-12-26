#!/usr/bin/env python3
"""Offline unit tests for scripts/package_release.py (stdlib unittest only).

运行方式：
  python -m unittest
  python scripts/test_package_release.py --skip-build

加 `--skip-build` 时要求已存在 `target/debug/embedpilot.exe`（CI 在测试前先 `cargo build --bin embedpilot`）；
未加 `--skip-build` 时始终执行一次 `cargo build --bin embedpilot`（Cargo 增量检查很快，避免复用不含新命令的旧二进制）。
全程仅执行本地 CLI 命令（--version / skill install / setup dry-run），不连探针、不开串口。
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import package_release  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[1]
_SKIP_BUILD_REQUESTED = "--skip-build" in sys.argv or os.environ.get("EMBEDPILOT_PKG_TEST_SKIP_BUILD") == "1"


def _debug_exe_path() -> Path:
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", str(REPO_ROOT / "target")))
    if not target_dir.is_absolute():
        target_dir = REPO_ROOT / target_dir
    return target_dir / "debug" / "embedpilot.exe"


class PackageReleaseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        exe = _debug_exe_path()
        if _SKIP_BUILD_REQUESTED:
            if not exe.is_file():
                raise AssertionError(f"指定了 --skip-build 但找不到 debug 二进制 {exe}，请先运行 cargo build --bin embedpilot")
        else:
            subprocess.run(["cargo", "build", "--bin", "embedpilot"], cwd=str(REPO_ROOT), check=True)

        cls._tmp = tempfile.TemporaryDirectory(prefix="ep-pkg-test-")
        cls.out_dir = Path(cls._tmp.name) / "packages"
        cls.result = package_release.package_release(
            out_dir=cls.out_dir,
            skip_build=True,
            profile="debug",
            repo_root=REPO_ROOT,
        )
        cls.zip_path = Path(cls.result["zip"])

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def test_cli_last_line_json_and_sha256_match(self) -> None:
        self.assertTrue(self.result["ok"])
        self.assertTrue(self.zip_path.is_file())
        sha_file = Path(str(self.zip_path) + ".sha256")
        self.assertTrue(sha_file.is_file())
        actual_sha = hashlib.sha256(self.zip_path.read_bytes()).hexdigest()
        self.assertEqual(self.result["sha256"], actual_sha)
        self.assertIn(actual_sha, sha_file.read_text(encoding="utf-8"))
        self.assertEqual(self.result["size_bytes"], self.zip_path.stat().st_size)

        expected_license_present = package_release.find_project_license(REPO_ROOT) is not None
        self.assertEqual(self.result["project_license_present"], expected_license_present)

        # Also verify CLI entrypoint last-line JSON contract.
        cli_out_dir = Path(self._tmp.name) / "cli-packages"
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPT_DIR / "package_release.py"),
                "--skip-build",
                "--profile",
                "debug",
                "--out-dir",
                str(cli_out_dir),
            ],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        self.assertEqual(proc.returncode, 0, f"stdout={proc.stdout}\nstderr={proc.stderr}")
        last_line = [ln for ln in proc.stdout.splitlines() if ln.strip()][-1]
        data = json.loads(last_line)
        self.assertTrue(data["ok"])
        self.assertEqual(data["sha256"], actual_sha)
        self.assertEqual(data["project_license_present"], expected_license_present)

    def test_zip_structure_and_forbidden_entries(self) -> None:
        version = package_release.parse_workspace_version(REPO_ROOT)
        root_prefix = f"EmbedPilot-{version}-windows-x86_64/"
        with zipfile.ZipFile(self.zip_path) as zf:
            names = zf.namelist()
            self.assertTrue(all(n.startswith(root_prefix) for n in names))
            rel_names = {n[len(root_prefix):] for n in names}
            for required in [
                "embedpilot.exe",
                "README.md",
                "docs/用户指南与实战教程.md",
                "examples-rtos-README.md",
                "skills/embedpilot/SKILL.md",
                "THIRD_PARTY_LICENSES.md",
            ]:
                self.assertIn(required, rel_names, f"zip 缺少 {required}")

            for n in names:
                self.assertIsNone(package_release.is_forbidden_rel_path(n), f"禁入文件混入 zip: {n}")
                low = n.lower()
                self.assertNotIn("jlink", Path(low).name, f"不应包含任何 JLink 文件: {n}")
                self.assertFalse(low.endswith((".pack", ".flm")))
                self.assertNotIn(".git/", low)

            lic_text = zf.read(root_prefix + "THIRD_PARTY_LICENSES.md").decode("utf-8")
            self.assertGreater(len(lic_text), 2000)
            for crate in ["serde", "clap", "probe-rs"]:
                self.assertIn(crate, lic_text)
            for rtos in ["FreeRTOS", "RTX5", "ThreadX", "RT-Thread", "Zephyr"]:
                self.assertIn(rtos, lic_text)

            skill_text = zf.read(root_prefix + "skills/embedpilot/SKILL.md").decode("utf-8")
            self.assertNotIn("rgw52", skill_text)
            self.assertNotIn("C:\\Users\\rgw52", skill_text)
            readme_text = zf.read(root_prefix + "README.md").decode("utf-8")
            self.assertNotIn("rgw52", readme_text)

    def test_extracted_binary_runs_version_skill_install_and_setup_dry_run(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ep-pkg-unzip-") as tmp:
            tmp_path = Path(tmp)
            with zipfile.ZipFile(self.zip_path) as zf:
                zf.extractall(tmp_path)
            exe = next(tmp_path.glob("EmbedPilot-*-windows-x86_64/embedpilot.exe"))
            env = os.environ.copy()
            env["EMBEDPILOT_NO_AUTO_DAEMON"] = "1"
            env["EMBEDPILOT_SKIP_USB_ENUM"] = "1"
            env.pop("EMBEDPILOT_SESSION", None)

            ver = subprocess.run(
                [str(exe), "--version"],
                env=env,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=30,
            )
            self.assertEqual(ver.returncode, 0, ver.stderr)

            skill_root = tmp_path / "my-skills"
            sk = subprocess.run(
                [str(exe), "skill", "install", "--dir", str(skill_root), "--json"],
                env=env,
                cwd=str(tmp_path),
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=30,
            )
            self.assertEqual(sk.returncode, 0, sk.stderr)
            sk_json = json.loads(sk.stdout)
            self.assertTrue(sk_json["installed"])
            self.assertTrue((skill_root / "embedpilot" / "SKILL.md").is_file())

            # Bare setup is dry-run only (no --apply, so zero registry/disk changes).
            setup = subprocess.run(
                [str(exe), "setup", "--json"],
                env=env,
                cwd=str(tmp_path),
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=30,
            )
            self.assertEqual(setup.returncode, 0, f"stderr={setup.stderr}\nstdout={setup.stdout}")
            setup_json = json.loads(setup.stdout)
            self.assertTrue(setup_json["dry_run"])
            self.assertFalse(setup_json["applied"])

    def test_project_license_detection_and_forbidden_guard(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ep-lic-test-") as tmp:
            tmp_path = Path(tmp)
            self.assertIsNone(package_release.find_project_license(tmp_path))
            (tmp_path / "LICENSE.md").write_text("dummy owner license", encoding="utf-8")
            self.assertIsNotNone(package_release.find_project_license(tmp_path))

        self.assertIsNotNone(package_release.is_forbidden_rel_path("foo/JLinkARM.dll"))
        self.assertIsNotNone(package_release.is_forbidden_rel_path("foo/JLinkGDBServerCL.exe"))
        self.assertIsNotNone(package_release.is_forbidden_rel_path("foo/a.FLM"))
        self.assertIsNotNone(package_release.is_forbidden_rel_path("foo/a.pack"))
        self.assertIsNotNone(package_release.is_forbidden_rel_path(".git/config"))
        self.assertIsNone(package_release.is_forbidden_rel_path("EmbedPilot-0.1.0/embedpilot.exe"))


if __name__ == "__main__":
    # Allow `python scripts/test_package_release.py --skip-build` without argparse conflict in unittest.main().
    sys.argv = [a for a in sys.argv if a != "--skip-build"]
    unittest.main()
