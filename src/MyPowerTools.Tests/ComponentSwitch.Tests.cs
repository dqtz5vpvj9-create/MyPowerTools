using MyPowerTools.Abstractions;
using MyPowerTools.Packaging;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Runtime;
using MyPowerTools.ServiceManager.Server;
using MyPowerTools.Shell.Avalonia.Services;
using HostProto = MyPowerTools.Protocol.HostControl.V1;

namespace MyPowerTools.Tests;

public sealed class ComponentSwitchTests : IDisposable
{
    private readonly string _root = Directory.CreateTempSubdirectory("mpt-components-").FullName;

    public void Dispose() => Directory.Delete(_root, recursive: true);

    [Theory]
    [InlineData("single", "tool")]
    [InlineData("suite/modules/member", "suite.notifier")]
    public async Task Disabled_unit_cannot_autostart_or_restart(string directory, string owner)
    {
        var ui = Directory.CreateDirectory(Path.Combine(_root, "modules", directory, "ui"));
        File.WriteAllText(Path.Combine(ui.FullName, "tool.json"),
            $$"""{"toolId":"tool","ownerModuleId":"{{owner}}"}""");
        var units = Directory.CreateDirectory(Path.Combine(_root, "units"));
        File.WriteAllText(Path.Combine(units.FullName, "tool.service.json"),
            """{"id":"tool.service","toolId":"tool","displayName":"Test","exec":"never-run","autostart":true}""");
        var state = Path.Combine(_root, "state");
        var switches = new ModuleStateStore(state, []);
        Assert.False(switches.IsEnabled(owner));
        var policy = new ComponentActivationPolicy(Path.Combine(_root, "modules"), state);
        Assert.True(policy.Allows("standalone"));
        Assert.False(policy.Allows("TOOL"));
        await using var engine = new ServiceManagerEngine(new ServiceUnitCatalog(_root),
            new UnitEventBus(), new UnitStateStore(state), policy.Allows);
        await engine.ReconcileAsync();
        Assert.Equal(ServiceUnitState.Inactive, engine.GetSnapshot("tool.service").State);
        Assert.Equal(ServiceUnitState.Inactive, (await engine.StartAsync("tool.service")).State);
        Assert.Equal(ServiceUnitState.Inactive, (await engine.RestartAsync("tool.service")).State);
        switches.SetModuleEnabled(owner, true);
        Assert.True(policy.Allows("tool"));
        switches.SetModuleEnabled(owner, false);
        Assert.False(policy.Allows("tool"));
        Assert.Null(engine.GetSnapshot("tool.service").Pid);
    }

    [Fact]
    public void Switches_update_the_catalog_and_disabled_tools_cannot_open_from_home()
    {
        foreach (var type in new[] { "module.disabled", "module.enabled" })
        {
            var plan = ShellPageRefreshRouter.Route("Home", new HostProto.HostEvent { Type = type });
            Assert.True(plan.ReloadHomeTools);
            Assert.True(plan.ReloadShortcutCatalog);
        }
        Assert.False(ShellToolProductService.IsVisibleInProduct(new HostProto.ToolDescriptor { State = "disabled" }));
        Assert.True(ShellToolProductService.IsVisibleInProduct(new HostProto.ToolDescriptor { State = "stopped" }));
    }
}

public sealed partial class RuntimeAcceptanceTests
{
    [Fact]
    public async Task ComponentSwitch_stops_owned_units_and_only_restores_autostart()
    {
        var root = Directory.CreateTempSubdirectory("mpt-switch-");
        try
        {
            var units = new SwitchUnits();
            await using var runtime = new MptHostRuntime(new PackageReader(), PlatformId.Current(),
                RuntimePaths.Create(root.FullName), capabilityProviders: new Dictionary<string, object> { ["service.units"] = units });
            runtime.Load(Path.Combine(Root, "modules"));
            await runtime.SetModuleEnabledAsync("screenease", false);
            Assert.Equal(["stop:auto", "stop:manual"], units.Actions);
            Assert.DoesNotContain(runtime.ListTools(), t => t.Descriptor.ToolId == "screenease");
            await runtime.SetModuleEnabledAsync("screenease", true);
            Assert.Equal(["stop:auto", "stop:manual", "start:auto"], units.Actions);
        }
        finally { root.Delete(recursive: true); }
    }

    private sealed class SwitchUnits : IServiceUnitClientFactory, IServiceUnitClient
    {
        public string ToolId => "screenease";
        public List<string> Actions { get; } = [];
        private bool _active = true;
        public IServiceUnitClient ForTool(string toolId) { Assert.Equal(ToolId, toolId); return this; }
        private ServiceUnitSnapshot Unit(string id, string tool) => new(id, tool, id,
            _active ? ServiceUnitState.Active : ServiceUnitState.Inactive, _active ? 42 : null,
            null, null, null, id == "auto", new ServiceUnitRestartPolicy(0, TimeSpan.Zero), 0, null, null, null, 0);
        public ValueTask<IReadOnlyList<ServiceUnitSnapshot>> ListAsync(CancellationToken token = default) =>
            ValueTask.FromResult<IReadOnlyList<ServiceUnitSnapshot>>([Unit("auto", ToolId), Unit("manual", ToolId), Unit("foreign", "other")]);
        public ValueTask<ServiceUnitSnapshot> StopAsync(string id, CancellationToken token = default)
        {
            Actions.Add("stop:" + id);
            _active = false;
            return ValueTask.FromResult(Unit(id, ToolId));
        }
        public ValueTask<ServiceUnitSnapshot> StartAsync(string id, CancellationToken token = default)
        {
            Actions.Add("start:" + id);
            _active = true;
            return ValueTask.FromResult(Unit(id, ToolId));
        }
        public ValueTask<ServiceUnitSnapshot> RestartAsync(string id, CancellationToken token = default) => throw new NotSupportedException();
        public ValueTask<ServiceUnitSnapshot> GetSnapshotAsync(string id, CancellationToken token = default) => throw new NotSupportedException();
        public ValueTask ReloadAsync(CancellationToken token = default) => throw new NotSupportedException();
        public IAsyncEnumerable<ServiceUnitEvent> SubscribeEventsAsync(MyPowerTools.Abstractions.EventCursor cursor, CancellationToken token = default) => throw new NotSupportedException();
        public IAsyncEnumerable<MptToolLogEntry> TailLogsAsync(string id, CancellationToken token = default) => throw new NotSupportedException();
    }
}
