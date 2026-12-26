"""Cross-platform validation tests for macOS 13+ Rust packaging assets and scripts.

Uses only Python 3 standard library modules and isolated temporary fixtures. Never
executes product binaries, never signs, never invokes launchctl, and never touches
user home directories or legacy macOS 12 / Windows OTA feeds.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import tempfile
import unittest
import zipfile

PKG_DIR = Path(__file__).resolve().parent.parent
EMBEDDED_PUBKEY = "0288efe271c9788b64eca7788fb074da696a08c890fb534ddef549a8648a1b4a"


def write_exec(path: Path, content: str = "rust-bin") -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    if os.name == "posix":
        path.chmod(0o755)


def make_valid_app_bundle(root: Path, version: str = "0.3.27") -> Path:
    app = root / "MyPowerTools.app"
    main_plist = (PKG_DIR / "Info.plist").read_text(encoding="utf-8")
    main_plist = re.sub(
        r"(<key>CFBundleShortVersionString</key>\s*<string>)[^<]*(</string>)",
        rf"\g<1>{version}\g<2>",
        main_plist,
    )
    main_plist = re.sub(
        r"(<key>CFBundleVersion</key>\s*<string>)[^<]*(</string>)",
        rf"\g<1>{version}\g<2>",
        main_plist,
    )
    (app / "Contents").mkdir(parents=True, exist_ok=True)
    (app / "Contents" / "Info.plist").write_text(main_plist, encoding="utf-8")
    (app / "Contents" / "PkgInfo").write_bytes(b"APPL????")
    (app / "Contents" / "Resources").mkdir(parents=True, exist_ok=True)
    (app / "Contents" / "Resources" / "ota-signing-public-key.txt").write_text(
        EMBEDDED_PUBKEY, encoding="utf-8"
    )
    for rel in (
        "Contents/MacOS/MyPowerTools",
        "Contents/MacOS/mpt-core",
        "Contents/MacOS/mpt-web",
        "Contents/MacOS/mpt-updater",
        "Contents/MacOS/mpt-capture",
        "Contents/MacOS/Cli/mpt",
        "Contents/MacOS/Cli/mpt-updater",
        "Contents/MacOS/Cli/mpt-transfer-mcp",
    ):
        write_exec(app / rel)
    (app / "Contents" / "MacOS" / "modules").mkdir(parents=True, exist_ok=True)
    (app / "Contents" / "MacOS" / "ServiceUnits").mkdir(parents=True, exist_ok=True)
    (app / "Contents" / "MacOS" / "ServiceUnits" / "runner-hosted").write_text("1\n", encoding="utf-8")

    for helper_name, plist_name, exe_name in (
        ("MyPowerTools Runner.app", "Runner.Info.plist", "mpt-core"),
        ("MyPowerTools Web.app", "Web.Info.plist", "mpt-web"),
    ):
        helper = app / "Contents" / "MacOS" / "Helpers" / helper_name
        (helper / "Contents").mkdir(parents=True, exist_ok=True)
        shutil.copyfile(PKG_DIR / "Helpers" / plist_name, helper / "Contents" / "Info.plist")
        (helper / "Contents" / "PkgInfo").write_bytes(b"APPL????")
        write_exec(helper / "Contents" / "MacOS" / exe_name)
    return app


def make_valid_installer_bundle(root: Path, version: str = "0.3.27") -> Path:
    inst = root / "MyPowerTools Installer.app"
    (inst / "Contents" / "Resources").mkdir(parents=True, exist_ok=True)
    shutil.copyfile(PKG_DIR / "Installer.Info.plist", inst / "Contents" / "Info.plist")
    (inst / "Contents" / "PkgInfo").write_bytes(b"APPL????")
    (inst / "Contents" / "Resources" / "ota-signing-public-key.txt").write_text(
        EMBEDDED_PUBKEY, encoding="utf-8"
    )
    write_exec(inst / "Contents" / "MacOS" / "mpt-installer-mac")
    write_exec(inst / "Contents" / "MacOS" / "mpt-updater")
    return inst


def usable_bash() -> str | None:
    bash = shutil.which("bash")
    if not bash:
        return None
    # Skip Windows WSL launcher stub when no distro is installed.
    if os.name == "nt" and "system32\\bash.exe" in bash.lower():
        return None
    return bash


class MacPackagingAssetTests(unittest.TestCase):
    def test_pkg_info_and_entitlements(self) -> None:
        self.assertEqual((PKG_DIR / "PkgInfo").read_bytes(), b"APPL????")
        with (PKG_DIR / "MyPowerTools.entitlements").open("rb") as fh:
            ent = plistlib.load(fh)
        for forbidden in (
            "com.apple.security.cs.allow-jit",
            "com.apple.security.cs.allow-unsigned-executable-memory",
            "com.apple.security.cs.disable-library-validation",
        ):
            self.assertFalse(ent.get(forbidden), f"unexpected entitlement {forbidden}")

    def test_all_plists_target_macos13_and_isolate_url_scheme(self) -> None:
        with (PKG_DIR / "Info.plist").open("rb") as fh:
            main = plistlib.load(fh)
        self.assertEqual(main["CFBundleIdentifier"], "com.mypowertools.desktop")
        self.assertEqual(main["CFBundleExecutable"], "MyPowerTools")
        self.assertEqual(main["LSMinimumSystemVersion"], "13.0")
        self.assertTrue(main["LSUIElement"])
        schemes = [
            s
            for entry in main["CFBundleURLTypes"]
            for s in entry["CFBundleURLSchemes"]
        ]
        self.assertIn("mypowertools", schemes)

        with (PKG_DIR / "Installer.Info.plist").open("rb") as fh:
            inst = plistlib.load(fh)
        self.assertEqual(inst["CFBundleIdentifier"], "com.mypowertools.installer")
        self.assertEqual(inst["CFBundleExecutable"], "mpt-installer-mac")
        self.assertEqual(inst["LSMinimumSystemVersion"], "13.0")

        expected_helpers = {
            "Runner.Info.plist": ("com.mypowertools.runner", "mpt-core", True, False),
            "Web.Info.plist": ("com.mypowertools.web", "mpt-web", True, False),
            "Shell.Info.plist": ("com.mypowertools.shell", "MyPowerTools", True, False),
            "ServiceManager.Info.plist": ("com.mypowertools.servicemanager", "mpt-core", False, True),
            "RemoteNotifications.Info.plist": ("com.mypowertools.remote-notifications", "mpt-core", True, False),
        }
        for filename, (bundle_id, exe, lsui, bg) in expected_helpers.items():
            with (PKG_DIR / "Helpers" / filename).open("rb") as fh:
                pl = plistlib.load(fh)
            self.assertEqual(pl["CFBundleIdentifier"], bundle_id)
            self.assertEqual(pl["CFBundleExecutable"], exe)
            self.assertEqual(pl["LSMinimumSystemVersion"], "13.0")
            self.assertNotIn("CFBundleURLTypes", pl)
            if lsui:
                self.assertTrue(pl.get("LSUIElement"))
            if bg:
                self.assertTrue(pl.get("LSBackgroundOnly"))

    def test_scripts_encode_mpt_capture_colocated_layout_and_exact_clis(self) -> None:
        build_sh = (PKG_DIR / "build-bundle.sh").read_text(encoding="utf-8")
        self.assertIn("mpt-capture", build_sh)
        self.assertIn("$MAC_ROOT/mpt-core", build_sh)
        self.assertIn("$MAC_ROOT/mpt-web", build_sh)
        self.assertIn("$MAC_ROOT/mpt-updater", build_sh)
        self.assertIn("$MAC_ROOT/mpt-capture", build_sh)
        self.assertNotIn(r"\xEF\xBB\xBF", build_sh)

        inst_build_sh = (PKG_DIR / "build-installer-bundle.sh").read_text(encoding="utf-8")
        self.assertIn("MyPowerTools-Installer-macos13-$ARCH.zip", inst_build_sh)
        self.assertNotIn(r"\xEF\xBB\xBF", inst_build_sh)

        sign_sh = (PKG_DIR / "sign-and-notarize.sh").read_text(encoding="utf-8")
        self.assertIn("-prune", sign_sh)
        self.assertIn("--dry-run", sign_sh)

        agent_sh = (PKG_DIR / "manage-launch-agent.sh").read_text(encoding="utf-8")
        self.assertIn('args = [exe, "--data-root", data_root]', agent_sh)
        self.assertIn("--no-load", agent_sh)
        self.assertNotIn('"--modules"', agent_sh)
        self.assertNotIn('"--deploy-root"', agent_sh)

        install_sh = (PKG_DIR / "install-macos.sh").read_text(encoding="utf-8")
        self.assertIn("--enable-launch-agent", install_sh)
        self.assertIn("--disable-launch-agent", install_sh)
        self.assertIn("policy=opt-in-preserve-existing", install_sh)
        self.assertIn("ROLLBACK-FAILED.txt", install_sh)
        self.assertIn("ServiceUnits/runner-hosted", install_sh)
        self.assertNotIn('"--modules"', install_sh)
        self.assertNotIn('"--deploy-root"', install_sh)

        release_sh = (PKG_DIR / "release-ota.sh").read_text(encoding="utf-8")
        self.assertIn('PLATFORM_TAG="macos13-$ARCH"', release_sh)
        self.assertIn("*-osx-arm64.json", release_sh)
        self.assertIn("*-osx-x64.json", release_sh)
        self.assertIn("--rid", release_sh)
        self.assertNotIn("--feed-platform", release_sh)

        ci_md = (PKG_DIR / "ci-commands.md").read_text(encoding="utf-8")
        self.assertIn("cargo build --release --target aarch64-apple-darwin -p mpt-screenshot --features capture-bin --bin mpt-capture", ci_md)
        self.assertIn("cargo build --release --target x86_64-apple-darwin -p mpt-screenshot --features capture-bin --bin mpt-capture", ci_md)
        self.assertIn("--rid <macos13-arm64|macos13-x64>", ci_md)
        self.assertIn("--no-open-app", ci_md)
        self.assertNotIn("--progress-jsonl", ci_md)

    def test_validate_and_smoke_scripts_on_temp_fixture(self) -> None:
        bash = usable_bash()
        if not bash:
            self.skipTest("bash not available on this host")

        with tempfile.TemporaryDirectory(prefix="mpt-mac-pkg-test-") as td:
            root = Path(td)
            app = make_valid_app_bundle(root)
            installer = make_valid_installer_bundle(root)

            # Full non-destructive smoke test on staging fixture.
            res = subprocess.run(
                [
                    bash,
                    str(PKG_DIR / "smoke-test.sh"),
                    "--app",
                    str(app),
                    "--installer",
                    str(installer),
                    "--arch",
                    "arm64",
                    "--version",
                    "0.3.27",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, f"stdout={res.stdout}\nstderr={res.stderr}")
            self.assertIn("SMOKE OK:", res.stdout)

            # Removing mpt-capture must fail validate-bundle.sh and report JSON cleanly.
            (app / "Contents" / "MacOS" / "mpt-capture").unlink()
            bad = subprocess.run(
                [
                    bash,
                    str(PKG_DIR / "validate-bundle.sh"),
                    "--app",
                    str(app),
                    "--arch",
                    "arm64",
                    "--json",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(bad.returncode, 0)
            report = json.loads(bad.stdout)
            self.assertFalse(report["valid"])
            self.assertTrue(any("mpt-capture" in e for e in report["errors"]))
            write_exec(app / "Contents" / "MacOS" / "mpt-capture")

            # Legacy macOS 12 feed must be rejected.
            legacy_feed = root / "channel-stable-osx-arm64.json"
            legacy_feed.write_text(
                json.dumps(
                    {
                        "schemaVersion": 1,
                        "kind": "mypowertools-ota-channel-feed",
                        "product": "MyPowerTools",
                        "channel": "stable",
                        "version": "0.3.27",
                        "minOsVersion": "12.0",
                        "full": {
                            "asset": "MyPowerTools-osx-arm64.zip",
                            "sha256": "a" * 64,
                            "size": 100,
                            "manifestAsset": "MyPowerTools-osx-arm64.manifest.json",
                            "manifestSha256": "b" * 64,
                        },
                        "deltas": [],
                    }
                ),
                encoding="utf-8",
            )
            bad_feed = subprocess.run(
                [
                    bash,
                    str(PKG_DIR / "validate-bundle.sh"),
                    "--app",
                    str(app),
                    "--arch",
                    "arm64",
                    "--check-ota-feed",
                    str(legacy_feed),
                    "--json",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(bad_feed.returncode, 0)
            feed_report = json.loads(bad_feed.stdout)
            self.assertFalse(feed_report["valid"])
            self.assertTrue(any("collides" in e or "13.0" in e for e in feed_report["errors"]))

            # Synthetic x64 OTA feed separation check via release-ota.sh.
            out_dir = root / "out"
            out_dir.mkdir()
            with zipfile.ZipFile(out_dir / "MyPowerTools-macos13-x64.zip", "w") as zf:
                zf.writestr("placeholder.txt", "fixture")
            ota = subprocess.run(
                [
                    bash,
                    str(PKG_DIR / "release-ota.sh"),
                    "--arch",
                    "x64",
                    "--app",
                    str(app),
                    "--channel",
                    "nightly",
                    "--output-dir",
                    str(out_dir),
                    "--allow-unsigned",
                    "--skip-archive",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ota.returncode, 0, f"stdout={ota.stdout}\nstderr={ota.stderr}")
            self.assertTrue((out_dir / "channel-nightly-macos13-x64.json").is_file())
            self.assertFalse((out_dir / "channel-nightly-osx-x64.json").exists())
            self.assertFalse((out_dir / "channel-nightly.json").exists())


if __name__ == "__main__":
    unittest.main()
