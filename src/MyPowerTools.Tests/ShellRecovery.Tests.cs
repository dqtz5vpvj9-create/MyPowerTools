using MyPowerTools.Shell.Avalonia.Services;
using MyPowerTools.Shell.Avalonia.ViewModels;
using MyPowerTools.Shell.Avalonia;
using MyPowerTools.AvaloniaSdk;
using HostProto = MyPowerTools.Protocol.HostControl.V1;

namespace MyPowerTools.Tests;

/// <summary>Pins docs/desktop/ui-recovery-contract.md.</summary>
public sealed class ShellRecoveryTests
{
    private static readonly string Root = FindRepositoryRoot();

    [Theory]
    [InlineData("offline")]
    [InlineData("restarting")]
    [InlineData("stream-lost")]
    public async Task Runner_reconnect_revives_failed_cached_surface_without_a_click(string interruption)
    {
        var probe = new RecoveryProbe();
        var monitor = new HostControlConnectionMonitor(probe);
        await using var events = new ShellRunnerEventService(monitor,
            new HostControlEventStreamMonitor(new UnusedStream()));
        using var tool = NewWebTool();
        var session = new TestSession();
        tool.SetWebSurfaceSession(session);
        events.RunnerRecovered += tool.ReviveFailedWebSurface;

        await monitor.CheckOnceAsync();
        if (interruption == "stream-lost")
            monitor.RequestCheckAfterStreamLoss();
        else
        {
            probe.State = interruption;
            await monitor.CheckOnceAsync();
        }
        Assert.True(tool.IsSurfaceFailed);
        Assert.Equal(0, session.Reloads);
        probe.State = "running";
        await monitor.CheckOnceAsync();
        await monitor.CheckOnceAsync();

        Assert.Equal(1, session.Reloads);
        Assert.True(tool.IsSurfaceReady);
        Assert.False(tool.HasRecoveryAttemptText);
    }

    [Fact]
    public void Persistent_surface_failure_spends_one_automatic_attempt_per_open()
    {
        var attempt = new ToolOpenRecoveryAttempt();
        using var tool = NewWebTool();
        var session = new TestSession { ReloadState = MptWebSurfaceState.Failed };
        var scheduled = 0;
        tool.TryRecoverOpeningSurface = () =>
        {
            if (!attempt.TryBegin(1)) return false;
            scheduled++;
            return true;
        };
        tool.SetWebSurfaceSession(session);
        Assert.True(tool.IsSurfaceLoading);
        tool.ReloadWebSurface();
        tool.ReportSurface("failed", "still offline");

        Assert.True(tool.IsSurfaceFailed);
        Assert.Equal(1, scheduled);
        Assert.Equal(1, session.Reloads);
        Assert.Equal("Reload tool", tool.RecoveryActionLabel);
        Assert.False(tool.HasRecoveryAttemptText);
        Assert.True(attempt.TryBegin(2));
        Assert.False(attempt.TryBegin(1));
    }

    private static ExternalSdkToolViewModel NewWebTool() =>
        new("sample", "Sample", "", "web-surface", "", null, false, [], null,
            _ => Task.FromResult(""), () => Task.CompletedTask, () => Task.CompletedTask);

    private sealed class TestSession : IMptWebSurfaceSession
    {
        public Avalonia.Controls.Control View => throw new NotSupportedException();
        public MptWebSurfaceState State { get; private set; } = MptWebSurfaceState.Failed;
        public MptWebSurfaceState ReloadState { get; init; } = MptWebSurfaceState.Ready;
        public int Reloads { get; private set; }
        public event EventHandler<MptWebSurfaceStateChangedEventArgs>? StateChanged;
        public void Reload()
        {
            Reloads++;
            State = ReloadState;
            StateChanged?.Invoke(this, new MptWebSurfaceStateChangedEventArgs(State, ""));
        }
        public void Dispose() { }
    }

    private sealed class RecoveryProbe : IHostControlConnectionProbe
    {
        public string State { get; set; } = "running";
        public Task<HostControlConnectionProbeResult> PingAsync(CancellationToken token) =>
            State == "offline" ? throw new IOException("offline") :
                Task.FromResult(new HostControlConnectionProbeResult("1", State));
    }

    private sealed class UnusedStream : IHostControlEventSource
    {
        public IAsyncEnumerable<HostProto.HostEvent> SubscribeAsync(ulong lastEventSeq, CancellationToken token) =>
            throw new NotSupportedException();
    }

    [Theory]
    [InlineData("runner-unavailable", "ServiceUnavailable")]
    [InlineData("service-manager-timeout", "ServiceTimeout")]
    [InlineData("runner-credential-mismatch", "CredentialMismatch")]
    [InlineData("runner-access-denied", "AccessDenied")]
    [InlineData("runner-permission-denied", "PermissionDenied")]
    [InlineData("local-file-missing", "FileMissing")]
    [InlineData("local-data-invalid", "DataInvalid")]
    [InlineData("unexpected-page-failure", "Unexpected")]
    [InlineData("ui-fault", "Unexpected")]
    public void Failure_codes_map_to_recovery_kinds(string code, string expected)
    {
        Assert.Equal(Enum.Parse<ShellFailureKind>(expected), ShellRecoveryPlan.KindOf(code));
    }

    [Theory]
    [InlineData("ServiceUnavailable")]
    [InlineData("ServiceTimeout")]
    [InlineData("CredentialMismatch")]
    [InlineData("AccessDenied")]
    [InlineData("PermissionDenied")]
    [InlineData("FileMissing")]
    [InlineData("DataInvalid")]
    [InlineData("Unexpected")]
    [InlineData("SurfaceUnavailable")]
    public void Every_ladder_escalates_without_repeating_and_ends_with_restart(string kindName)
    {
        var kind = Enum.Parse<ShellFailureKind>(kindName);
        var ladder = ShellRecoveryPlan.Ladder(kind);

        Assert.True(ladder.Count >= 2, "a ladder needs at least one escalation");
        Assert.Equal(ladder.Count, ladder.Distinct().Count());
        Assert.Equal(ShellRecoveryStep.RestartApp, ladder[^1]);
        var labels = ladder.Select(step => ShellRecoveryPlan.ActionLabel(step, ShellFailureSource.Runner)).ToArray();
        Assert.Equal(labels.Length, labels.Distinct().Count());
        // Past the end of the ladder the terminal rung keeps being offered.
        Assert.Equal(ShellRecoveryStep.RestartApp, ShellRecoveryPlan.StepFor(kind, 99));
    }

    [Fact]
    public void Service_outage_ladder_starts_then_restarts_the_service_then_the_app()
    {
        Assert.Equal(
            [ShellRecoveryStep.StartService, ShellRecoveryStep.RestartService, ShellRecoveryStep.RestartApp],
            ShellRecoveryPlan.Ladder(ShellFailureKind.ServiceUnavailable));
        Assert.Equal("Restart service manager", ShellRecoveryPlan.ActionLabel(ShellRecoveryStep.RestartService, ShellFailureSource.ServiceManager));
        Assert.Equal("Restart background service", ShellRecoveryPlan.ActionLabel(ShellRecoveryStep.RestartService, ShellFailureSource.Runner));
    }

    [Fact]
    public void Failure_after_a_recovery_attempt_advances_and_reports_what_was_tried()
    {
        var now = new DateTimeOffset(2026, 11, 28, 1, 13, 5, TimeSpan.Zero);
        var tracker = new ShellRecoveryTracker(() => now);
        const string key = "page:Home";

        var first = tracker.RecordFailure(key);
        Assert.Equal(1, first.Attempt);
        var firstStep = ShellRecoveryPlan.StepFor(ShellFailureKind.ServiceUnavailable, first.Attempt);
        Assert.Equal("", ShellRecoveryPlan.Present(firstStep, ShellFailureSource.Runner, first).AttemptText);

        tracker.BeginAttempt(key, firstStep);
        var second = tracker.RecordFailure(key);
        Assert.Equal(2, second.Attempt);
        var presentation = ShellRecoveryPlan.Present(
            ShellRecoveryPlan.StepFor(ShellFailureKind.ServiceUnavailable, second.Attempt),
            ShellFailureSource.Runner,
            second);

        Assert.Equal("Restart background service", presentation.ActionLabel);
        Assert.Contains(now.ToLocalTime().ToString("HH:mm:ss"), presentation.AttemptText, StringComparison.Ordinal);
        Assert.Contains("checked the background service", presentation.AttemptText, StringComparison.Ordinal);
    }

    [Fact]
    public void Background_failures_without_a_user_attempt_do_not_burn_rungs()
    {
        var tracker = new ShellRecoveryTracker();
        tracker.RecordFailure("page:Tools");
        var again = tracker.RecordFailure("page:Tools");

        Assert.Equal(1, again.Attempt);
    }

    [Fact]
    public void Success_and_expiry_reset_the_ladder()
    {
        var now = DateTimeOffset.UtcNow;
        var tracker = new ShellRecoveryTracker(() => now);
        tracker.RecordFailure("a");
        tracker.BeginAttempt("a", ShellRecoveryStep.StartService);
        tracker.RecordFailure("a");
        tracker.Clear("a");
        Assert.Null(tracker.Find("a"));

        tracker.RecordFailure("b");
        now = now.AddMinutes(11);
        Assert.Null(tracker.Find("b"));
    }

    [Fact]
    public async Task Recovery_page_shows_progress_while_the_rung_runs()
    {
        var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        UnavailablePageViewModel? viewModel = null;
        viewModel = new UnavailablePageViewModel(
            "This page couldn't load",
            "The MyPowerTools background service isn't running.",
            new ShellRecoveryPresentation("Restart background service", "hint", "Tried at 09:13:05: reloaded."),
            async () =>
            {
                viewModel!.ReportProgress("Restarting the background service…");
                await release.Task;
            },
            () => Task.CompletedTask,
            "details");

        Assert.Equal("Restart background service", viewModel.ActionLabel);
        Assert.True(viewModel.HasAttemptText);
        var running = ((AsyncRelayCommand)viewModel.RetryCommand).ExecuteAsync(null);
        Assert.True(viewModel.IsRecovering);
        Assert.False(viewModel.IsIdle);
        Assert.Equal("Restarting the background service…", viewModel.ProgressText);

        release.SetResult();
        await running.WaitAsync(TimeSpan.FromSeconds(5));
        Assert.False(viewModel.IsRecovering);
    }

    [Fact]
    public void Surface_load_failure_keeps_diagnostics_in_details_and_exposes_the_next_rung()
    {
        using var model = new ExternalSdkToolViewModel("file-transfer", "File transfer", "", "dotnet-surface",
            "Overview", null, false, [], null, _ => Task.FromResult(""), () => Task.CompletedTask, () => Task.CompletedTask);
        const string diagnostic = "Method 'CreateSurface' does not have an implementation.";
        model.ReportSurface("failed", diagnostic);
        Assert.True(model.IsSurfaceFailed);
        Assert.Equal("MyPowerTools couldn't load the page for File transfer.", model.SurfaceMessage);
        Assert.True(model.HasSurfaceDetails);
        Assert.Equal(diagnostic, model.SurfaceDetails);
        Assert.Equal("Reload tool", model.RecoveryActionLabel);

        var tracker = new ShellRecoveryTracker();
        tracker.BeginAttempt("tool:file-transfer:overview", ShellRecoveryStep.Reload);
        var entry = tracker.RecordFailure("tool:file-transfer:overview");
        var next = ShellRecoveryPlan.StepFor(ShellFailureKind.SurfaceUnavailable, entry.Attempt);
        model.ApplyRecoveryPresentation(ShellRecoveryPlan.Present(next, ShellFailureSource.Runner, entry));
        Assert.Equal("Restart background service", model.RecoveryActionLabel);
        Assert.Contains("reloaded", model.RecoveryAttemptText);
        model.BeginRecovery();
        model.ReportRecoveryProgress("Restarting the background service…");
        Assert.False(model.IsRecoveryIdle);
        Assert.Equal("Restarting the background service…", model.RecoveryProgressText);
        model.EndRecovery();
        model.ReportSurface("ready");
        Assert.True(model.IsRecoveryIdle);
        Assert.False(model.HasSurfaceDetails);
    }

    [Fact]
    public void Surface_view_places_diagnostics_only_in_a_collapsed_expander()
    {
        var view = System.Xml.Linq.XDocument.Load(Path.Combine(Root, "src", "MyPowerTools.Shell.Avalonia",
            "Views", "ExternalSdkToolView.axaml"));
        var details = Assert.Single(view.Descendants().Where(e => (string?)e.Attribute("Text") == "{Binding SurfaceDetails}"));
        var expander = Assert.Single(details.Ancestors().Where(e => e.Name.LocalName == "Expander"));
        Assert.False((bool?)expander.Attribute("IsExpanded") ?? false);
        Assert.Contains(view.Descendants(), e => (string?)e.Attribute("Text") == "{Binding RecoveryAttemptText}");
        Assert.Contains(view.Descendants(), e => (string?)e.Attribute("Text") == "{Binding RecoveryProgressText}");
        Assert.Contains(view.Descendants(), e => (string?)e.Attribute("Content") == "{Binding RecoveryActionLabel}"
            && (string?)e.Attribute("Command") == "{Binding RefreshCommand}" && (string?)e.Attribute("IsEnabled") == "{Binding IsRecoveryIdle}");
    }

    [Fact]
    public void Shell_views_have_no_literal_retry_buttons_or_unreachable_failure_states()
    {
        var views = Directory.GetFiles(Path.Combine(Root, "src", "MyPowerTools.Shell.Avalonia", "Views"), "*.axaml");
        Assert.NotEmpty(views);
        foreach (var view in views)
        {
            var text = File.ReadAllText(view);
            Assert.False(
                text.Contains("Content=\"Try again\"", StringComparison.Ordinal),
                $"{Path.GetFileName(view)} has a literal Try again button; bind the label to the recovery plan.");
            Assert.False(
                text.Contains("IsVisible=\"{Binding IsFailed}\"", StringComparison.Ordinal),
                $"{Path.GetFileName(view)} renders its own failure state; failures must go through the recovery page.");
        }
    }

    private static string FindRepositoryRoot()
    {
        var directory = new DirectoryInfo(AppContext.BaseDirectory);
        while (directory is not null)
        {
            if (File.Exists(Path.Combine(directory.FullName, "MyPowerTools.slnx")))
            {
                return directory.FullName;
            }

            directory = directory.Parent;
        }

        throw new DirectoryNotFoundException("MyPowerTools repository root was not found.");
    }
}
