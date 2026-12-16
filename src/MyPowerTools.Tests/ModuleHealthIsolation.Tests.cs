using MyPowerTools.Abstractions;
using System.Text.Json.Nodes;
using MyPowerTools.Packaging;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Runtime;
using ModuleContext = MyPowerTools.Abstractions.ModuleContext;
using ModuleStatusSnapshot = MyPowerTools.Abstractions.ModuleStatusSnapshot;
using SettingsSchemaDocument = MyPowerTools.Abstractions.SettingsSchemaDocument;
using SettingsValidationResult = MyPowerTools.Abstractions.SettingsValidationResult;
using SettingsPatch = MyPowerTools.Abstractions.SettingsPatch;
using SettingsSnapshotDocument = MyPowerTools.Abstractions.SettingsSnapshotDocument;
using MptCommandDescriptor = MyPowerTools.Abstractions.MptCommandDescriptor;
using CommandRequest = MyPowerTools.Abstractions.CommandRequest;
using CommandExecutionResult = MyPowerTools.Abstractions.CommandExecutionResult;

namespace MyPowerTools.Tests;

public sealed class ModuleHealthIsolationTests
{
    [Theory]
    [InlineData("complete")]
    [InlineData("disable")]
    [InlineData("reload")]
    [InlineData("quit")]
    public async Task Startup_can_serve_other_commands_while_one_module_waits_for_user_consent(string action)
    {
        var root = Path.Combine(Path.GetTempPath(), "mpt-slow-start-" + Guid.NewGuid().ToString("N"));
        var transport = new SlowDiscovery();
        try
        {
            await using var runtime = new MptHostRuntime(new PackageReader(), PlatformId.Current(),
                RuntimePaths.Create(root), [transport]);
            var modules = Path.Combine(FindRoot(), "modules");
            runtime.Load(modules);
            await runtime.WarmStartupCommandsAsync(TimeSpan.FromMilliseconds(50)).WaitAsync(TimeSpan.FromSeconds(5));

            var id = Assert.IsType<string>(transport.Blocked);
            var original = runtime.ListCommands("");
            var slowId = id + ".startup-test";
            Assert.DoesNotContain(original, c => c.Id == slowId);
            Assert.Contains(original, c => c.Id.EndsWith(".startup-test", StringComparison.Ordinal));
            Assert.NotEmpty(runtime.GetDashboardSnapshot().Cards);
            Assert.False(runtime.StartupCommandCompletion.IsCompleted);

            if (action == "disable")
            {
                await runtime.SetModuleEnabledAsync(id, false);
                await runtime.GetSettingsSchemaAsync(id, CancellationToken.None);
                var saved = await runtime.UpdateSettingsWithApplyAsync(new SettingsPatch(
                    id, runtime.GetSettings(id).Revision, new JsonObject { ["example"] = true }), CancellationToken.None);
                Assert.True(saved.Snapshot.Values["example"]!.GetValue<bool>());
                Assert.Equal(0, transport.SettingsCalls);
            }
            if (action == "reload") runtime.Load(modules);
            if (action == "quit")
            {
                await runtime.DisposeAsync().AsTask().WaitAsync(TimeSpan.FromSeconds(2));
                Assert.True(runtime.StartupCommandCompletion.IsCompleted);
                return;
            }

            transport.Allow.TrySetResult();
            await runtime.StartupCommandCompletion.WaitAsync(TimeSpan.FromSeconds(2));
            Assert.Equal(action == "complete", runtime.ListCommands("").Any(c => c.Id == slowId));
            Assert.DoesNotContain(original, c => c.Id == slowId);
            Assert.Equal(1, transport.BlockedCalls);
            Assert.Equal(action == "complete" ? 1 : 0, transport.LateLists);
            if (action == "disable")
                Assert.DoesNotContain(runtime.ListModules(false), m => m.Module.Manifest.Id == id);
        }
        finally
        {
            transport.Allow.TrySetResult();
            if (Directory.Exists(root)) Directory.Delete(root, true);
        }
    }

    private sealed class SlowDiscovery : IModuleTransportRuntime
    {
        public string Kind => "inproc-dotnet";
        public TaskCompletionSource Allow { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public string? Blocked { get; private set; }
        public int BlockedCalls { get; private set; }
        public int LateLists { get; private set; }
        public int SettingsCalls { get; private set; }

        public async ValueTask<ModuleStatusSnapshot?> GetStatusAsync(RuntimeModuleRecord module,
            ModuleContext context, CancellationToken cancellationToken)
        {
            var id = module.Module.Manifest.Id;
            Blocked ??= id;
            if (id == Blocked)
            {
                BlockedCalls++;
                await Allow.Task.WaitAsync(cancellationToken);
            }
            return new ModuleStatusSnapshot(id, "running", "ready", DateTimeOffset.UtcNow, [], 1);
        }

        public ValueTask<IReadOnlyList<MptCommandDescriptor>> ListCommandsAsync(RuntimeModuleRecord module,
            ModuleContext context, CancellationToken cancellationToken)
        {
            var id = module.Module.Manifest.Id;
            if (id == Blocked) LateLists++;
            return ValueTask.FromResult<IReadOnlyList<MptCommandDescriptor>>(
                [new(id + ".startup-test", id, "test", "test", "action")]);
        }

        public ValueTask<SettingsSchemaDocument> GetSettingsSchemaAsync(RuntimeModuleRecord module,
            ModuleContext context, CancellationToken token)
        {
            SettingsCalls++;
            return ValueTask.FromResult(new SettingsSchemaDocument(module.Module.Manifest.Id, "{}"));
        }

        public ValueTask<SettingsValidationResult> ValidateSettingsAsync(RuntimeModuleRecord module,
            ModuleContext context, SettingsPatch patch, CancellationToken token)
        {
            SettingsCalls++;
            return ValueTask.FromResult(new SettingsValidationResult(true, []));
        }

        public ValueTask<CommandExecutionResult> ExecuteCommandAsync(RuntimeModuleRecord module, ModuleContext context,
            CommandRequest request, CancellationToken cancellationToken) => throw new InvalidOperationException();
    }

    [Theory]
    [InlineData(false, false)]
    [InlineData(true, false)]
    [InlineData(false, true)]
    [InlineData(true, true)]
    public async Task Module_internal_cancellation_preserves_dashboard_and_catalog(bool refreshCommands, bool cancelSettings)
    {
        var root = Path.Combine(Path.GetTempPath(), "mpt-health-isolation-" + Guid.NewGuid().ToString("N"));
        try
        {
            var transport = new CancelledStatusRuntime();
            await using var runtime = new MptHostRuntime(new PackageReader(), PlatformId.Current(), RuntimePaths.Create(root), [transport]);
            runtime.Load(Path.Combine(FindRoot(), "modules"));
            if (cancelSettings)
            {
                var settings = runtime.GetSettings("screenease");
                runtime.UpdateSettings(new SettingsPatch("screenease", settings.Revision, new JsonObject { ["enabled"] = true }));
                transport.CancelSettings = true;
            }
            if (refreshCommands) await runtime.RefreshDynamicCommandsAsync(CancellationToken.None);
            else await runtime.RefreshHealthAsync(CancellationToken.None);
            if (cancelSettings) Assert.True(transport.ApplyCount > 0);
            var dashboard = runtime.GetDashboardSnapshot();
            Assert.NotEmpty(dashboard.Cards);
            Assert.Contains(dashboard.Cards, card => card.State == "degraded" && card.Summary.Contains("module budget cancelled"));
        }
        finally { if (Directory.Exists(root)) Directory.Delete(root, true); }
    }

    [Fact]
    public async Task Caller_cancellation_still_stops_health_refresh()
    {
        var root = Path.Combine(Path.GetTempPath(), "mpt-health-cancel-" + Guid.NewGuid().ToString("N"));
        try
        {
            await using var runtime = new MptHostRuntime(new PackageReader(), PlatformId.Current(), RuntimePaths.Create(root), [new CancelledStatusRuntime()]);
            runtime.Load(Path.Combine(FindRoot(), "modules"));
            using var cancellation = new CancellationTokenSource();
            cancellation.Cancel();
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => runtime.RefreshHealthAsync(cancellation.Token));
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => runtime.RefreshDynamicCommandsAsync(cancellation.Token));
        }
        finally { if (Directory.Exists(root)) Directory.Delete(root, true); }
    }

    private static string FindRoot()
    {
        for (var directory = new DirectoryInfo(AppContext.BaseDirectory); directory is not null; directory = directory.Parent)
            if (File.Exists(Path.Combine(directory.FullName, "MyPowerTools.slnx"))) return directory.FullName;
        throw new DirectoryNotFoundException("Repository root missing.");
    }

    private sealed class CancelledStatusRuntime : IModuleTransportRuntime
    {
        public string Kind => "inproc-dotnet";
        public bool CancelSettings { get; set; }
        public int ApplyCount { get; private set; }
        public ValueTask<SettingsSnapshotDocument> ApplySettingsAsync(RuntimeModuleRecord module, ModuleContext context, SettingsSnapshotDocument snapshot, CancellationToken cancellationToken)
        {
            ApplyCount++;
            return CancelSettings
                ? ValueTask.FromException<SettingsSnapshotDocument>(new OperationCanceledException("settings budget cancelled", new CancellationToken(true)))
                : ValueTask.FromResult(snapshot);
        }
        public ValueTask<ModuleStatusSnapshot?> GetStatusAsync(RuntimeModuleRecord module, ModuleContext context, CancellationToken cancellationToken)
            => ValueTask.FromException<ModuleStatusSnapshot?>(new OperationCanceledException("module budget cancelled", new CancellationToken(true)));
        public ValueTask<SettingsSchemaDocument> GetSettingsSchemaAsync(RuntimeModuleRecord module, ModuleContext context, CancellationToken cancellationToken)
            => ValueTask.FromResult(new SettingsSchemaDocument(module.Module.Manifest.Id, "{}"));
        public ValueTask<IReadOnlyList<MptCommandDescriptor>> ListCommandsAsync(RuntimeModuleRecord module, ModuleContext context, CancellationToken cancellationToken)
            => ValueTask.FromResult<IReadOnlyList<MptCommandDescriptor>>([]);
        public ValueTask<CommandExecutionResult> ExecuteCommandAsync(RuntimeModuleRecord module, ModuleContext context, CommandRequest request, CancellationToken cancellationToken)
            => throw new InvalidOperationException("Health tests must never execute a command.");
    }
}
