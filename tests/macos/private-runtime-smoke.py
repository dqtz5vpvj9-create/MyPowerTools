#!/usr/bin/env python3
"""Exercise the packaged CLI and an isolated, empty gRPC host on a macOS builder."""
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time


def main(bundle):
    if platform.system() != 'Darwin':
        raise SystemExit('The private runtime launch test requires macOS.')
    arch = 'arm64' if platform.machine() == 'arm64' else 'x64'
    root = bundle.resolve(strict=True) / 'Contents/MacOS'
    # Keep the socket path below Darwin's sockaddr_un limit and off the real IPC path.
    with tempfile.TemporaryDirectory(prefix='mpt-', dir='/tmp') as folder:
        work = Path(folder)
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
