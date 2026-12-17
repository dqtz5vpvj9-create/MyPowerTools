#!/usr/bin/env python3
"""Inspect a macOS process group now or measure its idle CPU and physical memory."""
import argparse
import ctypes
import functools
import json
import math
from pathlib import Path
import platform
import plistlib
import subprocess
import time

REQUIRED = {'MyPowerTools.Shell.Avalonia', 'MyPowerTools.Runner', 'MyPowerTools.ServiceManager'}


class RusageInfoV0(ctypes.Structure):
    # Prefix common to the Darwin sys/resource.h resource usage structures.
    _fields_ = [('uuid', ctypes.c_uint8 * 16)] + [
        (name, ctypes.c_uint64) for name in (
            'user_time', 'system_time', 'package_idle_wakeups', 'interrupt_wakeups',
            'pageins', 'wired_size', 'resident_size', 'physical_footprint',
            'start_abstime', 'exit_abstime')]


class RusageInfoV1(RusageInfoV0):
    # sys/resource.h adds cumulative counters for children reaped by this PID.
    _fields_ = [(name, ctypes.c_uint64) for name in (
        'child_user_time', 'child_system_time', 'child_package_idle_wakeups',
        'child_interrupt_wakeups', 'child_pageins', 'child_elapsed_abstime')]


@functools.lru_cache(maxsize=1)
def seconds_per_tick():
    # CPU time is in Mach absolute time units, not nanoseconds on Apple Silicon.
    info = (ctypes.c_uint32 * 2)()
    timebase = ctypes.CDLL('/usr/lib/libSystem.B.dylib').mach_timebase_info
    timebase.argtypes = (ctypes.POINTER(ctypes.c_uint32),)
    timebase.restype = ctypes.c_int
    if timebase(info) or not info[0] or not info[1]:
        raise OSError('mach_timebase_info failed')
    return info[0] / info[1] / 1e9


def reaped_children(start, end, pid, issues):
    if start is None or end is None or not start.start_abstime or start.start_abstime != end.start_abstime:
        return None
    changes = [getattr(end, key) - getattr(start, key) for key in (
        'child_user_time', 'child_system_time', 'child_elapsed_abstime',
        'child_interrupt_wakeups', 'child_package_idle_wakeups')]
    if min(changes) < 0:
        issues.add(f'PID {pid}: child resource counters decreased.')
        return None
    user, system, elapsed, interrupts, idle = changes
    if any(changes):
        # Keep the same no-churn requirement even when a child lived entirely
        # between ps snapshots. Reaping accounts CPU at exit, not at launch.
        issues.add(f'Process group changed: PID {pid} reaped one or more children.')
    seconds = (user + system) * seconds_per_tick() if user or system else 0.0
    return dict(cpu_seconds=seconds, interrupt_wakeups=interrupts, package_idle_wakeups=idle)


@functools.lru_cache(maxsize=1)
def libproc_usage():
    fn = ctypes.CDLL('/usr/lib/libproc.dylib', use_errno=True).proc_pid_rusage
    fn.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.POINTER(RusageInfoV1))
    fn.restype = ctypes.c_int
    return fn


def read_usage(pid):
    usage = RusageInfoV1()
    if libproc_usage()(pid, 1, ctypes.byref(usage)) != 0:
        raise OSError(ctypes.get_errno(), 'proc_pid_rusage failed')
    return usage


def sample_usage(rows, errors):
    values = {}
    for pid in rows:
        try:
            values[pid] = read_usage(pid)
        except (OSError, AttributeError) as error:
            errors.add(f'PID {pid}: {error}')
    return values


def total_footprint(rows, usage):
    if not rows or rows.keys() != usage.keys():
        return None
    return sum(value.physical_footprint for value in usage.values())


def cpu_seconds(value):
    days, _, clock = value.rpartition('-')
    return (int(days) * 86400 if days else 0) + sum(
        float(part) * 60 ** index for index, part in enumerate(reversed(clock.split(':'))))


def snapshot(app):
    rows = {}
    output = subprocess.check_output(['ps', '-axo', 'pid,ppid,time,rss,comm'], text=True)
    for line in output.splitlines()[1:]:
        fields = line.strip().split(None, 4)
        if len(fields) != 5:
            continue
        pid, parent, cpu, rss, executable = fields
        rows[int(pid)] = dict(pid=int(pid), parent=int(parent), cpu_seconds=cpu_seconds(cpu),
                              rss_kib=int(rss), name=Path(executable).name,
                              in_bundle=executable.startswith(app.as_posix() + '/'))
    selected = {pid for pid, row in rows.items() if row['in_bundle']}
    while True:
        expanded = selected | {pid for pid, row in rows.items() if row['parent'] in selected}
        if expanded == selected:
            return {pid: rows[pid] for pid in selected}
        selected = expanded


def runner_ready(app):
    """Use the installed client. A process can be alive while a module is waiting for macOS."""
    cli = app / 'Contents/MacOS/Cli/MyPowerTools.Cli'
    try:
        probe = subprocess.run([str(cli), 'runner', 'ping'], capture_output=True,
                               text=True, timeout=10, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return probe.returncode == 0 and probe.stdout.strip() == 'running'


def services_ready(app):
    """The embedded service RPC must return this installation's actual unit catalog."""
    root = app / 'Contents/MacOS'
    expected = {path.stem for path in (root / 'ServiceUnits/units').glob('*.json')}
    try:
        result = subprocess.run([str(root / 'Cli/MyPowerTools.Cli'), 'service', 'list'],
                                capture_output=True, text=True, timeout=10, check=False)
        if result.returncode:
            return False
        units = json.loads(result.stdout)
        return (isinstance(units, list) and len(units) == len(expected)
                and {u['unitId'] for u in units} == expected)
    except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError):
        return False


def show_snapshot(app, version, output):
    """A one-off physical footprint. Never launch the CLI or wake an inactive host."""
    rows = snapshot(app)
    errors = set()
    usage = sample_usage(rows, errors)
    after = snapshot(app)
    if not rows:
        errors.add('No running processes for this installation.')
    if {pid: (p['name'], p['parent']) for pid, p in rows.items()} != {
            pid: (p['name'], p['parent']) for pid, p in after.items()}:
        errors.add('Process group changed during sampling. Run again.')
    for pid, reading in usage.items():
        if not reading.start_abstime or reading.exit_abstime:
            errors.add(f'PID {pid} was starting or exiting. Run again.')
    total = None if errors else total_footprint(rows, usage)
    processes = sorted(
        (dict(pid=pid, name=rows[pid]['name'], parent=rows[pid]['parent'],
              physical_footprint_bytes=u.physical_footprint) for pid, u in usage.items()),
        key=lambda p: (-p['physical_footprint_bytes'], p['pid']))
    stamp = time.strftime('%Y-%m-%dT%H:%M:%S%z')
    print(f'MyPowerTools {version}  {stamp}  Physical footprint')
    print(f'{"PID":>7}  {"MiB":>8}  Process')
    for p in processes:
        print(f"{p['pid']:>7}  {p['physical_footprint_bytes'] / 1048576:>8.1f}  {p['name']}")
    if total is not None:
        print(f'{"Total":>7}  {total / 1048576:>8.1f}  ({len(processes)})')
    for error in sorted(errors):
        print(error)
    print('Snapshot only. Host readiness and idle CPU have not been tested.')
    if output:
        report = dict(schema_version=1, mode='snapshot', measured_at=stamp, app_version=version,
                      processes=processes, physical_footprint_bytes=total, footprint_errors=sorted(errors))
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(report, indent=2) + '\n')
    return int(bool(errors))


def disabled_tools(app, state_file):
    if not state_file.is_file():
        return set()
    state = json.loads(state_file.read_text(encoding='utf-8-sig'))
    denied = {name.casefold() for name in state.get('DisabledModules') or []}
    allowed = {name.casefold() for name in state.get('EnabledModules') or []}
    opt_in = (state.get('DefaultMode') or '').casefold() == 'allowlist'
    disabled = set()
    modules = app / 'Contents/MacOS/modules'
    for pattern in ('*/ui/tool.json', '*/modules/*/ui/tool.json'):
        for path in modules.glob(pattern):
            tool = json.loads(path.read_text(encoding='utf-8-sig'))
            owner = tool.get('ownerModuleId', '').casefold()
            if owner and (owner in denied or (opt_in and owner not in allowed)):
                disabled.add(tool['toolId'].casefold())
    return disabled


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--app', type=Path, default=Path('/Applications/MyPowerTools.app'))
    parser.add_argument('--output', type=Path, help='JSON report path (optional for --snapshot)')
    parser.add_argument('--snapshot', action='store_true',
                        help='Show physical memory by process immediately. No CPU test or readiness probes.')
    parser.add_argument('--warmup', type=float, default=60)
    parser.add_argument('--duration', type=float, default=120)
    parser.add_argument('--interval', type=float, default=5)
    parser.add_argument('--budget', type=float, default=1.0)
    parser.add_argument('--shell-closed', action='store_true',
                        help='Separate comparison after explicitly closing the UI. Require Shell to stay absent.')
    parser.add_argument('--footprint', action='store_true',
                        help='Also record physical footprint and wake-up counters using macOS libproc')
    parser.add_argument('--module-state', type=Path,
                        default=Path.home() / 'Library/Application Support/MyPowerTools/state/modules.enabled.json')
    parser.add_argument('--required-host', action='append', default=[], help='Host required by an explicitly enabled background task')
    args = parser.parse_args()
    if not args.snapshot and not args.output:
        parser.error('--output is required for the CPU test.')
    if args.snapshot and (args.shell_closed or args.required_host):
        parser.error('Host requirements belong to the timed CPU test.')
    if platform.system() != 'Darwin':
        parser.error('Run this gate on the actual macOS device.')
    if not all(math.isfinite(value) for value in
               (args.duration, args.interval, args.budget, args.warmup)):
        parser.error('Duration, interval, budget and warm-up must be finite numbers.')
    if min(args.duration, args.interval, args.budget) <= 0 or args.warmup < 0:
        parser.error('Duration, interval and budget must be positive; warm-up cannot be negative.')
    app = args.app.resolve()
    if not app.is_dir():
        parser.error('The complete installed app bundle is required.')
    with (app / 'Contents/Info.plist').open('rb') as file:
        app_version = plistlib.load(file).get('CFBundleShortVersionString', 'unknown')
    if args.snapshot:
        return show_snapshot(app, app_version, args.output)
    print(f'Warm-up {args.warmup:g}s, then observe {args.duration:g}s. Leave MPT idle.', flush=True)
    time.sleep(args.warmup)
    # Both probes are outside the CPU window. The CLI is itself a bundled process.
    embedded = (app / 'Contents/MacOS/ServiceUnits/runner-hosted').is_file()
    services_before = services_ready(app) if embedded else None
    ready_before = runner_ready(app)
    before = snapshot(app)
    usage_errors = set()
    first_usage = sample_usage(before, usage_errors)
    last_usage = first_usage
    started = time.monotonic()
    previous, previous_time = before, started
    intervals, issues = [], set()
    required = REQUIRED.copy()
    if embedded:
        required.remove('MyPowerTools.ServiceManager')
        if any(row['name'] == 'MyPowerTools.ServiceManager' for row in before.values()):
            issues.add('Standalone ServiceManager running alongside embedded service management.')
    required.update(args.required_host)
    if args.shell_closed:
        required.discard('MyPowerTools.Shell.Avalonia')
        if any(row['name'] == 'MyPowerTools.Shell.Avalonia' for row in before.values()):
            issues.add('Shell must have exited for the closed UI comparison.')
    disabled = disabled_tools(app, args.module_state)
    blocked, enabled = set(), set()
    for path in (app / 'Contents/MacOS/ServiceUnits/units').glob('*.json'):
        manifest = json.loads(path.read_text(encoding='utf-8-sig'))
        name = Path(manifest['exec']).name
        if manifest.get('toolId', '').casefold() in disabled:
            blocked.add(name)
        else:
            enabled.add(name)
            if manifest.get('autostart', False):
                required.add(name)
    running_names = {row['name'] for row in before.values()}
    # A shared executable cannot be attributed to a single sibling from its name alone.
    unexpected = (blocked - enabled) & running_names
    if unexpected:
        issues.add('Disabled hosts still running: ' + ', '.join(sorted(unexpected)))
    missing = required - running_names
    if missing:
        issues.add('Missing required hosts: ' + ', '.join(sorted(missing)))
    after = before
    while time.monotonic() - started < args.duration:
        time.sleep(min(args.interval, max(0, args.duration - (time.monotonic() - started))))
        after, now = snapshot(app), time.monotonic()
        if set(after) != set(before):
            issues.add('Process group changed during observation; repeat after startup settles.')
        cpu = sum(max(0, row['cpu_seconds'] - previous[pid]['cpu_seconds'])
                  for pid, row in after.items() if pid in previous)
        interval = dict(elapsed_seconds=round(now - started, 3),
                        cpu_percent=round(cpu / (now - previous_time) * 100, 3),
                        rss_kib=sum(row['rss_kib'] for row in after.values()))
        prior_usage, last_usage = last_usage, sample_usage(after, usage_errors)
        for pid, usage in last_usage.items():
            if not usage.start_abstime or usage.exit_abstime:
                issues.add(f'PID {pid} was starting or exiting.')
            elif pid in first_usage and usage.start_abstime != first_usage[pid].start_abstime:
                issues.add(f'PID {pid} was reused during measurement.')
        reaped = [reaped_children(prior_usage.get(pid), u, pid, issues)
                  for pid, u in last_usage.items()]
        # A child visible at an interval boundary can be charged its whole
        # lifetime at exit. Keep that interval explicitly partial on churn.
        if set(previous) == set(after) and all(d is not None for d in reaped):
            extra = math.fsum(d['cpu_seconds'] for d in reaped)
            interval.update(cpu_percent=round((cpu + extra) / (now - previous_time) * 100, 3),
                            reaped_child_cpu_percent=round(extra / (now - previous_time) * 100, 3))
        else:
            interval['reaped_child_cpu_percent'] = None
        if args.footprint:
            interval['physical_footprint_bytes'] = total_footprint(after, last_usage)
        intervals.append(interval)
        previous, previous_time = after, now
    elapsed = previous_time - started
    ready_after = runner_ready(app)
    services_after = services_ready(app) if embedded else None
    if embedded and not (services_before and services_after):
        issues.add('Embedded service management did not return the bundled unit catalog at both probes.')
    if not (ready_before and ready_after):
        issues.add('Runner HostControl did not answer both readiness probes.')
    cpu_percent = {pid: max(0, row['cpu_seconds'] - before[pid]['cpu_seconds']) / elapsed * 100
                   for pid, row in after.items() if pid in before}
    processes = [dict(pid=pid, parent=after[pid]['parent'], name=after[pid]['name'], rss_kib=after[pid]['rss_kib'],
                      rss_change_kib=after[pid]['rss_kib'] - before[pid]['rss_kib'],
                      cpu_percent=round(percent, 3)) for pid, percent in cpu_percent.items()]
    if args.footprint:
        for row in processes:
            start, end = first_usage.get(row['pid']), last_usage.get(row['pid'])
            if start is None or end is None or start.start_abstime != end.start_abstime:
                continue
            row.update(physical_footprint_bytes=end.physical_footprint,
                       footprint_change_bytes=end.physical_footprint - start.physical_footprint,
                       interrupt_wakeups=end.interrupt_wakeups - start.interrupt_wakeups,
                       package_idle_wakeups=end.package_idle_wakeups - start.package_idle_wakeups)
    # Use only processes that survived the whole window for the aggregate.
    # A process born and reaped inside it contributes exactly once through its
    # surviving parent, even when several interval snapshots observed it alive.
    children = {pid: reaped_children(first_usage.get(pid), last_usage.get(pid), pid, issues)
                for pid in cpu_percent}
    complete = (not usage_errors and set(before) == set(after)
                and all(d is not None for d in children.values()))
    if not complete:
        issues.add('Incomplete child CPU accounting. Repeat with a stable process group.')
    child_cpu_percent = (math.fsum(d['cpu_seconds'] for d in children.values()) / elapsed * 100
                         if complete else None)
    for row in processes:
        row['reaped_children'] = children[row['pid']] if complete else None
    # Rounding each host before aggregation can hide an over-budget result.
    # Keep the decision at full precision; tolerate only floating-point noise
    # at the exact limit, not the three-decimal display rounding.
    resident = math.fsum(cpu_percent.values())
    total = resident + (child_cpu_percent or 0.0)
    if total > args.budget and not math.isclose(total, args.budget, rel_tol=1e-12):
        issues.add(f'Combined CPU {total:.9g}% exceeds the {args.budget:g}% single-core budget.')
    diagnostic = args.duration < 120 or args.warmup < 60 or args.budget > 1
    if diagnostic:
        issues.add('Diagnostic settings do not satisfy the default release observation requirements.')
    result = dict(schema_version=1, app_version=app_version, os=platform.mac_ver()[0], architecture=platform.machine(),
                  measured_at=time.strftime('%Y-%m-%dT%H:%M:%S%z'), elapsed_seconds=elapsed,
                  warmup_seconds=args.warmup, budget_percent=args.budget,
                  total_cpu_percent=round(total, 3), resident_cpu_percent=round(resident, 3),
                  reaped_child_cpu_percent=round(child_cpu_percent, 3) if complete else None,
                  accounting_errors=sorted(usage_errors), processes=processes, intervals=intervals,
                  host_control_ready_before=ready_before, host_control_ready_after=ready_after,
                  service_management_in_runner=embedded,
                  services_ready_before=services_before, services_ready_after=services_after,
                  shell_closed=args.shell_closed,
                  cpu_gate_passed=not issues, issues=sorted(issues),
                  android_runtime_pids=sorted(pid for pid, row in after.items()
                                              if row['name'] == 'MPTAndroidTools.Runtime'),
                  limitations='Process sums are not system memory savings. Verify live delivery and energy separately.')
    if args.footprint:
        result.update(initial_physical_footprint_bytes=total_footprint(before, first_usage),
                      final_physical_footprint_bytes=total_footprint(after, last_usage),
                      footprint_errors=sorted(usage_errors))
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(result, indent=2) + '\n')
    print(json.dumps(result, indent=2), flush=True)
    return 0 if not issues and not usage_errors else 1


if __name__ == '__main__':
    raise SystemExit(main())
