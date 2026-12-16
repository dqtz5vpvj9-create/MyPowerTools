#!/usr/bin/env python3
"""Measure the installed macOS process group; nonzero exit means CPU acceptance failed."""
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
    # Darwin sys/resource.h, RUSAGE_INFO_V0. Request exactly the buffer version
    # declared here so that newer kernels leave the end of the buffer intact.
    _fields_ = [('uuid', ctypes.c_uint8 * 16)] + [
        (name, ctypes.c_uint64) for name in (
            'user_time', 'system_time', 'package_idle_wakeups', 'interrupt_wakeups',
            'pageins', 'wired_size', 'resident_size', 'physical_footprint',
            'start_abstime', 'exit_abstime')]


@functools.lru_cache(maxsize=1)
def libproc_usage():
    fn = ctypes.CDLL('/usr/lib/libproc.dylib', use_errno=True).proc_pid_rusage
    fn.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.POINTER(RusageInfoV0))
    fn.restype = ctypes.c_int
    return fn


def read_usage(pid):
    usage = RusageInfoV0()
    if libproc_usage()(pid, 0, ctypes.byref(usage)) != 0:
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--app', type=Path, default=Path('/Applications/MyPowerTools.app'))
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--warmup', type=float, default=60)
    parser.add_argument('--duration', type=float, default=120)
    parser.add_argument('--interval', type=float, default=5)
    parser.add_argument('--budget', type=float, default=1.0)
    parser.add_argument('--shell-closed', action='store_true',
                        help='Separate comparison after explicitly closing the UI. Require Shell to stay absent.')
    parser.add_argument('--footprint', action='store_true',
                        help='Also record physical footprint and wake-up counters using macOS libproc')
    parser.add_argument('--required-host', action='append', default=[], help='Host required by an explicitly enabled background task')
    args = parser.parse_args()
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
    print(f'Warm-up {args.warmup:g}s, then observe {args.duration:g}s. Leave MPT idle.', flush=True)
    time.sleep(args.warmup)
    # Both probes are outside the CPU window. The CLI is itself a bundled process.
    ready_before = runner_ready(app)
    before = snapshot(app)
    usage_errors = set()
    first_usage = sample_usage(before, usage_errors) if args.footprint else {}
    last_usage = first_usage
    started = time.monotonic()
    previous, previous_time = before, started
    intervals, issues = [], set()
    required = REQUIRED | set(args.required_host)
    if args.shell_closed:
        required.discard('MyPowerTools.Shell.Avalonia')
        if any(row['name'] == 'MyPowerTools.Shell.Avalonia' for row in before.values()):
            issues.add('Shell must have exited for the closed UI comparison.')
    for path in (app / 'Contents/MacOS/ServiceUnits/units').glob('*.json'):
        manifest = json.loads(path.read_text(encoding='utf-8-sig'))
        name = Path(manifest['exec']).name
        if manifest.get('autostart', False): required.add(name)
    running_names = {row['name'] for row in before.values()}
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
        if args.footprint:
            last_usage = sample_usage(after, usage_errors)
            interval['physical_footprint_bytes'] = total_footprint(after, last_usage)
            for pid, usage in last_usage.items():
                if pid in first_usage and usage.start_abstime != first_usage[pid].start_abstime:
                    issues.add(f'PID {pid} was reused during measurement.')
        intervals.append(interval)
        previous, previous_time = after, now
    elapsed = previous_time - started
    ready_after = runner_ready(app)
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
    # Rounding each host before aggregation can hide an over-budget result.
    # Keep the decision at full precision; tolerate only floating-point noise
    # at the exact limit, not the three-decimal display rounding.
    total = math.fsum(cpu_percent.values())
    if total > args.budget and not math.isclose(total, args.budget, rel_tol=1e-12):
        issues.add(f'Combined CPU {total:.9g}% exceeds the {args.budget:g}% single-core budget.')
    diagnostic = args.duration < 120 or args.warmup < 60 or args.budget > 1
    if diagnostic:
        issues.add('Diagnostic settings do not satisfy the default release observation requirements.')
    result = dict(schema_version=1, app_version=app_version, os=platform.mac_ver()[0], architecture=platform.machine(),
                  measured_at=time.strftime('%Y-%m-%dT%H:%M:%S%z'), elapsed_seconds=elapsed,
                  warmup_seconds=args.warmup, budget_percent=args.budget,
                  total_cpu_percent=round(total, 3), processes=processes, intervals=intervals,
                  host_control_ready_before=ready_before, host_control_ready_after=ready_after,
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
