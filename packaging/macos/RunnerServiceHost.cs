using Microsoft.AspNetCore.Server.Kestrel.Core;
using MyPowerTools.Ipc;
using MyPowerTools.ServiceManager.Client;
using MyPowerTools.ServiceManager.Server;

namespace MyPowerTools.Runner;

// Share the process and GC with Runner. Keep the two gRPC listeners separate:
// each has its own socket, authentication interceptor, token and service map.
internal sealed class RunnerServiceHost : IAsyncDisposable
{
    private readonly FileStream _owner;
    private readonly WebApplication _app;
    private readonly ServiceManagerEngine _engine;
    private Task _reconcile = Task.CompletedTask;

    private RunnerServiceHost(FileStream owner, WebApplication app, ServiceManagerEngine engine)
    {
        _owner = owner;
        _app = app;
        _engine = engine;
    }

    public static async Task<RunnerServiceHost> CreateAsync(
        string root, string dataRoot, string modulesRoot, string? runnerAddress)
    {
        // An isolated Runner must never unlink or take over the user's endpoint.
        if (!string.IsNullOrWhiteSpace(runnerAddress) &&
            string.IsNullOrWhiteSpace(Environment.GetEnvironmentVariable(ServiceManagerAdminClient.EndpointEnvironmentVariable)))
            Environment.SetEnvironmentVariable(ServiceManagerAdminClient.EndpointEnvironmentVariable, runnerAddress + ".svc");
        var address = Path.GetFullPath(ServiceManagerProcessLauncher.ResolveEndpoint().Address);
        if (!string.IsNullOrWhiteSpace(runnerAddress) && address == Path.GetFullPath(runnerAddress))
            throw new InvalidOperationException("Runner and service endpoints must be different.");

        Directory.CreateDirectory(Path.GetDirectoryName(address)!);
        // Same exclusive lock as the standalone manager, acquired before touching a stale socket.
        var owner = new FileStream(address + ".owner", FileMode.OpenOrCreate, FileAccess.ReadWrite, FileShare.None);
        WebApplication? app = null;
        ServiceManagerEngine? engine = null;
        try
        {
            var state = Path.Combine(dataRoot, "state");
            Directory.CreateDirectory(state);
            var catalog = new ServiceUnitCatalog(Path.Combine(root, "ServiceUnits"),
                Path.Combine(root, "service-units"), dataRoot, root);
            var activation = new ComponentActivationPolicy(modulesRoot, state);
            engine = new ServiceManagerEngine(catalog, new UnitEventBus(), new UnitStateStore(state), activation.Allows);
            var token = ServiceManagerAdminClient.SharedTokenStore.GetOrCreateToken(dataRoot);
            var builder = WebApplication.CreateSlimBuilder(new[] { "hostBuilder:reloadConfigOnChange=false" });
            builder.Logging.ClearProviders();
            builder.WebHost.SuppressStatusMessages(true);
            builder.Services.Configure<HostOptions>(options => options.ShutdownTimeout = TimeSpan.FromSeconds(3));
            builder.Services.AddSingleton(new IpcAuthOptions(ServiceManagerAdminClient.AuthHeaderName, token));
            builder.Services.AddGrpc(options => options.Interceptors.Add<BearerTokenAuthServerInterceptor>());
            // No process lifetime on the admin Shutdown RPC. Runner owns termination.
            builder.Services.AddSingleton(new ServiceManagerGrpcService(engine));
            builder.WebHost.ConfigureKestrel(options =>
                options.ListenUnixSocket(address, listen => listen.Protocols = HttpProtocols.Http2));
            app = builder.Build();
            app.MapGrpcService<ServiceManagerGrpcService>();
            if (File.Exists(address)) File.Delete(address);
            return new RunnerServiceHost(owner, app, engine);
        }
        catch
        {
            try
            {
                if (app != null) await app.DisposeAsync();
                if (engine != null) await engine.DisposeAsync();
            }
            finally { owner.Dispose(); }
            throw;
        }
    }

    public async Task StartAsync()
    {
        await _app.StartAsync();
        _reconcile = ReconcileAsync();
    }

    private async Task ReconcileAsync()
    {
        try { await _engine.ReconcileAsync(_app.Lifetime.ApplicationStopping); }
        catch (OperationCanceledException) when (_app.Lifetime.ApplicationStopping.IsCancellationRequested) { }
        catch (Exception error) { Console.Error.WriteLine($"Service reconciliation failed: {error.Message}"); }
    }

    public async ValueTask DisposeAsync()
    {
        try
        {
            await _app.StopAsync();
            await _reconcile;
        }
        finally
        {
            try
            {
                await _app.DisposeAsync();
                await _engine.DisposeAsync();
            }
            finally { _owner.Dispose(); }
        }
    }
}
