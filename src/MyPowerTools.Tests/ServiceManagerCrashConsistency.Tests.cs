using System.Buffers.Binary;
using System.IO.Pipes;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Server.Kestrel.Core;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;
using MyPowerTools.Abstractions;
using MyPowerTools.Ipc;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.ServiceManager.Client;
using MyPowerTools.ServiceManager.Server;
using MyPowerTools.Shell.Avalonia;
using ScreenEase.MyPowerTools;

namespace MyPowerTools.Tests;

public sealed class ServiceManagerCrashConsistencyTests
{
    [Fact]
    public void CatalogSyncFromPayload_MaterializesShippedUnitsAtomicallyAndPreservesCustomUnits()
    {
        var tempRoot = Path.Combine(Path.GetTempPath(), $"mpt-sm-sync-{Guid.NewGuid():N}");
        var installRoot = Path.Combine(tempRoot, "install");
        var dataRoot = Path.Combine(tempRoot, "data");
        var deployRoot = Path.Combine(dataRoot, "ServiceManager");
        var payloadRoot = Path.Combine(installRoot, "service-units");
        var unitsRoot = Path.Combine(deployRoot, "units");
        try
        {
            var shippedDir = Path.Combine(payloadRoot, "screenease.service");
            var shippedBin = Path.Combine(shippedDir, "bin");
            Directory.CreateDirectory(shippedBin);
            var fakeExe = Path.Combine(shippedBin, "ScreenEase.Service.exe");
            File.WriteAllText(fakeExe, "stub");
            File.WriteAllText(Path.Combine(shippedDir, "unit-manifest.json"), """
            {
              "id": "screenease.service",
              "toolId": "screenease",
              "displayName": "ScreenEase Service",
              "exec": "ScreenEase.Service.exe",
              "arguments": [
                "--pipe",
                "screenease.core",
                "--heartbeat-file",
                "%LOCALAPPDATA%/MyPowerTools/state/screenease.heartbeat"
              ],
              "workingDirectory": "",
              "environment": {
                "ScreenEase__Transport": "pipe"
              },
              "autostart": true,
              "restartPolicy": { "maxRestarts": 5, "backoffMs": 2000 },
              "readiness": { "kind": "pipe", "address": "screenease.core", "timeoutMs": 8000 },
              "stopTimeoutMs": 5000,
              "dataRoots": [
                "%LOCALAPPDATA%/MyPowerTools/state/tools/screenease"
              ],
              "dependsOn": [],
              "instanceToken": "screenease-service-v1"
            }
            """);

            // Pre-existing custom unit must survive payload sync untouched.
            Directory.CreateDirectory(unitsRoot);
            var customPath = Path.Combine(unitsRoot, "mpt-runner.service.json");
            File.WriteAllText(customPath, """
            {
              "id": "mpt-runner.service",
              "toolId": "mpt-core",
              "displayName": "Runner",
              "exec": "MyPowerTools.Runner.exe",
              "autostart": false
            }
            """);

            var catalog = new ServiceUnitCatalog(deployRoot, payloadRoot, dataRoot, installRoot);
            var loadedCount = catalog.Reload();

            Assert.Equal(2, loadedCount);
            Assert.True(File.Exists(customPath));
            var deployedScreenEase = Path.Combine(unitsRoot, "screenease.service.json");
            Assert.True(File.Exists(deployedScreenEase));

            var manifest = catalog.TryGet("screenease.service");
            Assert.NotNull(manifest);
            Assert.Equal(Path.GetFullPath(fakeExe), manifest.Exec, ignoreCase: OperatingSystem.IsWindows());
            Assert.Equal(Path.GetFullPath(shippedBin), manifest.WorkingDirectory, ignoreCase: OperatingSystem.IsWindows());
            Assert.Equal(Path.GetFullPath(dataRoot), manifest.Environment!["MPT_DATA_ROOT"], ignoreCase: OperatingSystem.IsWindows());
            Assert.Equal(Path.GetFullPath(installRoot), manifest.Environment["MPT_INSTALL_ROOT"], ignoreCase: OperatingSystem.IsWindows());
            Assert.Contains(Path.Combine(Path.GetFullPath(dataRoot), "state", "screenease.service.heartbeat"), manifest.Arguments);
        }
        finally
        {
            if (Directory.Exists(tempRoot))
            {
                try { Directory.Delete(tempRoot, recursive: true); } catch { }
            }
        }
    }

    [Fact]
    public async Task EngineGetSnapshotAsync_ReloadsCatalogOnUnknownUnitId()
    {
        var tempRoot = Path.Combine(Path.GetTempPath(), $"mpt-sm-reload-{Guid.NewGuid():N}");
        var installRoot = Path.Combine(tempRoot, "install");
        var dataRoot = Path.Combine(tempRoot, "data");
        var deployRoot = Path.Combine(dataRoot, "ServiceManager");
        var payloadRoot = Path.Combine(installRoot, "service-units");
        var stateRoot = Path.Combine(dataRoot, "state");
        Directory.CreateDirectory(stateRoot);
        try
        {
            var catalog = new ServiceUnitCatalog(deployRoot, payloadRoot, dataRoot, installRoot);
            await using var engine = new ServiceManagerEngine(catalog, new UnitEventBus(), new UnitStateStore(stateRoot));
            Assert.True(engine.IsEmpty);

            // Drop a newly installed unit after engine creation without calling Reload manually.
            var unitDir = Path.Combine(payloadRoot, "demo.service");
            var binDir = Path.Combine(unitDir, "bin");
            Directory.CreateDirectory(binDir);
            File.WriteAllText(Path.Combine(binDir, "Demo.Service.exe"), "stub");
            File.WriteAllText(Path.Combine(unitDir, "unit-manifest.json"), """
            {
              "id": "demo.service",
              "toolId": "demo",
              "displayName": "Demo Service",
              "exec": "Demo.Service.exe",
              "autostart": false
            }
            """);

            var snapshot = await engine.GetSnapshotAsync("demo.service", "demo");
            Assert.Equal("demo.service", snapshot.Id);
            Assert.Equal("demo", snapshot.ToolId);
        }
        finally
        {
            if (Directory.Exists(tempRoot))
            {
                try { Directory.Delete(tempRoot, recursive: true); } catch { }
            }
        }
    }

    [Fact]
    public async Task ServiceManagerAdminClient_AutoResurrectsAndSingleFlightsConcurrentCallers()
    {
        if (!OperatingSystem.IsWindows())
        {
            return;
        }

        var tempRoot = Path.Combine(Path.GetTempPath(), $"mpt-sm-resurrect-{Guid.NewGuid():N}");
        var deployRoot = Path.Combine(tempRoot, "ServiceManager");
        var unitsRoot = Path.Combine(deployRoot, "units");
        var stateRoot = Path.Combine(tempRoot, "state");
        Directory.CreateDirectory(unitsRoot);
        Directory.CreateDirectory(stateRoot);
        File.WriteAllText(Path.Combine(unitsRoot, "screenease.service.json"), """
        {
          "id": "screenease.service",
          "toolId": "screenease",
          "displayName": "ScreenEase Service",
          "exec": "ScreenEase.Service.exe",
          "autostart": false
        }
        """);

        var pipeName = $"mpt-sm-crash-test-{Guid.NewGuid():N}";
        var endpoint = IpcChannelFactory.ForNamedPipe(pipeName);
        var token = $"token-{Guid.NewGuid():N}";
        WebApplication? serverApp = null;
        ServiceManagerEngine? engine = null;
        var ensureCalls = 0;

        try
        {
            using var admin = ServiceManagerAdminClient.ForEndpoint(
                endpoint,
                () => token,
                ensureStarted: async ct =>
                {
                    Interlocked.Increment(ref ensureCalls);
                    var catalog = new ServiceUnitCatalog(deployRoot);
                    engine = new ServiceManagerEngine(catalog, new UnitEventBus(), new UnitStateStore(stateRoot));
                    await engine.ReloadAsync(ct);

                    var builder = WebApplication.CreateBuilder();
                    builder.Logging.ClearProviders();
                    builder.WebHost.SuppressStatusMessages(true);
                    builder.Services.AddSingleton(new IpcAuthOptions(ServiceManagerAdminClient.AuthHeaderName, token));
                    builder.Services.AddGrpc(o => o.Interceptors.Add<BearerTokenAuthServerInterceptor>());
                    builder.Services.AddSingleton(engine);
                    if (OperatingSystem.IsWindows())
                    {
                        builder.WebHost.UseNamedPipes(MptNamedPipeTransport.Configure);
                    }
                    builder.WebHost.ConfigureKestrel(o =>
                        o.ListenNamedPipe(pipeName, listen => listen.Protocols = HttpProtocols.Http2));
                    serverApp = builder.Build();
                    serverApp.MapGrpcService<ServiceManagerGrpcService>();
                    await serverApp.StartAsync(ct);
                    return true;
                },
                connectTimeout: TimeSpan.FromMilliseconds(300));

            var scoped = new ScopedServiceUnitClient(admin, "screenease");

            // Fire 4 concurrent RPCs while ServiceManager is NOT running yet.
            var tasks = new[]
            {
                scoped.ListAsync().AsTask(),
                scoped.ListAsync().AsTask(),
                scoped.ListAsync().AsTask(),
                scoped.ListAsync().AsTask()
            };

            var results = await Task.WhenAll(tasks);

            Assert.Equal(1, Volatile.Read(ref ensureCalls));
            foreach (var list in results)
            {
                var unit = Assert.Single(list);
                Assert.Equal("screenease.service", unit.Id);
            }
        }
        finally
        {
            if (serverApp is not null)
            {
                await serverApp.StopAsync();
                await serverApp.DisposeAsync();
            }

            if (engine is not null)
            {
                await engine.DisposeAsync();
            }

            if (Directory.Exists(tempRoot))
            {
                try { Directory.Delete(tempRoot, recursive: true); } catch { }
            }
        }
    }

    [Fact]
    public void ShellServiceManagerBootstrapper_CreateStartInfo_PassesInstallRootWithoutLegacyServiceUnits()
    {
        var startInfo = ShellServiceManagerBootstrapper.CreateStartInfo(
            @"C:\Apps\MyPowerTools\ServiceManager\MyPowerTools.ServiceManager.exe",
            @"C:\Apps\MyPowerTools");

        Assert.Contains("--data-root", startInfo.ArgumentList);
        Assert.Contains("--install-root", startInfo.ArgumentList);
        Assert.Contains(@"C:\Apps\MyPowerTools", startInfo.ArgumentList);
        Assert.DoesNotContain("--deploy-root", startInfo.ArgumentList);
        Assert.True(startInfo.CreateNoWindow);
        Assert.False(startInfo.UseShellExecute);
    }

    [Fact]
    public async Task ScreenEaseProxy_RecoversFromDeadPipeByRestartingUnitAndReconnecting()
    {
        if (!OperatingSystem.IsWindows())
        {
            return;
        }

        var pipeName = $"screenease-crash-test-{Guid.NewGuid():N}";
        using var serverCts = new CancellationTokenSource(TimeSpan.FromSeconds(15));
        Task? serverTask = null;
        var restartCalls = 0;

        var fakeUnits = new StaleActiveServiceUnitClient(
            unitId: "screenease.service",
            toolId: "screenease",
            pipeName: pipeName,
            onRestart: () =>
            {
                Interlocked.Increment(ref restartCalls);
                // Start a real NamedPipeServerStream simulating the freshly restarted ScreenEase.Service.
                serverTask = Task.Run(async () =>
                {
                    await using var server = new NamedPipeServerStream(
                        pipeName,
                        PipeDirection.InOut,
                        1,
                        PipeTransmissionMode.Byte,
                        PipeOptions.Asynchronous);
                    await server.WaitForConnectionAsync(serverCts.Token);

                    var header = new byte[4];
                    await ReadExactlyAsync(server, header, serverCts.Token);
                    var reqLen = BinaryPrimitives.ReadInt32LittleEndian(header);
                    var reqBody = new byte[reqLen];
                    await ReadExactlyAsync(server, reqBody, serverCts.Token);

                    var status = new ModuleStatusSnapshot(
                        "screenease",
                        "running",
                        "ScreenEase recovered after crash.",
                        DateTimeOffset.UtcNow,
                        [],
                        0);
                    var reply = JsonSerializer.SerializeToUtf8Bytes(new { ok = true, data = status });
                    BinaryPrimitives.WriteInt32LittleEndian(header, reply.Length);
                    await server.WriteAsync(header, serverCts.Token);
                    await server.WriteAsync(reply, serverCts.Token);
                    await server.FlushAsync(serverCts.Token);
                }, serverCts.Token);
            });

        var module = new ScreenEaseServiceProxyModule();
        var ctx = new ModuleContext(
            "test-host",
            "1.0",
            "screenease",
            "screenease",
            Path.GetTempPath(),
            Path.GetTempPath(),
            Path.GetTempPath(),
            "test",
            ["service.units"],
            new Dictionary<string, object>
            {
                ["service.units"] = new SingleClientFactory(fakeUnits)
            });

        // InitializeAsync calls GetSettingsAsync (best-effort) which will already encounter the dead pipe,
        // or we invoke GetStatusAsync directly after resetting restart counter to test recovery deterministically.
        await module.InitializeAsync(ctx, CancellationToken.None);
        if (serverTask is not null)
        {
            await serverTask;
            serverTask = null;
        }

        // Now simulate a second crash: the previous server exited and no pipe is listening,
        // while ServiceManager still reports stale Active. GetStatusAsync must restart & recover cleanly!
        Interlocked.Exchange(ref restartCalls, 0);
        var statusSnapshot = await module.GetStatusAsync(CancellationToken.None);
        if (serverTask is not null)
        {
            await serverTask;
        }

        Assert.Equal(1, Volatile.Read(ref restartCalls));
        Assert.Equal("running", statusSnapshot.State);
        Assert.Contains("recovered", statusSnapshot.Summary, StringComparison.OrdinalIgnoreCase);
    }

    private static async Task ReadExactlyAsync(Stream stream, byte[] buffer, CancellationToken ct)
    {
        var offset = 0;
        while (offset < buffer.Length)
        {
            var read = await stream.ReadAsync(buffer.AsMemory(offset, buffer.Length - offset), ct);
            if (read == 0) throw new EndOfStreamException();
            offset += read;
        }
    }

    private sealed class SingleClientFactory(IServiceUnitClient client) : IServiceUnitClientFactory
    {
        public IServiceUnitClient ForTool(string toolId) => client;
    }

    private sealed class StaleActiveServiceUnitClient(
        string unitId,
        string toolId,
        string pipeName,
        Action onRestart) : IServiceUnitClient
    {
        public string ToolId => toolId;

        private ServiceUnitSnapshot MakeSnapshot() => new(
            Id: unitId,
            ToolId: toolId,
            DisplayName: "ScreenEase Service",
            State: ServiceUnitState.Active,
            Pid: 12345,
            StartedAt: DateTimeOffset.UtcNow,
            Uptime: TimeSpan.FromSeconds(5),
            Version: "0.2.0",
            Autostart: true,
            RestartPolicy: new ServiceUnitRestartPolicy(5, TimeSpan.FromSeconds(2)),
            RestartCount: 0,
            LastError: null,
            Readiness: new ServiceUnitReadiness("pipe", pipeName, TimeSpan.FromSeconds(5)),
            ExitCode: null,
            EventSeq: 1);

        public ValueTask<IReadOnlyList<ServiceUnitSnapshot>> ListAsync(CancellationToken cancellationToken = default)
            => ValueTask.FromResult<IReadOnlyList<ServiceUnitSnapshot>>([MakeSnapshot()]);

        public ValueTask<ServiceUnitSnapshot> GetSnapshotAsync(string id, CancellationToken cancellationToken = default)
            => ValueTask.FromResult(MakeSnapshot());

        public ValueTask<ServiceUnitSnapshot> StartAsync(string id, CancellationToken cancellationToken = default)
            => ValueTask.FromResult(MakeSnapshot());

        public ValueTask<ServiceUnitSnapshot> StopAsync(string id, CancellationToken cancellationToken = default)
            => ValueTask.FromResult(MakeSnapshot());

        public ValueTask<ServiceUnitSnapshot> RestartAsync(string id, CancellationToken cancellationToken = default)
        {
            onRestart();
            return ValueTask.FromResult(MakeSnapshot());
        }

        public ValueTask ReloadAsync(CancellationToken cancellationToken = default) => ValueTask.CompletedTask;

        public async IAsyncEnumerable<ServiceUnitEvent> SubscribeEventsAsync(
            EventCursor cursor,
            [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken = default)
        {
            await Task.CompletedTask;
            yield break;
        }

        public async IAsyncEnumerable<MptToolLogEntry> TailLogsAsync(
            string id,
            [System.Runtime.CompilerServices.EnumeratorCancellation] CancellationToken cancellationToken = default)
        {
            await Task.CompletedTask;
            yield break;
        }
    }
}
