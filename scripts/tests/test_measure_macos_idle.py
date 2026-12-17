"""Portable regressions for the CPU gate; no live processes or services are changed."""
import contextlib
import importlib.util
import io
import json
from pathlib import Path
import plistlib
import tempfile
import unittest
from unittest import mock


SCRIPT = Path(__file__).resolve().parents[1] / 'measure-macos-idle.py'
SPEC = importlib.util.spec_from_file_location('measure_macos_idle', SCRIPT)
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)


class FakeClock:
    def __init__(self):
        self.now = 0.0

    def monotonic(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def processes(cpu_seconds=(0.0, 0.0, 0.0)):
    names = sorted(gate.REQUIRED)
    return {pid: dict(pid=pid, parent=1, name=name, rss_kib=1024, cpu_seconds=cpu)
            for pid, (name, cpu) in enumerate(zip(names, cpu_seconds), start=10)}


class ReadinessTests(unittest.TestCase):
    def test_only_successful_ping_counts(self):
        with mock.patch.object(gate.subprocess, 'run') as run:
            for code, output, expected in ((0, 'running\n', True), (0, 'help', False), (1, 'running', False)):
                run.return_value = mock.Mock(returncode=code, stdout=output)
                self.assertEqual(expected, gate.runner_ready(Path('example')))
                self.assertEqual(['runner', 'ping'], run.call_args.args[0][1:])
            for error in (FileNotFoundError(), gate.subprocess.TimeoutExpired('ping', 10)):
                run.side_effect = error
                self.assertFalse(gate.runner_ready(Path('example')))


class CpuGateTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        root = Path(self.temporary.name)
        self.app = root / 'MyPowerTools.app'
        self.units = self.app / 'Contents/MacOS/ServiceUnits/units'
        self.units.mkdir(parents=True)
        with (self.app / 'Contents/Info.plist').open('wb') as stream:
            plistlib.dump({'CFBundleShortVersionString': '1.2.3'}, stream)
        self.output = root / 'reports/idle.json'
        probe = mock.patch.object(gate, 'runner_ready', return_value=True)
        self.ready = probe.start()
        self.addCleanup(probe.stop)
        usage = mock.patch.object(gate, 'read_usage', side_effect=lambda pid: gate.RusageInfoV1(start_abstime=pid))
        usage.start()
        self.addCleanup(usage.stop)

    def run_gate(self, options=(), before=None, after=None):
        before = processes() if before is None else before
        after = before if after is None else after
        clock = FakeClock()
        snapshots = iter([before])

        def snapshot(_app):
            return next(snapshots, after)

        argv = [str(SCRIPT), '--app', str(self.app), '--output', str(self.output), *options]
        with mock.patch.object(gate.platform, 'system', return_value='Darwin'), \
                mock.patch.object(gate.platform, 'mac_ver', return_value=('15.0', (), '')), \
                mock.patch.object(gate.time, 'monotonic', side_effect=clock.monotonic), \
                mock.patch.object(gate.time, 'sleep', side_effect=clock.sleep), \
                mock.patch.object(gate, 'snapshot', side_effect=snapshot), \
                mock.patch('sys.argv', argv), \
                contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()):
            code = gate.main()
        return code, json.loads(self.output.read_text())

    def test_embedded_services_require_catalog_and_forbid_a_second_manager(self):
        (self.units.parent / 'runner-hosted').write_text('1')
        (self.units / 'sample.service.json').write_text(json.dumps(dict(exec='Tool', toolId='test')))
        rows = {pid: row for pid, row in processes().items() if row['name'] != 'MyPowerTools.ServiceManager'}
        with mock.patch.object(gate.subprocess, 'run') as probe:
            probe.return_value = mock.Mock(returncode=0, stdout='[{"unitId":"sample.service"}]')
            code, report = self.run_gate(before=rows)
            self.assertEqual(0, code, report['issues'])
            self.assertEqual(2, probe.call_count)
            self.assertTrue(report['services_ready_after'])
            self.assertEqual(1, self.run_gate()[0])
            self.assertEqual(1, self.run_gate(('--required-host', 'MyPowerTools.ServiceManager'), rows)[0])
            for output in ('[]', 'invalid', '[{"unitId":"other"}]'):
                probe.return_value = mock.Mock(returncode=0, stdout=output)
                self.assertEqual(1, self.run_gate(before=rows)[0])

    def test_snapshot_sorts_physical_memory_skips_probes_and_cannot_pass_cpu_gate(self):
        def usage(pid):
            return gate.RusageInfoV1(start_abstime=pid, physical_footprint=pid * 1048576)
        with mock.patch.object(gate, 'read_usage', side_effect=usage):
            code, report = self.run_gate(('--snapshot',))
        self.assertEqual(0, code)
        self.assertEqual([12, 11, 10], [p['pid'] for p in report['processes']])
        self.assertEqual(33 * 1048576, report['physical_footprint_bytes'])
        self.assertNotIn('cpu_gate_passed', report)
        self.ready.assert_not_called()

    def test_snapshot_rejects_incomplete_and_changing_groups(self):
        with mock.patch.object(gate, 'read_usage', return_value=gate.RusageInfoV1(
                start_abstime=10, physical_footprint=1024)):
            for before, after in [({}, {}), (processes(), {}), ({}, processes())]:
                code, report = self.run_gate(('--snapshot',), before, after)
                self.assertEqual(1, code)
                self.assertIsNone(report['physical_footprint_bytes'])
        with mock.patch.object(gate, 'read_usage', side_effect=PermissionError('unavailable')):
            code, report = self.run_gate(('--snapshot',))
            self.assertEqual(1, code)
            self.assertIsNone(report['physical_footprint_bytes'])

    def test_snapshot_runs_without_a_file_and_timed_test_requires_an_output(self):
        with mock.patch.object(gate.platform, 'system', return_value='Darwin'), \
                mock.patch.object(gate, 'snapshot', return_value=processes()), \
                mock.patch.object(gate, 'read_usage', return_value=gate.RusageInfoV1(
                    start_abstime=1, physical_footprint=1048576)), \
                mock.patch('sys.argv', [str(SCRIPT), '--app', str(self.app), '--snapshot']), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(0, gate.main())
            self.assertIn('3.0  (3)', out.getvalue())
        with mock.patch('sys.argv', [str(SCRIPT)]), contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                gate.main()

    def test_idle_complete_installation_passes(self):
        code, report = self.run_gate()
        self.assertEqual(0, code)
        self.assertTrue(report['cpu_gate_passed'])
        self.assertEqual(120, report['elapsed_seconds'])
        self.assertEqual('1.2.3', report['app_version'])
        self.assertEqual(24, len(report['intervals']))

    def test_closed_ui_comparison_checks_both_shell_absence_and_host_control(self):
        closed = {pid: row for pid, row in processes().items() if row['name'] != 'MyPowerTools.Shell.Avalonia'}
        self.assertEqual(1, self.run_gate(before=closed)[0])
        self.assertEqual(1, self.run_gate(('--shell-closed',))[0])
        code, report = self.run_gate(('--shell-closed',), before=closed)
        self.assertEqual(0, code)
        self.assertTrue(report['shell_closed'])
        self.ready.return_value = False
        self.assertEqual(1, self.run_gate(('--shell-closed',), before=closed)[0])

    def test_unresponsive_live_runner_cannot_pass(self):
        for values in ((False, True), (True, False), (False, False)):
            with self.subTest(values=values):
                self.ready.side_effect = values
                code, report = self.run_gate()
                self.assertEqual(1, code)
                self.assertFalse(report['cpu_gate_passed'])
                self.assertEqual(values, (report['host_control_ready_before'], report['host_control_ready_after']))
                self.assertTrue(any('HostControl' in issue for issue in report['issues']))

    def test_combined_cpu_budget_boundary(self):
        for cpu, expected, percent in ((0.4, 0, 1.0), (0.6, 1, 1.5)):
            with self.subTest(cpu=cpu):
                code, report = self.run_gate(after=processes((cpu,) * 3))
                self.assertEqual(expected, code)
                self.assertEqual(expected == 0, report['cpu_gate_passed'])
                self.assertEqual(percent, report['total_cpu_percent'])

    def test_footprint_distinguishes_rss_and_counts_wakeups_and_all_android_hosts(self):
        before = processes()
        for pid in (13, 14):
            before[pid] = dict(before[10], pid=pid, parent=10, name='MPTAndroidTools.Runtime')
        def usage(pid):
            sample = (probe.call_count - 1) // len(before)
            return gate.RusageInfoV1(start_abstime=pid, physical_footprint=2048 + sample,
                                     package_idle_wakeups=sample, interrupt_wakeups=sample * 2)
        with mock.patch.object(gate, 'read_usage', side_effect=usage) as probe:
            code, report = self.run_gate(('--footprint',), before=before)
        self.assertEqual(0, code)
        self.assertEqual([13, 14], report['android_runtime_pids'])
        self.assertEqual(5 * 2048, report['initial_physical_footprint_bytes'])
        self.assertEqual(5 * 2072, report['final_physical_footprint_bytes'])
        self.assertEqual(5 * 1024, report['intervals'][-1]['rss_kib'])
        self.assertEqual(24, report['processes'][-1]['footprint_change_bytes'])
        self.assertEqual(24, report['processes'][-1]['package_idle_wakeups'])
        self.assertEqual(48, report['processes'][-1]['interrupt_wakeups'])
        self.assertEqual(10, report['processes'][-1]['parent'])

    def test_incomplete_footprint_is_never_reported_as_zero_or_a_successful_run(self):
        with mock.patch.object(gate, 'read_usage', side_effect=PermissionError('unavailable')):
            code, report = self.run_gate(('--footprint',))
        self.assertEqual(1, code)
        self.assertFalse(report['cpu_gate_passed'])
        self.assertIsNone(report['reaped_child_cpu_percent'])
        self.assertIsNone(report['final_physical_footprint_bytes'])
        self.assertEqual(3, len(report['footprint_errors']))

    def test_same_pid_with_different_start_time_is_not_a_stable_process(self):
        with mock.patch.object(gate, 'read_usage',
                               side_effect=lambda pid: gate.RusageInfoV1(start_abstime=probe.call_count)) as probe:
            code, report = self.run_gate(('--footprint',))
        self.assertEqual(1, code)
        self.assertFalse(report['cpu_gate_passed'])
        self.assertNotIn('interrupt_wakeups', report['processes'][0])

    def test_gate_compares_unrounded_combined_cpu(self):
        # ps supplies hundredths of a CPU second; monotonic time is fractional.
        # 1.30 / 129.99 * 100 is over 1%, but rounding each host first gives 1%.
        code, report = self.run_gate(('--duration', '129.99', '--interval', '130'),
                                     after=processes((0.45, 0.45, 0.40)))
        self.assertEqual(1, code)
        self.assertFalse(report['cpu_gate_passed'])
        self.assertTrue(any('exceeds' in issue for issue in report['issues']))

    def test_missing_core_host_fails(self):
        before = processes()
        missing = before.pop(10)['name']
        code, report = self.run_gate(before=before)
        self.assertEqual(1, code)
        self.assertIn('Missing required hosts: ' + missing, report['issues'])

    def test_explicit_required_host_fails_when_missing(self):
        code, report = self.run_gate(('--required-host', 'Enabled.Service'))
        self.assertEqual(1, code)
        self.assertIn('Missing required hosts: Enabled.Service', report['issues'])

    def test_component_switch_controls_required_and_forbidden_services(self):
        path = self.app / 'Contents/MacOS/modules/suite/modules/member/ui/tool.json'
        path.parent.mkdir(parents=True)
        path.write_text(json.dumps(dict(toolId='example', ownerModuleId='suite.member')))
        state = self.app.parent / 'modules.enabled.json'
        state.write_text(json.dumps(dict(DefaultMode='allowlist', EnabledModules=[])))
        options = ('--module-state', str(state))
        unit = self.units / 'example.json'
        unit.write_text(json.dumps(dict(toolId='example', exec='Fixture.Service', autostart=True)))
        self.assertEqual(0, self.run_gate(options)[0])
        before = processes()
        before[33] = dict(before[10], name='Fixture.Service')
        code, report = self.run_gate(options, before=before)
        self.assertEqual(1, code)
        self.assertIn('Disabled hosts still running: Fixture.Service', report['issues'])
        state.write_text(json.dumps(dict(DefaultMode='allowlist', EnabledModules=['SUITE.MEMBER'])))
        self.assertEqual(1, self.run_gate(options)[0])
        self.assertEqual(0, self.run_gate(options, before=before)[0])

    def test_only_autostart_services_must_be_running(self):
        for autostart in (True, False):
            with self.subTest(autostart=autostart):
                (self.units / 'service.json').write_text(json.dumps({
                    'exec': '/Applications/MyPowerTools.app/Contents/MacOS/Fixture.Service',
                    'autostart': autostart,
                }))
                code, report = self.run_gate()
                self.assertEqual(int(autostart), code)
                self.assertEqual(autostart, 'Missing required hosts: Fixture.Service' in report['issues'])

    def test_reaped_child_between_snapshots_counts_once_and_rejects_unstable_run(self):
        # CPU registers at reap time. The child itself is missing from every ps sample.
        for options in ((), ('--footprint',)):
            with self.subTest(options=options):
                def usage(pid):
                    ended = pid == 10 and probe.call_count > 3
                    return gate.RusageInfoV1(start_abstime=pid, child_user_time=24000000 if ended else 0,
                                               child_system_time=6000000 if ended else 0,
                                               child_interrupt_wakeups=8 if ended else 0)
                with mock.patch.object(gate, 'read_usage', side_effect=usage) as probe, \
                        mock.patch.object(gate, 'seconds_per_tick', return_value=125 / 3 / 1e9):
                    code, report = self.run_gate(options, after=processes((0.12, 0, 0)))
                self.assertEqual(1, code)
                self.assertEqual(0.1, report['resident_cpu_percent'])
                self.assertEqual(1.042, report['reaped_child_cpu_percent'])
                self.assertEqual(1.142, report['total_cpu_percent'])
                self.assertEqual(8, report['processes'][0]['reaped_children']['interrupt_wakeups'])
                self.assertEqual(25, report['intervals'][0]['reaped_child_cpu_percent'])
                self.assertEqual(0, report['intervals'][1]['reaped_child_cpu_percent'])
                self.assertTrue(any('reaped' in x for x in report['issues']))
                self.assertTrue(any('exceeds' in x for x in report['issues']))

    def test_existing_children_counters_are_baselines_and_decreases_are_not_idle(self):
        first = gate.RusageInfoV1(start_abstime=1, child_user_time=555)
        issues = set()
        self.assertEqual(0, gate.reaped_children(first, first, 11, issues)['cpu_seconds'])
        self.assertFalse(issues)
        self.assertIsNone(gate.reaped_children(first, gate.RusageInfoV1(start_abstime=1), 11, issues))
        self.assertTrue(issues)

    def test_even_a_cheap_reaped_child_is_churn(self):
        def usage(pid):
            return gate.RusageInfoV1(start_abstime=pid, child_elapsed_abstime=int(probe.call_count > 3))
        with mock.patch.object(gate, 'read_usage', side_effect=usage) as probe:
            code, report = self.run_gate()
        self.assertEqual(1, code)
        self.assertFalse(report['cpu_gate_passed'])
        self.assertEqual(0, report['total_cpu_percent'])

    def test_process_churn_fails(self):
        after = processes()
        after[20] = dict(after[10], pid=20, name='New.Service')
        code, report = self.run_gate(after=after)
        self.assertEqual(1, code)
        self.assertIn('Process group changed during observation; repeat after startup settles.',
                      report['issues'])

    def test_short_observation_is_diagnostic(self):
        code, report = self.run_gate(('--duration', '119'))
        self.assertEqual(1, code)
        self.assertTrue(any('Diagnostic' in issue for issue in report['issues']))

    def test_invalid_numeric_arguments_are_rejected_before_measurement(self):
        # A NaN budget used to accept arbitrarily high CPU because all its
        # comparisons are false. Other nonfinite arguments can hang or crash.
        for option in ('--duration', '--interval', '--budget', '--warmup'):
            values = ('nan', 'inf', '-inf') + (() if option == '--warmup' else ('0', '-1'))
            for value in values:
                with self.subTest(option=option, value=value):
                    argv = [str(SCRIPT), '--app', str(self.app),
                            '--output', str(self.output), f'{option}={value}']
                    with mock.patch.object(gate.platform, 'system', return_value='Darwin'), \
                            mock.patch.object(gate.time, 'sleep') as sleep, \
                            mock.patch('sys.argv', argv), \
                            contextlib.redirect_stderr(io.StringIO()), \
                            contextlib.redirect_stdout(io.StringIO()):
                        # Fail fast in the regression test if validation lets an
                        # invalid value reach measurement; do not wait or loop.
                        sleep.side_effect = AssertionError('measurement began for invalid input')
                        with self.assertRaises(SystemExit) as raised:
                            gate.main()
                        self.assertEqual(2, raised.exception.code)
                        sleep.assert_not_called()


class ChildAccountingTests(unittest.TestCase):
    @unittest.skipUnless(gate.platform.system() == 'Darwin', 'requires Darwin resource counters')
    def test_kernel_child_time_matches_getrusage(self):
        import os
        import resource
        import subprocess
        import sys

        def child_cpu():
            usage = resource.getrusage(resource.RUSAGE_CHILDREN)
            return usage.ru_utime + usage.ru_stime

        start = gate.read_usage(os.getpid())
        before = child_cpu()
        subprocess.run([sys.executable, '-I', '-c', 'sum(i * i for i in range(200000))'], check=True)
        delta = child_cpu() - before
        end = gate.read_usage(os.getpid())
        issues = set()
        child = gate.reaped_children(start, end, os.getpid(), issues)
        self.assertGreater(delta, 0)
        self.assertAlmostEqual(delta, child['cpu_seconds'], delta=0.0001)
        self.assertTrue(any('reaped' in issue for issue in issues))


class SnapshotTests(unittest.TestCase):
    def test_cpu_time_formats(self):
        for value, expected in [('00:00.03', 0.03), ('02:03.45', 123.45),
                                ('01:02:03.45', 3723.45), ('2-01:02:03', 176523)]:
            with self.subTest(value=value):
                self.assertAlmostEqual(expected, gate.cpu_seconds(value))

    def test_snapshot_counts_bundle_and_transitive_children_only(self):
        app = Path('/Applications/MyPowerTools.app')
        output = '''  PID  PPID      TIME   RSS COMM
  10     1   0:01.00  1024 /Applications/MyPowerTools.app/Contents/MacOS/Host
  11    10   0:02.00  2048 /usr/bin/child
  12    11   0:03.00  4096 /usr/bin/grandchild
  20     1   0:04.00  8192 /Applications/MyPowerTools.app.other/Host
  21     1   0:05.00  8192 /usr/bin/unrelated
'''
        with mock.patch.object(gate.subprocess, 'check_output', return_value=output):
            result = gate.snapshot(app)
        self.assertEqual({10, 11, 12}, set(result))
        self.assertEqual('Host', result[10]['name'])
        self.assertEqual(3.0, result[12]['cpu_seconds'])


if __name__ == '__main__':
    unittest.main()
