#!/usr/bin/env python3
"""Exercise the packaged CLI and an isolated, empty gRPC host on a macOS builder."""
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time
import uuid


def check_single_manager(root, work):
    """A competing login helper must not replace a live local socket."""
    path = root / 'Helpers/MyPowerTools ServiceManager.app/Contents/MacOS/MyPowerTools.ServiceManager'
    sock = work / 'manager.sock'
    data = work / 'manager-data'
    env = dict(os.environ, HOME=str(work), MPT_DATA_ROOT=str(data), TMPDIR=str(work) + '/')
    command = [path, '--data-root', data, '--install-root', work, '--deploy-root', work / 'units',
               '--endpoint-address', sock, '--instance-name']

    def launch():
        return subprocess.Popen([*command, 'test.' + uuid.uuid4().hex], cwd=work, env=env,
                                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)

    # Two isolated services share the same executable. Only the enabled one may run.
    state = data / 'state'
    state.mkdir(parents=True)
    (state / 'modules.enabled.json').write_text(json.dumps(
        dict(DefaultMode='allowlist', EnabledModules=['suite.on'], DisabledModules=[])))
    units = work / 'units/units'
    units.mkdir(parents=True)
    for name in ('off', 'on'):
        ui = work / 'modules/suite/modules' / name / 'ui'
        ui.mkdir(parents=True)
        (ui / 'tool.json').write_text(json.dumps(dict(toolId=name, ownerModuleId='suite.' + name)))
        (units / (name + '.json')).write_text(json.dumps(dict(
            id='fixture.' + name, toolId=name, exec='/usr/bin/touch',
            arguments=[str(work / name)], autostart=True, restartPolicy=dict(maxRestarts=0))))

    for attempt in range(2):
        (work / 'on').unlink(missing_ok=True)
        owner = launch()
        try:
            deadline = time.monotonic() + 15
            while not sock.is_socket() and owner.poll() is None and time.monotonic() < deadline:
                time.sleep(0.05)
            if not sock.is_socket() or owner.poll() is not None:
                raise RuntimeError('Manager did not acquire the isolated endpoint.')
            while not (work / 'on').exists() and time.monotonic() < deadline:
                time.sleep(0.05)
            if not (work / 'on').exists() or (work / 'off').exists():
                raise RuntimeError('Incorrect component activation during reconciliation.')
            inode = sock.stat().st_ino
            duplicate = launch()
            try:
                if duplicate.wait(timeout=8) != 2 or owner.poll() is not None or sock.stat().st_ino != inode:
                    raise RuntimeError('Competing manager disturbed the live socket.')
            finally:
                if duplicate.poll() is None:
                    duplicate.kill()
                    duplicate.wait(timeout=8)
        finally:
            if owner.poll() is None:
                owner.kill()
                owner.wait(timeout=8)
            # Force a fresh bind during recovery while keeping the ownership file.
            sock.unlink(missing_ok=True)
    if (work / 'off').exists():
        raise RuntimeError('Disabled component started after recovery.')
    print('Component switches verified on manager startup and recovery.')
    print('Manager socket ownership and recovery after an abrupt exit verified.')


def main(bundle):
    if platform.system() != 'Darwin':
        raise SystemExit('The private runtime launch test requires macOS.')
    arch = 'arm64' if platform.machine() == 'arm64' else 'x64'
    root = bundle.resolve(strict=True) / 'Contents/MacOS'
    # Keep the socket path below Darwin's sockaddr_un limit and off the real IPC path.
    with tempfile.TemporaryDirectory(prefix='mpt-', dir='/tmp') as folder:
        work = Path(folder)
        check_single_manager(root, work)
        env = dict(os.environ, DOTNET_ROOT=str(work / 'missing-dotnet'),
                   DOTNET_ROOT_ARM64=str(work / 'missing-arm64'), DOTNET_ROOT_X64=str(work / 'missing-x64'),
                   DOTNET_HOST_TRACE='1', DOTNET_HOST_TRACEFILE=str(work / 'cli.trace'))
        subprocess.run([root / 'Cli/MyPowerTools.Cli', '--help'], cwd=work, env=env,
                       check=True, timeout=30, stdout=subprocess.DEVNULL)
        trace = (work / 'cli.trace').read_text()
        if not any('Resources/dotnet-runtime' in line and 'libcoreclr.dylib' in line
                   for line in trace.splitlines()):
            raise RuntimeError('The CLI did not trace a private runtime launch.')
        sidecar = root / f'modules/android-tools-suite/macos/{arch}/MPTAndroidTools.Runtime'
        sock = work / 'smoke.sock'
        env.update(MPT_HOST_PROCESS_ID=str(os.getpid()), MPT_HOST_LIFETIME='stdin',
                   DOTNET_HOST_TRACEFILE=str(work / 'sidecar.trace'))
        child = subprocess.Popen([sidecar, '--socket-path', sock], cwd=work, env=env,
                                 stdin=subprocess.PIPE, stdout=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 25
            while not sock.is_socket() and child.poll() is None and time.monotonic() < deadline:
                time.sleep(0.05)
            if not sock.is_socket() or child.poll() is not None:
                raise RuntimeError('The bundled gRPC host failed to open its private socket.')
            # No Android devices, active modules or notification data are used.
            # The host has to remain live until the owner goes away.
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
            else:
                raise RuntimeError('The sidecar exited while its owner was connected.')
            child.stdin.close()
            if child.wait(timeout=10) != 0:
                raise RuntimeError('The orphaned sidecar did not exit cleanly.')
        finally:
            if child.poll() is None:
                child.kill()
                child.wait(timeout=10)
    print('Private CLI runtime, gRPC readiness and owner lifetime verified.')


if __name__ == '__main__':
    main(Path(sys.argv[1]))
