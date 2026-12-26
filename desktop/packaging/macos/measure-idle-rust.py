#!/usr/bin/env python3
"""Inspect a Rust MyPowerTools macOS app bundle's idle CPU and physical footprint."""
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

# New Rust desktop binaries (no legacy .NET runtime).
REQUIRED_STANDARD = {"MyPowerTools", "mpt-core"}
REQUIRED_SHELL_CLOSED = {"mpt-core"}


class RusageInfoV0(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [
        (name, ctypes.c_uint64)
        for name in (
            "user_time",
            "system_time",
            "package_idle_wakeups",
            "interrupt_wakeups",
            "pageins",
            "wired_size",
            "resident_size",
            "physical_footprint",
            "start_abstime",
            "exit_abstime",
        )
    ]


class RusageInfoV1(RusageInfoV0):
    _fields_ = [
        (name, ctypes.c_uint64)
        for name in (
            "child_user_time",
            "child_system_time",
            "child_package_idle_wakeups",
            "child_interrupt_wakeups",
            "child_pageins",
            "child_elapsed_abstime",
        )
    ]


@functools.lru_cache(maxsize=1)
def seconds_per_tick():
    info = (ctypes.c_uint32 * 2)()
    timebase = ctypes.CDLL("/usr/lib/libSystem.B.dylib").mach_timebase_info
    timebase.argtypes = (ctypes.POINTER(ctypes.c_uint32),)
    timebase.restype = ctypes.c_int
    if timebase(info) or not info[0] or not info[1]:
        raise OSError("mach_timebase_info failed")
    return info[0] / info[1] / 1e9


@functools.lru_cache(maxsize=1)
def libproc_usage():
    fn = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True).proc_pid_rusage
    fn.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.POINTER(RusageInfoV1))
    fn.restype = ctypes.c_int
    return fn


def read_usage(pid):
    usage = RusageInfoV1()
    if libproc_usage()(pid, 1, ctypes.byref(usage)) != 0:
        raise OSError(ctypes.get_errno(), "proc_pid_rusage failed")
    return usage


def sample_usage(rows, errors):
    values = {}
    for pid in rows:
        try:
            values[pid] = read_usage(pid)
        except (OSError, AttributeError) as error:
            errors.add(f"PID {pid}: {error}")
    return values


def reaped_children(start, end, pid, issues):
    if start is None or end is None or not start.start_abstime or start.start_abstime != end.start_abstime:
        return None
    changes = [
        getattr(end, key) - getattr(start, key)
        for key in (
            "child_user_time",
            "child_system_time",
            "child_elapsed_abstime",
            "child_interrupt_wakeups",
            "child_package_idle_wakeups",
        )
    ]
    if min(changes) < 0:
        issues.add(f"PID {pid}: child resource counters decreased.")
        return None
    user, system, _elapsed, interrupts, idle = changes
    if any(changes):
        issues.add(f"Process group changed: PID {pid} reaped one or more children.")
    seconds = (user + system) * seconds_per_tick() if (user or system) else 0.0
    return {
        "cpu_seconds": seconds,
        "interrupt_wakeups": interrupts,
        "package_idle_wakeups": idle,
    }


def total_footprint(rows, usage):
    if not rows or rows.keys() != usage.keys():
        return None
    return sum(value.physical_footprint for value in usage.values())


def parse_cpu_seconds(value):
    days, _, clock = value.rpartition("-")
    return (int(days) * 86400 if days else 0) + sum(
        float(part) * 60**index for index, part in enumerate(reversed(clock.split(":")))
    )


def snapshot(app):
    rows = {}
    output = subprocess.check_output(["ps", "-axo", "pid,ppid,time,rss,comm"], text=True)
    prefix = app.as_posix().rstrip("/") + "/"
    for line in output.splitlines()[1:]:
        fields = line.strip().split(None, 4)
        if len(fields) != 5:
            continue
        pid, parent, cpu, rss, executable = fields
        rows[int(pid)] = {
            "pid": int(pid),
            "parent": int(parent),
            "cpu_seconds": parse_cpu_seconds(cpu),
            "rss_kib": int(rss),
            "name": Path(executable).name,
            "in_bundle": executable.startswith(prefix),
        }
    selected = {pid for pid, row in rows.items() if row["in_bundle"]}
    while True:
        expanded = selected | {pid for pid, row in rows.items() if row["parent"] in selected}
        if expanded == selected:
            return {pid: rows[pid] for pid in selected}
        selected = expanded


def core_ready(app):
    cli = app / "Contents/MacOS/Cli/mpt"
    if not cli.is_file():
        return False
    try:
        probe = subprocess.run([str(cli), "core", "ping"], capture_output=True, text=True, timeout=10, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return probe.returncode == 0


def show_snapshot(app, version, output):
    rows = snapshot(app)
    errors = set()
    usage = sample_usage(rows, errors)
    after = snapshot(app)
    if not rows:
        errors.add("No running processes for this installation.")
    if {pid: (p["name"], p["parent"]) for pid, p in rows.items()} != {
        pid: (p["name"], p["parent"]) for pid, p in after.items()
    }:
        errors.add("Process group changed during sampling. Run again.")
    for pid, reading in usage.items():
        if not reading.start_abstime or reading.exit_abstime:
            errors.add(f"PID {pid} was starting or exiting. Run again.")
    total = None if errors else total_footprint(rows, usage)
    processes = sorted(
        (
            {
                "pid": pid,
                "name": rows[pid]["name"],
                "parent": rows[pid]["parent"],
                "physical_footprint_bytes": u.physical_footprint,
            }
            for pid, u in usage.items()
        ),
        key=lambda p: (-p["physical_footprint_bytes"], p["pid"]),
    )
    stamp = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    report = {
        "schema_version": 1,
        "runtime": "rust",
        "mode": "snapshot",
        "measured_at": stamp,
        "app_version": version,
        "processes": processes,
        "physical_footprint_bytes": total,
        "footprint_errors": sorted(errors),
    }
    print(json.dumps(report, indent=2))
    if output:
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return int(bool(errors))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, default=Path("/Applications/MyPowerTools.app"))
    parser.add_argument("--output", type=Path, help="JSON report path (required for timed CPU test)")
    parser.add_argument("--snapshot", action="store_true", help="Immediate footprint snapshot only")
    parser.add_argument("--warmup", type=float, default=60)
    parser.add_argument("--duration", type=float, default=120)
    parser.add_argument("--interval", type=float, default=5)
    parser.add_argument("--budget", type=float, default=1.0)
    parser.add_argument("--shell-closed", action="store_true", help="Require MyPowerTools GUI process to stay absent")
    parser.add_argument("--footprint", action="store_true", help="Record physical footprint and wake-up counters")
    parser.add_argument("--required-host", action="append", default=[], help="Additional expected resident executable name")
    args = parser.parse_args()

    if not args.snapshot and not args.output:
        parser.error("--output is required for the timed CPU test.")
    if platform.system() != "Darwin":
        parser.error("Run this gate on the actual macOS 13+ device.")
    if not all(math.isfinite(v) for v in (args.duration, args.interval, args.budget, args.warmup)):
        parser.error("Duration, interval, budget, and warm-up must be finite numbers.")
    if min(args.duration, args.interval, args.budget) <= 0 or args.warmup < 0:
        parser.error("Duration, interval, and budget must be positive; warm-up cannot be negative.")

    app = args.app.resolve()
    if not app.is_dir():
        parser.error("The complete installed app bundle is required.")
    with (app / "Contents/Info.plist").open("rb") as fh:
        app_version = plistlib.load(fh).get("CFBundleShortVersionString", "unknown")

    if args.snapshot:
        return show_snapshot(app, app_version, args.output)

    print(f"Warm-up {args.warmup:g}s, then observe {args.duration:g}s. Leave MPT idle.", flush=True)
    time.sleep(args.warmup)
    ready_before = core_ready(app)
    before = snapshot(app)
    usage_errors = set()
    first_usage = sample_usage(before, usage_errors)
    last_usage = first_usage
    started = time.monotonic()
    previous, previous_time = before, started
    intervals, issues = [], set()

    required = set(REQUIRED_SHELL_CLOSED if args.shell_closed else REQUIRED_STANDARD)
    required.update(args.required_host)
    running_names = {row["name"] for row in before.values()}
    if args.shell_closed and "MyPowerTools" in running_names:
        issues.add("MyPowerTools GUI process must be absent for --shell-closed.")
    missing = required - running_names
    if missing:
        issues.add("Missing required hosts: " + ", ".join(sorted(missing)))

    after = before
    while time.monotonic() - started < args.duration:
        time.sleep(min(args.interval, max(0.0, args.duration - (time.monotonic() - started))))
        after, now = snapshot(app), time.monotonic()
        if set(after) != set(before):
            issues.add("Process group changed during observation; repeat after startup settles.")
        cpu = sum(max(0.0, row["cpu_seconds"] - previous[pid]["cpu_seconds"]) for pid, row in after.items() if pid in previous)
        prior_usage, last_usage = last_usage, sample_usage(after, usage_errors)
        for pid, usage in last_usage.items():
            if not usage.start_abstime or usage.exit_abstime:
                issues.add(f"PID {pid} was starting or exiting.")
            elif pid in first_usage and usage.start_abstime != first_usage[pid].start_abstime:
                issues.add(f"PID {pid} was reused during measurement.")
        reaped = [reaped_children(prior_usage.get(pid), u, pid, issues) for pid, u in last_usage.items()]
        entry = {
            "elapsed_seconds": round(now - started, 3),
            "rss_kib": sum(row["rss_kib"] for row in after.values()),
        }
        if set(previous) == set(after) and all(d is not None for d in reaped):
            extra = math.fsum(d["cpu_seconds"] for d in reaped)
            entry["cpu_percent"] = round((cpu + extra) / (now - previous_time) * 100.0, 3)
            entry["reaped_child_cpu_percent"] = round(extra / (now - previous_time) * 100.0, 3)
        else:
            entry["cpu_percent"] = round(cpu / (now - previous_time) * 100.0, 3)
            entry["reaped_child_cpu_percent"] = None
        if args.footprint:
            entry["physical_footprint_bytes"] = total_footprint(after, last_usage)
        intervals.append(entry)
        previous, previous_time = after, now

    elapsed = previous_time - started
    ready_after = core_ready(app)
    if not (ready_before and ready_after):
        issues.add("mpt core ping did not succeed both before and after the observation window.")

    cpu_percent = {
        pid: max(0.0, row["cpu_seconds"] - before[pid]["cpu_seconds"]) / elapsed * 100.0
        for pid, row in after.items()
        if pid in before
    }
    processes = []
    for pid, pct in cpu_percent.items():
        item = {
            "pid": pid,
            "parent": after[pid]["parent"],
            "name": after[pid]["name"],
            "rss_kib": after[pid]["rss_kib"],
            "rss_change_kib": after[pid]["rss_kib"] - before[pid]["rss_kib"],
            "cpu_percent": round(pct, 3),
        }
        if args.footprint:
            start, end = first_usage.get(pid), last_usage.get(pid)
            if start is not None and end is not None and start.start_abstime == end.start_abstime:
                item.update(
                    physical_footprint_bytes=end.physical_footprint,
                    footprint_change_bytes=end.physical_footprint - start.physical_footprint,
                    interrupt_wakeups=end.interrupt_wakeups - start.interrupt_wakeups,
                    package_idle_wakeups=end.package_idle_wakeups - start.package_idle_wakeups,
                )
        processes.append(item)

    children = {pid: reaped_children(first_usage.get(pid), last_usage.get(pid), pid, issues) for pid in cpu_percent}
    complete = (not usage_errors) and set(before) == set(after) and all(d is not None for d in children.values())
    if not complete:
        issues.add("Incomplete child CPU accounting. Repeat with a stable process group.")
    child_cpu = (math.fsum(d["cpu_seconds"] for d in children.values()) / elapsed * 100.0) if complete else None
    resident = math.fsum(cpu_percent.values())
    total = resident + (child_cpu or 0.0)
    if total > args.budget and not math.isclose(total, args.budget, rel_tol=1e-12):
        issues.add(f"Combined CPU {total:.9g}% exceeds the {args.budget:g}% single-core budget.")
    if args.duration < 120 or args.warmup < 60 or args.budget > 1:
        issues.add("Diagnostic settings do not satisfy default release acceptance requirements.")

    report = {
        "schema_version": 1,
        "runtime": "rust",
        "app_version": app_version,
        "os": platform.mac_ver()[0],
        "architecture": platform.machine(),
        "measured_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "elapsed_seconds": elapsed,
        "warmup_seconds": args.warmup,
        "budget_percent": args.budget,
        "total_cpu_percent": round(total, 3),
        "resident_cpu_percent": round(resident, 3),
        "reaped_child_cpu_percent": round(child_cpu, 3) if complete else None,
        "accounting_errors": sorted(usage_errors),
        "processes": processes,
        "intervals": intervals,
        "core_ready_before": ready_before,
        "core_ready_after": ready_after,
        "shell_closed": args.shell_closed,
        "cpu_gate_passed": not issues,
        "issues": sorted(issues),
    }
    if args.footprint:
        report.update(
            initial_physical_footprint_bytes=total_footprint(before, first_usage),
            final_physical_footprint_bytes=total_footprint(after, last_usage),
            footprint_errors=sorted(usage_errors),
        )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2), flush=True)
    return 0 if not issues and not usage_errors else 1


if __name__ == "__main__":
    raise SystemExit(main())
