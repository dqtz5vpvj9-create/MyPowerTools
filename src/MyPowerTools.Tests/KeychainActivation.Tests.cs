using MyPowerTools.Abstractions;
using MyPowerTools.ModuleHost.InProcDotNet;
using MyPowerTools.Packaging;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Platform.Mac;
using MptHostRuntime = MyPowerTools.Runtime.MptHostRuntime;
using RuntimePaths = MyPowerTools.Runtime.RuntimePaths;
using MyPowerTools.Shell.Avalonia.ViewModels;
using HostProto = MyPowerTools.Protocol.HostControl.V1;

namespace MyPowerTools.Tests;

public sealed class KeychainActivationTests
{
    [Theory]
    [InlineData(-25308)]
    [InlineData(-25315)]
    [InlineData(-25293)]
    [InlineData(-128)]
    public void Protected_items_are_never_missing(int status)
    {
        Assert.Throws<SecretInteractionRequiredException>(() => MacKeychainSecretStore.ThrowIfFailed(status, "read"));
        Assert.Throws<InvalidOperationException>(() => MacKeychainSecretStore.ThrowIfFailed(-50, "read"));
    }

    [Fact]
    public async Task User_activation_is_scoped_to_the_module_and_expires_in_inherited_tasks()
    {
        var store = new MacKeychainSecretStore();
        using var cancel = new CancellationTokenSource();
        var resume = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        Assert.False(store.AllowsInteraction("probe"));
        Task<bool> inherited;
        using (store.BeginUserActivation("probe", default))
        {
            Assert.True(store.AllowsInteraction("probe"));
            Assert.False(store.AllowsInteraction("other"));
            inherited = Task.Run(async () => { await resume.Task; return store.AllowsInteraction("probe"); });
        }
        resume.SetResult();
        Assert.False(await inherited);
        using var activation = store.BeginUserActivation("probe", cancel.Token);
        cancel.Cancel();
        Assert.False(store.AllowsInteraction("probe"));
    }

    [Fact]
    public void Only_blocked_components_offer_explicit_retry()
    {
        var response = new HostProto.ListModulesResponse();
        response.Modules.Add(new HostProto.ModuleSummary { ModuleId = "probe", Enabled = true, State = "authorization-required" });
        response.Modules.Add(new HostProto.ModuleSummary { ModuleId = "normal", Enabled = true, State = "running" });
        response.Modules.Add(new HostProto.ModuleSummary { ModuleId = "off", Enabled = false, State = "authorization-required" });
        var actions = new List<(string, bool)>();
        var page = ShellPageViewModelFactory.FromModules(response, setModuleEnabled: (id, on) =>
        {
            actions.Add((id, on));
            return Task.CompletedTask;
        });
        var item = Assert.Single(page.Modules.Where(m => m.CanAuthorize));
        item.AuthorizeCommand!.Execute(null);
        Assert.Equal([("probe", true)], actions);
    }

    [Fact]
    public async Task Startup_refusal_does_not_loop_or_open_the_circuit_and_retry_can_recover()
    {
        var root = Directory.CreateTempSubdirectory("mpt-keychain-test-");
        try
        {
            var module = root.CreateSubdirectory("modules").CreateSubdirectory("probe");
            var manifest = new
            {
                schemaVersion = "1.0", id = "probe", packageId = "probe", displayName = "Probe", version = "1.0.0", moduleSdk = "1.0",
                entrypoints = new[] { new { kind = "inproc-dotnet", priority = 100, platforms = new[] { PlatformId.Current().Rid },
                    assembly = "MyPowerTools.Tests.dll", type = typeof(Probe).FullName } },
                development = new { allowAlreadyLoadedFallback = true },
                runtimePolicy = new { preferred = "inproc", allowInProc = true }
            };
            File.WriteAllText(Path.Combine(module.FullName, "module.json"), System.Text.Json.JsonSerializer.Serialize(manifest));
            var store = new MacKeychainSecretStore();
            var counts = new List<bool>();
            await using var host = new InProcDotNetModuleHost();
            await using var runtime = new MptHostRuntime(new PackageReader(), PlatformId.Current(),
                RuntimePaths.Create(Path.Combine(root.FullName, "data")), [host],
                new Dictionary<string, object> { ["secret.store"] = store, ["probe"] = counts });
            runtime.Load(module.Parent!.FullName);
            for (var i = 0; i < 5; i++) await runtime.RefreshDynamicCommandsAsync(default);
            Assert.Equal([false], counts);
            Assert.Equal("authorization-required", runtime.GetModuleDetail("probe").State);
            runtime.StartModuleEventPump();
            var pump = Assert.Single(runtime.HostEventsSince(0).Where(e => e.Type == "module.eventPump.started"));
            Assert.Equal(0, pump.Payload["moduleCount"]!.GetValue<int>());
            var result = await runtime.SetModuleEnabledAsync("probe", true);
            Assert.Equal([false, true], counts);
            Assert.Equal("running", result.State);
        }
        finally { root.Delete(true); }
    }

    public sealed class Probe : IMptModule
    {
        public string Id => "probe";
        public string PackageId => Id;
        public Version Version => new(1, 0);
        public ValueTask<InitializeResult> InitializeAsync(ModuleContext context, CancellationToken token)
        {
            bool allowed = context.GetCapability<MacKeychainSecretStore>("secret.store").AllowsInteraction(Id);
            context.GetCapability<List<bool>>("probe").Add(allowed);
            if (!allowed) throw new SecretInteractionRequiredException();
            return ValueTask.FromResult(new InitializeResult(true, context.ProtocolVersion, ["status"]));
        }
        public ValueTask<ModuleStatusSnapshot> GetStatusAsync(CancellationToken token) =>
            ValueTask.FromResult(new ModuleStatusSnapshot(Id, "running", "OK", DateTimeOffset.UtcNow, [], 0));
        public ValueTask<IReadOnlyList<MptCommandDescriptor>> ListCommandsAsync(CancellationToken token) =>
            ValueTask.FromResult<IReadOnlyList<MptCommandDescriptor>>([]);
        public ValueTask<CommandExecutionResult> ExecuteCommandAsync(CommandRequest request, CancellationToken token) => throw new NotSupportedException();
        public async IAsyncEnumerable<MptModuleEvent> SubscribeEventsAsync(EventCursor cursor,
            [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken token) { await Task.CompletedTask; yield break; }
        public ValueTask<SettingsSchemaDocument> GetSettingsSchemaAsync(CancellationToken token) => throw new NotSupportedException();
        public ValueTask<SettingsSnapshotDocument> GetSettingsAsync(CancellationToken token) => throw new NotSupportedException();
        public ValueTask<SettingsValidationResult> ValidateSettingsAsync(SettingsPatch patch, CancellationToken token) => throw new NotSupportedException();
        public ValueTask<IReadOnlyList<UiSurfaceDescriptor>> ListSurfacesAsync(CancellationToken token) => throw new NotSupportedException();
        public ValueTask DisposeAsync(CancellationToken token) => ValueTask.CompletedTask;
    }
}
