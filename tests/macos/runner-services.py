"""Exercise the published native Runner without touching either login socket."""
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


def verify(root):
    runner = root / "Helpers/MyPowerTools Runner.app/Contents/MacOS/MyPowerTools.Runner"
    cli = root / "Cli/MyPowerTools.Cli"
    assert (root / "ServiceUnits/runner-hosted").is_file()
    expected = {f.stem for f in (root / "ServiceUnits/units").glob("*.json")}
    assert "screenease.service" in expected
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="mpt-svc-") as tmp:
        data = Path(tmp) / "data"
        control = Path(tmp) / "mypowertools.runner.hostcontrol.sock"
        service = Path(tmp) / "service.sock"
        env = dict(os.environ, TMPDIR=tmp + "/", MPT_DATA_ROOT=str(data),
                   MPT_SERVICEMANAGER_ENDPOINT=str(service))
        args = [runner, "--instance-name", Path(tmp).name, "--data-root", data,
                "--endpoint-address", control, "--default-enabled-module", "paste-image",
                "--no-tray", "--no-hotkeys", "--no-shell-prewarm"]

        def call(*args):
            return subprocess.check_output([cli, *args], env=env, text=True, timeout=12)

        # A second start must reacquire the endpoint and persisted state.
        for _ in range(2):
            proc = subprocess.Popen(args, cwd=root, env=env, start_new_session=True)
            try:
                for _ in range(200):
                    if proc.poll() is not None or (control.is_socket() and service.is_socket()):
                        break
                    time.sleep(.1)
                assert proc.poll() is None
                assert "running" in call("runner", "ping")
                units = json.loads(call("service", "list"))
                assert {u["unitId"] for u in units} == expected
                assert all(u["Pid"] == 0 for u in units)
                call("service", "status", "screenease.service")
                assert f"units={len(expected)}" in call("service", "reload")
                reply = subprocess.run([cli, "service", "shutdown"], env=env, text=True,
                                       stdout=subprocess.PIPE, timeout=12)
                assert reply.returncode == 1 and "shutdown=False" in reply.stdout
                # Verify both sockets are actually owned by this one Runner.
                sockets = subprocess.check_output(["/usr/sbin/lsof", "-a", "-p", str(proc.pid),
                                                   "-U", "-Fn"], text=True)
                assert all(str(p) in sockets for p in (service, control))
                assert "running" in call("runner", "ping")
                print("Runner owns both sockets and reports", len(units), "inactive units")
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=12)
                    except subprocess.TimeoutExpired:
                        os.killpg(proc.pid, signal.SIGKILL)
                        proc.wait()
                        raise
                for path in (control, service):
                    path.unlink(missing_ok=True)


if __name__ == "__main__":
    verify(Path(sys.argv[1]).resolve() / "Contents/MacOS")
