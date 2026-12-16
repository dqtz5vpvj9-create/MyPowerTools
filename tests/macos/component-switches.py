#!/usr/bin/env python3
"""Exercise live switches in a private installed Mac runtime without touching the desktop profile."""
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time
import uuid


def until(test, reason, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = test()
        if result:
            return result
        time.sleep(.10)
    raise RuntimeError(reason)


def verify(root, work):
    state = work / 'data/state'
    state.mkdir(parents=True)
    profile = state / 'modules.enabled.json'
    profile.write_text(json.dumps(dict(Revision=1, DefaultMode='allowlist', DisabledModules=[], EnabledModules=[])))
    manager_sock = work / 'manager.sock'
    runner_sock = work / 'mypowertools.runner.hostcontrol.sock'
    env = dict(os.environ, HOME=str(work), TMPDIR=str(work) + '/', MPT_DATA_ROOT=str(state.parent),
               MPT_SERVICEMANAGER_ENDPOINT=str(manager_sock), MPT_REMOTE_NOTIFICATIONS_SKIP_LEGACY_IMPORT='1')
    children = []

    def launch(name, *args):
        proc = subprocess.Popen([root / f'Helpers/MyPowerTools {name}.app/Contents/MacOS/MyPowerTools.{name}',
                                 '--instance-name', uuid.uuid4().hex, '--data-root', state.parent, *args],
                                cwd=work, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        children.append(proc)
        return proc

    def cli(*args):
        return subprocess.run([root / 'Cli/MyPowerTools.Cli', *args], cwd=work, env=env, check=True,
                              timeout=65, stdout=subprocess.PIPE, text=True).stdout

    def hosts():
        rows = subprocess.check_output(['ps', '-axo', 'pid=,ppid=,comm='], text=True)
        return [int(pid) for pid, parent, exe in (r.split(None, 2) for r in rows.splitlines())
                if int(parent) == runner.pid and exe.endswith('MPTAndroidTools.Runtime')]

    def switch(action, module):
        cli('module', action, module)
        active = json.loads(profile.read_text())['EnabledModules']
        if (module in active) != (action == 'enable'):
            raise RuntimeError('Live change missing from isolated profile')
        print(action, module, 'hosts', hosts(), flush=True)

    try:
        manager = launch('ServiceManager', '--install-root', work, '--deploy-root', work / 'empty',
                         '--endpoint-address', manager_sock)
        until(manager_sock.is_socket, 'Private manager unavailable')
        runner = launch('Runner', '--modules', root / 'modules', '--no-tray', '--no-watch',
                        '--no-hotkeys', '--no-shell-prewarm', '--endpoint-address', runner_sock)
        until(runner_sock.is_socket, 'Private Runner unavailable', 35)
        first = 'android-tools.process-monitor'
        second = 'android-tools.remote-commands'
        # Verify both the isolated endpoint and empty allowlist before issuing any writes.
        catalog = cli('module', 'list', '--include-disabled')
        if not all(f'{item} disabled disabled' in catalog for item in (first, second)) or cli('module', 'list').strip() or hosts():
            raise RuntimeError('Expected a cold, disabled profile')
        switch('enable', first)
        pid = until(hosts, 'First component did not start the Android host')
        if len(pid) != 1:
            raise RuntimeError('Duplicate hosts')
        switch('enable', second)
        if hosts() != pid:
            raise RuntimeError('Components failed to share the host')
        switch('disable', first)
        if hosts() != pid or second not in cli('module', 'list'):
            raise RuntimeError('Disabling one component disturbed its sibling')
        switch('disable', second)
        until(lambda: not hosts(), 'Last component left a live Android host')
        if cli('module', 'list').strip() or hosts() or manager.poll() is not None or runner.poll() is not None:
            raise RuntimeError('Catalog or lifecycle did not settle')
        print('Verified isolated Android host counts: 0 -> 1 -> 1 -> 1 -> 0')
    finally:
        for proc in reversed(children):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)


if __name__ == '__main__':
    if platform.system() != 'Darwin':
        raise SystemExit('Requires the Mac application bundle')
    with tempfile.TemporaryDirectory(prefix='mcs-', dir='/tmp') as folder:
        verify(Path(sys.argv[1]).resolve(strict=True) / 'Contents/MacOS', Path(folder))
