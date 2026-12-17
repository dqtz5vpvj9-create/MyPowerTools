using System.Diagnostics;
using System.Text.Json.Nodes;
using Microsoft.AspNetCore.Server.Kestrel.Core;
using MyPowerTools.HostControl;
using MyPowerTools.Ipc;
using MyPowerTools.ModuleHost.GrpcIpc;
using MyPowerTools.ModuleHost.InProcDotNet;
using MyPowerTools.ModuleHost.StdioCompat;
using MyPowerTools.Packaging;
using MyPowerTools.Platform;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Platform.Mac;
using MyPowerTools.Protocol;
using MyPowerTools.Runner;
using MyPowerTools.Runtime;
using MyPowerTools.ServiceManager.Client;

#if MPT_NATIVE_RUNNER
AppContext.SetSwitch("MyPowerTools.MacExtremeMemory", true);
AppContext.SetData("MyPowerTools.OwnerPipeExecutable", "MPTAndroidTools.Runtime");
#endif
var host = RunHostAsync(args);
if (MacRunnerTray.Enabled && !args.Contains("--once", StringComparer.OrdinalIgnoreCase) &&
    !args.Contains("--no-tray", StringComparer.OrdinalIgnoreCase))
{
    MacRunnerTray.RunUntilExit(host);
}
return await host;

static async Task<int> RunHostAsync(string[] args)
{
    var root = FindRepositoryRoot(AppContext.BaseDirectory);
    DotNetRuntimeEnvironment.ConfigureCurrentProcess(root);
    PrependAndroidPlatformToolsToPath(root);
    var modulesRoot = GetOption(args, "--modules") ?? Path.Combine(root, "modules");
    var once = args.Contains("--once", StringComparer.OrdinalIgnoreCase);
    var platform = PlatformId.Current();
    var initialEnabledModules = ResolveInitialEnabledModules(args, platform);
    var dataRoot = GetOption(args, "--data-root");
    if (string.IsNullOrWhiteSpace(dataRoot))
    {
        var envDataRoot = Environment.GetEnvironmentVariable(HostControlAuthTokenStore.DataRootEnvironmentVariable);
        dataRoot = string.IsNullOrWhiteSpace(envDataRoot)
            ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "MyPowerTools")
            : envDataRoot;
    }

    var runtimePaths = RuntimePaths.Create(dataRoot);
    var platformPack = PlatformPackFactory.Create(runtimePaths.Root);
    using var daemonConsole = DaemonProcessConsole.Initialize("runner", runtimePaths.Logs, args);
    // ServiceManager token discovery must follow the Runner's selected data root.
    // Isolated installs pass --data-root without mutating the parent environment, so
    // bind the process-local SDK setting before capability providers create clients.
    Environment.SetEnvironmentVariable(ServiceManagerAdminClient.DataRootEnvironmentVariable, runtimePaths.Root);
    var developmentToolRoots = ToolDiscoveryConfiguration.Resolve(root, dataRoot, GetOptions(args, "--tool-dir"));
    // Default drop folder for custom tools and quick web panels ({ "title", "url" } files).
    // Ensuring it exists gives users a discoverable location and lets the catalog watcher attach.
    try
    {
        Directory.CreateDirectory(ToolDiscoveryConfiguration.CustomToolsDirectory(dataRoot));
    }
    catch (IOException)
    {
        // Tool discovery roots are optional; startup must not fail on an unwritable data root.
    }

    var runnerInstanceName = GetOption(args, "--instance-name") ?? "MyPowerTools.Runner";
    var endpointAddress = GetOption(args, "--endpoint-address");

    using var guard = SingleInstanceGuard.Acquire(runnerInstanceName);
    if (!guard.OwnsInstance && !once)
    {
        Console.WriteLine("MyPowerTools.Runner is already running.");
        return 2;
    }

    var hostControlToken = HostControlAuthTokenStore.GetOrCreateToken(runtimePaths.Root);

#if MPT_NATIVE_RUNNER
    // A catalog probe must never bind a login socket or start service units.
    await using var services = once ? null : await RunnerServiceHost.CreateAsync(
        root, runtimePaths.Root, modulesRoot, endpointAddress);
    using var serviceManagerClient = ServiceManagerAdminClient.ForDefaultEndpoint();
#else
    using var serviceManagerClient = ServiceManagerAdminClient.ForDefaultEndpoint(
        cancellationToken => ServiceManagerProcessLauncher.EnsureStartedAsync(
            root,
            runtimePaths.Root,
            cancellationToken: cancellationToken));
    if (!once)
    {
        // Proactively ensure ServiceManager is alive on Runner startup without delaying HostControl bind.
        _ = Task.Run(async () =>
        {
            try
            {
                await ServiceManagerProcessLauncher.EnsureStartedAsync(root, runtimePaths.Root);
            }
            catch
            {
                // On-demand auto-resurrection in ServiceManagerAdminClient remains active for every RPC.
            }
        });
    }
#endif
    await using var runtime = new MptHostRuntime(
#if MPT_BUNDLED_CATALOG
        new PackageReader { CompiledManifest = BundledToolCatalog.Create },
#else
        new PackageReader(),
#endif
        platform,
        runtimePaths,
        CreateTransportRuntimes(),
        CreateCapabilityProviders(platformPack, serviceManagerClient),
        initialEnabledModules);
    runtime.Load(modulesRoot, developmentToolRoots);
#if MPT_NATIVE_RUNNER
    // Load writes the initial allowlist on a fresh install. Only then may an RPC
    // or startup reconciliation activate units marked for autostart.
    if (services != null) await services.StartAsync();
#endif
    if (OperatingSystem.IsMacOS() && !once)
    {
        // An enabled module may wait for the user to respond to a native dialog.
        // Let it finish in place without holding up other modules, HostControl or hotkeys.
        await runtime.WarmStartupCommandsAsync(TimeSpan.FromSeconds(1));
    }
    else
    {
        await runtime.RefreshDynamicCommandsAsync(CancellationToken.None);
    }

    if (once)
    {
        await runtime.RefreshHealthAsync(CancellationToken.None);
        var snapshot = runtime.GetDashboardSnapshot();
        Console.WriteLine($"MyPowerTools.Runner indexed {snapshot.Cards.Count} modules from {modulesRoot}");
        foreach (var card in snapshot.Cards)
        {
            Console.WriteLine($"{card.ModuleId} [{card.State}] {card.Summary}");
        }

        return 0;
    }

    runtime.StartModuleEventPump();

    // Hot-reload development tools (tool.json folders and *.mpt.json quick web panels)
    // when their files change on disk. Debounced; a manual Refresh remains as fallback.
    DevelopmentToolCatalogWatcher? toolCatalogWatcher = null;
    if (!args.Contains("--no-watch", StringComparer.OrdinalIgnoreCase))
    {
        toolCatalogWatcher = new DevelopmentToolCatalogWatcher(
            developmentToolRoots,
            async cancellationToken =>
            {
                await runtime.RefreshToolCatalogAsync(cancellationToken);
                Console.WriteLine("Tool catalog refreshed (development tool files changed).");
            });
        toolCatalogWatcher.Start();
        if (toolCatalogWatcher.WatchedRootCount > 0)
        {
            Console.WriteLine($"Watching {toolCatalogWatcher.WatchedRootCount} tool director{(toolCatalogWatcher.WatchedRootCount == 1 ? "y" : "ies")} for changes.");
        }
    }

    var endpoint = string.IsNullOrWhiteSpace(endpointAddress)
        ? IpcEndpoint.RunnerDefault(platform)
        : new IpcEndpoint(
            OperatingSystem.IsWindows() ? IpcTransport.NamedPipe : IpcTransport.UnixDomainSocket,
            endpointAddress);
    // The framework's appsettings watcher is independent of the tool catalog watcher.
    // Keep its root within the installed Runner and honor --no-watch for both.
    var hostArguments = args.Contains("--no-watch", StringComparer.OrdinalIgnoreCase)
        ? new[] { "hostBuilder:reloadConfigOnChange=false" }.Concat(args).ToArray()
        : args;
    var hostOptions = new WebApplicationOptions
    {
        Args = hostArguments,
        ContentRootPath = AppContext.BaseDirectory
    };
    // Extreme serves only local HTTP/2 on a Unix socket. The compact web host
    // keeps gRPC and configuration without initializing the HTTPS or IIS stack.
    var builder = MacRunnerTray.Enabled
        ? WebApplication.CreateSlimBuilder(hostOptions)
        : WebApplication.CreateBuilder(hostOptions);
    daemonConsole.ConfigureHostLogging(builder.Logging);
    builder.WebHost.SuppressStatusMessages(true);
    // Kestrel's graceful stop waits for in-flight HostControl requests until this timeout
    // (30 s by default), after which it aborts them. A request that is waiting on a slow or
    // quarantined module (a dashboard refresh probing an unreachable service, a command
    // stream) must not hold QuitRunner/tray Exit for that long; module work is cancelled
    // and disposed by the runtime teardown after RunAsync returns.
    builder.Services.Configure<HostOptions>(options => options.ShutdownTimeout = TimeSpan.FromSeconds(5));
    builder.Services.AddSingleton(new HostControlAuthOptions(hostControlToken));
    builder.Services.AddGrpc(options => options.Interceptors.Add<HostControlAuthServerInterceptor>());
    builder.Services.AddSingleton(runtime);
    builder.Services.AddSingleton(new PackageStore(modulesRoot, Path.Combine(root, "schemas")));

    if (OperatingSystem.IsWindows())
    {
        builder.WebHost.UseNamedPipes(MptNamedPipeTransport.Configure);
    }
    builder.WebHost.ConfigureKestrel(options =>
    {
        if (endpoint.Transport == IpcTransport.NamedPipe)
        {
            options.ListenNamedPipe(endpoint.Address, listen => listen.Protocols = HttpProtocols.Http2);
            return;
        }

        var socketPath = endpoint.Address;
        if (File.Exists(socketPath))
        {
            File.Delete(socketPath);
        }

        var socketDirectory = Path.GetDirectoryName(socketPath);
        if (!string.IsNullOrEmpty(socketDirectory))
        {
            Directory.CreateDirectory(socketDirectory);
        }
        options.ListenUnixSocket(socketPath, listen => listen.Protocols = HttpProtocols.Http2);
    });

    await using var app = builder.Build();
    app.MapGrpcService<HostControlGrpcService>();
    app.MapGet("/", () => $"MyPowerTools.Runner {ProtocolConstants.HostVersion} is running.");

    // Bind HostControl before the desktop integration work below. The prewarmed Shell and
    // external clients connect as soon as the named pipe/socket exists, and a slow tray,
    // hotkey, or remapper provider must never delay (or block) the RPC endpoint.
    await app.StartAsync();
    Console.WriteLine($"MyPowerTools.Runner serving HostControl on {endpoint.Transport}:{endpoint.Address}");

    // Desktop integration is best effort: if a provider stalls or fails, HostControl keeps
    // serving instead of leaving a live process without a reachable endpoint. A provider that
    // misses its startup budget is cancelled, cleaned up, and a late success is disposed
    // rather than leaked.
    var tray = await StartDesktopProviderAsync(
        "tray",
        cancellationToken => StartTrayAsync(app, root, runtimePaths.Root, args, platformPack, cancellationToken),
        TimeSpan.FromSeconds(20),
        () => platformPack.Tray);
    var hotkeys = await StartDesktopProviderAsync(
        "hotkey",
        cancellationToken => StartHotkeysAsync(root, runtimePaths.Root, args, platformPack, runtime, cancellationToken),
        TimeSpan.FromSeconds(30),
        () => platformPack.Hotkeys);

    ElevatedWinSpaceShiftRemapperController? winSpaceShiftRemapper = null;
    if (OperatingSystem.IsWindows())
    {
        try
        {
            winSpaceShiftRemapper = new ElevatedWinSpaceShiftRemapperController(runtimePaths.Root);
            winSpaceShiftRemapper.Start();
        }
        catch (Exception ex)
        {
            winSpaceShiftRemapper = null;
            Console.WriteLine($"MyPowerTools.Runner Win+Space remapper startup failed: {ex.Message}");
        }
    }
    if (!args.Contains("--no-shell-prewarm", StringComparer.OrdinalIgnoreCase) &&
        !(MacRunnerTray.Enabled && tray is not null))
    {
        TryPrewarmShell(root, runtimePaths.Root);
    }
    // No tool-specific Supervisor is constructed in the Runner entry point. Long-running tool
    // services (Doubao, Remote Notifications, etc.) are managed as ServiceManager units, and
    // on-demand tool runtimes are selected by manifest via the transport runtime hosts.
    try
    {
        await app.WaitForShutdownAsync();
    }
    finally
    {
        if (toolCatalogWatcher is not null)
        {
            await toolCatalogWatcher.DisposeAsync();
        }

        await runtime.StopModuleEventPumpAsync();
        if (hotkeys is not null)
        {
            await hotkeys.DisposeAsync();
        }

        winSpaceShiftRemapper?.Dispose();

        if (tray is not null)
        {
            await tray.DisposeAsync();
        }
    }

    return 0;
}

static void PrependAndroidPlatformToolsToPath(string root)
{
    var platformTools = Path.Combine(root, "Tools", "AndroidPlatformTools");
    if (!Directory.Exists(platformTools))
    {
        return;
    }

    var inheritedPath = Environment.GetEnvironmentVariable("PATH");
    Environment.SetEnvironmentVariable(
        "PATH",
        string.IsNullOrWhiteSpace(inheritedPath)
            ? platformTools
            : platformTools + Path.PathSeparator + inheritedPath);
}

static string? GetOption(string[] args, string name)
{
    for (var i = 0; i < args.Length - 1; i++)
    {
        if (string.Equals(args[i], name, StringComparison.OrdinalIgnoreCase))
        {
            return args[i + 1];
        }
    }

    return null;
}

static IReadOnlyList<string> GetOptions(string[] args, string name)
{
    var values = new List<string>();
    for (var index = 0; index < args.Length - 1; index++)
    {
        if (string.Equals(args[index], name, StringComparison.OrdinalIgnoreCase))
        {
            values.Add(args[++index]);
        }
    }
    return values;
}

static IReadOnlyList<string>? ResolveInitialEnabledModules(string[] args, PlatformId platform)
{
    var requested = GetOptions(args, "--default-enabled-module");
    if (requested.Count > 0)
    {
        return requested;
    }

    var configured = Environment.GetEnvironmentVariable("MPT_DEFAULT_ENABLED_MODULES");
    if (!string.IsNullOrWhiteSpace(configured))
    {
        return configured
            .Split([',', ';'], StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
    }

    // On a fresh macOS install, leave optional device/automation tools disabled: the catalog
    // still ships every tool, but only Remote Notifications is on until the user says otherwise.
    // ModuleStateStore preserves existing user choices once a state file exists.
    return platform.OperatingSystem == "macos"
        ? ["android-tools.notifications"]
        : null;
}

static IModuleTransportRuntime[] CreateTransportRuntimes()
{
    return
    [
#if MPT_NATIVE_RUNNER
        new InProcDotNetModuleHost { LinkedFactory = NativeRunnerModules.Create },
#else
        new InProcDotNetModuleHost(),
#endif
        new GrpcIpcModuleRuntime(),
        new StdioCompatModuleHost()
    ];
}

static IReadOnlyDictionary<string, object> CreateCapabilityProviders(
    IPlatformPack platformPack,
    ServiceManagerAdminClient serviceManagerClient)
{
    var providers = new Dictionary<string, object>(StringComparer.OrdinalIgnoreCase)
    {
        ["service.units"] = new ServiceUnitClientFactory(serviceManagerClient)
    };

    if (platformPack.Capabilities.Resolve("display.profile").Supported)
    {
        providers["display.profile"] = platformPack.Display;
    }
    if (platformPack.Capabilities.Resolve("notification.desktop").Supported)
    {
        providers["notification.desktop"] = platformPack.Notifications;
    }
    if (platformPack.Capabilities.Resolve("clipboard.image").Supported)
    {
        providers["clipboard.image"] = platformPack.ClipboardImages;
    }
    if (platformPack.Capabilities.Resolve("keyboard.shortcut").Supported)
    {
        providers["keyboard.shortcut"] = platformPack.KeyboardShortcuts;
    }
    if (platformPack.Capabilities.Resolve("secret.store").Supported)
    {
        providers["secret.store"] = platformPack.Secrets;
    }

    return providers;
}

/// <summary>
/// Starts a desktop provider (tray, global hotkeys) within a startup budget. The budget
/// cancels the provider's own initialization; anything that still completes afterwards is
/// disposed instead of leaking its handle.
/// </summary>
static async Task<TProvider?> StartDesktopProviderAsync<TProvider>(
    string label,
    Func<CancellationToken, Task<TProvider?>> start,
    TimeSpan timeout,
    Func<IAsyncDisposable> providerFallback)
    where TProvider : class, IAsyncDisposable
{
    var startup = new CancellationTokenSource(timeout);
    var ownershipTransferred = false;
    Task<TProvider?> initialization;
    try
    {
        initialization = start(startup.Token);
    }
    catch (Exception ex)
    {
        startup.Dispose();
        Console.WriteLine($"MyPowerTools.Runner {label} startup failed: {ex.Message}");
        return null;
    }

    try
    {
        return await initialization.WaitAsync(startup.Token);
    }
    catch (OperationCanceledException)
    {
        Console.WriteLine($"MyPowerTools.Runner {label} startup timed out; it is unavailable.");
        await DisposeQuietlyAsync(providerFallback());
        ownershipTransferred = true;
        _ = ObserveLateDesktopProviderAsync(initialization, startup);
        return null;
    }
    catch (Exception ex)
    {
        Console.WriteLine($"MyPowerTools.Runner {label} startup failed: {ex.Message}");
        if (!initialization.IsCompleted)
        {
            ownershipTransferred = true;
            _ = ObserveLateDesktopProviderAsync(initialization, startup);
        }

        return null;
    }
    finally
    {
        if (!ownershipTransferred)
        {
            startup.Dispose();
        }
    }

    static async Task ObserveLateDesktopProviderAsync(
        Task<TProvider?> pendingInitialization,
        CancellationTokenSource startupCts)
    {
        try
        {
            var lateProvider = await pendingInitialization.ConfigureAwait(false);
            if (lateProvider is not null)
            {
                await DisposeQuietlyAsync(lateProvider).ConfigureAwait(false);
            }
        }
        catch
        {
            // Late initialization failed or was cancelled; nothing left to dispose.
        }
        finally
        {
            startupCts.Dispose();
        }
    }
}

static async Task<ITrayService?> StartTrayAsync(WebApplication app, string root, string dataRoot, string[] args, IPlatformPack platform, CancellationToken cancellationToken)
{
    if (args.Contains("--no-tray", StringComparer.OrdinalIgnoreCase) ||
        platform.TrayHost != PlatformTrayHost.Runner ||
        !platform.Capabilities.Resolve("tray").Supported)
    {
        return null;
    }

    var tray = platform.Tray;
    List<TrayMenuItem> menu = [new("open-shell", "Open MyPowerTools", IsDefault: true)];
    if (MacRunnerTray.Enabled) menu.Add(new("mac-memory", "Memory usage"));
    menu.Add(new("exit-application", "Exit MyPowerTools", SeparatorBefore: true));
    var result = await tray.StartAsync(
        new TrayOptions(
            "MyPowerTools",
            "MyPowerTools",
#if MPT_NATIVE_RUNNER
            "mpt:text",
#else
            MacRunnerTray.Enabled
                ? Path.GetFullPath(Path.Combine(AppContext.BaseDirectory, "..", "Resources", "MyPowerTools.icns"))
                : Path.Combine(root, "assets", "MyPowerTools.ico"),
#endif
            menu),
        async (invocation, cancellationToken) =>
        {
            if (invocation.ActionId == "open-shell")
            {
                StartShell(root, dataRoot);
            }

            if (MacRunnerTray.Enabled && invocation.ActionId == "close-shell-only")
            {
                StartShell(root, dataRoot, shutdownShell: true);
                return;
            }

            if (invocation.ActionId == "exit-application")
            {
                if (MacRunnerTray.Enabled)
                {
                    MacRunnerTray.RequestExit(root);
                    return;
                }
                try
                {
                    using var smClient = ServiceManagerAdminClient.ForDefaultEndpoint();
                    using var smTimeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
                    smTimeout.CancelAfter(TimeSpan.FromSeconds(5));
                    // Explicit user Exit must stop supervised service units before shutting down
                    // ServiceManager so no orphaned *.Service.exe processes stay locking the install folder.
                    try
                    {
                        var listed = await smClient.ListUnitsAsync(cancellationToken: smTimeout.Token);
                        var stopTasks = listed.Units
                            .Where(static u => u.State is MyPowerTools.Protocol.ServiceManager.V1.UnitState.Active
                                or MyPowerTools.Protocol.ServiceManager.V1.UnitState.Activating
                                or MyPowerTools.Protocol.ServiceManager.V1.UnitState.Degraded)
                            .Select(u => smClient.StopAsync(u.UnitId, smTimeout.Token))
                            .ToArray();
                        if (stopTasks.Length > 0)
                        {
                            await Task.WhenAll(stopTasks);
                        }
                    }
                    catch
                    {
                        // Continue with ServiceManager shutdown even if a unit already exited.
                    }

                    await smClient.ShutdownAsync(smTimeout.Token);
                }
                catch
                {
                    // Best-effort: don't prevent Runner exit if ServiceManager is unreachable.
                }

                StartShell(root, dataRoot, shutdownShell: true);
                app.Lifetime.StopApplication();
            }
        },
        cancellationToken);

    if (result.Success)
    {
        Console.WriteLine($"MyPowerTools.Runner tray {result.State}: {result.Message}");
        return tray;
    }

    Console.WriteLine($"MyPowerTools.Runner tray {result.State}: {result.Message}");
    await tray.DisposeAsync();
    return null;
}

static async Task<IHotkeyService?> StartHotkeysAsync(string root, string dataRoot, string[] args, IPlatformPack platform, MptHostRuntime runtime, CancellationToken cancellationToken)
{
    if (args.Contains("--no-hotkeys", StringComparer.OrdinalIgnoreCase) ||
        !platform.Capabilities.Resolve("hotkey.global").Supported)
    {
        runtime.ConfigureShortcutSynchronization(null, "System hotkeys are disabled or unsupported on this desktop; application shortcuts remain available.");
        return null;
    }

    var hotkeys = platform.Hotkeys;
    var synchronizer = new RunnerHotkeySynchronizer(hotkeys, runtime);
    runtime.ConfigureShortcutSynchronization(async token => { await synchronizer.SyncAsync(token); }, "Connected to platform hotkeys.");
    hotkeys.Pressed += (_, invocation) =>
    {
        var hotkeyReceivedUtc = DateTimeOffset.UtcNow;
        var request = synchronizer.CreateCommandRequest(invocation);
        if (string.Equals(request?.CommandId, "shell.command-palette.open", StringComparison.OrdinalIgnoreCase))
        {
            try
            {
                StartShell(root, dataRoot, focusCommandPalette: true);
                Console.WriteLine($"MyPowerTools.Runner hotkey invoked: {invocation.Gesture}");
            }
            catch (Exception ex)
            {
                Console.WriteLine($"MyPowerTools.Runner hotkey action failed: {ex.Message}");
            }

            return;
        }

        if (request is null)
        {
            return;
        }
        request.Args["__mptHotkeyReceivedUtc"] = hotkeyReceivedUtc.ToString("O");
        request.Args["__mptHotkeyGesture"] = invocation.Gesture;

        _ = Task.Run(async () =>
        {
            try
            {
                request.Args["__mptCommandDispatchUtc"] = DateTimeOffset.UtcNow.ToString("O");
                var result = await runtime.ExecuteCommandAsync(request, CancellationToken.None);
                Console.WriteLine($"MyPowerTools.Runner hotkey command {request.CommandId}: {result.State}");
            }
            catch (Exception ex)
            {
                Console.WriteLine($"MyPowerTools.Runner hotkey command {request.CommandId} failed: {ex.Message}");
            }
        });
    };

    // The registration sync honors the startup budget; the binding watcher belongs to the
    // returned hotkey service and is stopped by its disposal.
    await SyncModuleHotkeysAsync(synchronizer, cancellationToken);
    _ = Task.Run(() => WatchRuntimeHotkeyBindingsAsync(runtime, synchronizer));

    return hotkeys;
}

static async Task WatchRuntimeHotkeyBindingsAsync(
    MptHostRuntime runtime,
    RunnerHotkeySynchronizer synchronizer,
    CancellationToken cancellationToken = default)
{
    var lastEventSeq = 0UL;
    while (!cancellationToken.IsCancellationRequested)
    {
        foreach (var evt in runtime.HostEventsSince(lastEventSeq))
        {
            lastEventSeq = evt.Seq;
            if (RunnerHotkeySynchronizer.RequiresHotkeySync(evt.Type))
            {
                await SyncModuleHotkeysAsync(synchronizer, cancellationToken);
            }
        }

        try
        {
            if (OperatingSystem.IsMacOS())
                await runtime.WaitForHostEventsAsync(lastEventSeq, cancellationToken);
            else
                await Task.Delay(TimeSpan.FromSeconds(1), cancellationToken);
        }
        catch (OperationCanceledException)
        {
            break;
        }
    }
}

static async Task SyncModuleHotkeysAsync(
    RunnerHotkeySynchronizer synchronizer,
    CancellationToken cancellationToken)
{
    foreach (var sync in await synchronizer.SyncAsync(cancellationToken))
    {
        Console.WriteLine($"MyPowerTools.Runner module hotkey {sync.Operation} {sync.Result.State}: {sync.Result.Message}");
    }
}

static async Task DisposeQuietlyAsync(IAsyncDisposable? disposable)
{
    if (disposable is null)
    {
        return;
    }

    try
    {
        await disposable.DisposeAsync();
    }
    catch (Exception ex)
    {
        Console.WriteLine($"MyPowerTools.Runner provider cleanup failed: {ex.Message}");
    }
}

static void TryPrewarmShell(string root, string dataRoot)
{
    if (IsShellResident())
    {
        return;
    }

    try
    {
        StartShell(root, dataRoot, prewarm: true);
        Console.WriteLine("MyPowerTools.Runner started hidden Shell prewarm.");
    }
    catch (Exception ex)
    {
        Console.WriteLine($"MyPowerTools.Runner Shell prewarm failed: {ex.Message}");
    }
}

static bool IsShellResident()
{
    try
    {
        var mutexName = OperatingSystem.IsWindows() ? @"Local\MyPowerTools.Shell" : "MyPowerTools.Shell";
        if (!Mutex.TryOpenExisting(mutexName, out var shellMutex))
        {
            return false;
        }

        shellMutex.Dispose();
        return true;
    }
    catch (WaitHandleCannotBeOpenedException)
    {
        return false;
    }
    catch (UnauthorizedAccessException)
    {
        return true;
    }
}

static void StartShell(
    string root,
    string dataRoot,
    bool focusCommandPalette = false,
    bool prewarm = false,
    bool shutdownShell = false)
{
    var startInfo = CreateShellStartInfo(
        root,
        dataRoot,
        focusCommandPalette,
        prewarm,
        shutdownShell);
    Process.Start(startInfo);
}

static ProcessStartInfo CreateShellStartInfo(
    string root,
    string dataRoot,
    bool focusCommandPalette = false,
    bool prewarm = false,
    bool shutdownShell = false)
{
    var siblingLauncher = Path.GetFullPath(Path.Combine(root, ExecutableName("MyPowerTools")));
    if (!focusCommandPalette && !prewarm && !shutdownShell && File.Exists(siblingLauncher))
    {
        var launcherStartInfo = new ProcessStartInfo
        {
            FileName = siblingLauncher,
            WorkingDirectory = Path.GetDirectoryName(siblingLauncher)!,
            UseShellExecute = false
        };
        launcherStartInfo.ArgumentList.Add("--data-root");
        launcherStartInfo.ArgumentList.Add(dataRoot);
        DotNetRuntimeEnvironment.ConfigureChildProcess(launcherStartInfo, root);
        return launcherStartInfo;
    }

    var siblingShell = Path.GetFullPath(Path.Combine(root, "Shell", ExecutableName("MyPowerTools.Shell.Avalonia")));
    if (File.Exists(siblingShell))
    {
        var siblingStartInfo = new ProcessStartInfo
        {
            FileName = siblingShell,
            UseShellExecute = false
        };
        AddShellArguments(siblingStartInfo, focusCommandPalette, prewarm, shutdownShell);
        siblingStartInfo.Environment[HostControlAuthTokenStore.DataRootEnvironmentVariable] = dataRoot;
        DotNetRuntimeEnvironment.ConfigureChildProcess(siblingStartInfo, root);
        return siblingStartInfo;
    }

    var debugShell = Path.Combine(root, "artifacts", "build", "bin", "MyPowerTools.Shell.Avalonia", "debug", ExecutableName("MyPowerTools.Shell.Avalonia"));
    if (File.Exists(debugShell))
    {
        var debugStartInfo = new ProcessStartInfo
        {
            FileName = debugShell,
            UseShellExecute = false
        };
        AddShellArguments(debugStartInfo, focusCommandPalette, prewarm, shutdownShell);
        debugStartInfo.Environment[HostControlAuthTokenStore.DataRootEnvironmentVariable] = dataRoot;
        DotNetRuntimeEnvironment.ConfigureChildProcess(debugStartInfo, root);
        return debugStartInfo;
    }

    var shellProject = Path.Combine(root, "src", "MyPowerTools.Shell.Avalonia", "MyPowerTools.Shell.Avalonia.csproj");
    var startInfo = new ProcessStartInfo
    {
        FileName = "dotnet",
        WorkingDirectory = root,
        UseShellExecute = false
    };
    startInfo.Environment[HostControlAuthTokenStore.DataRootEnvironmentVariable] = dataRoot;
    startInfo.ArgumentList.Add("run");
    startInfo.ArgumentList.Add("--project");
    startInfo.ArgumentList.Add(shellProject);
    AddShellArguments(
        startInfo,
        focusCommandPalette,
        prewarm,
        shutdownShell,
        throughDotnetRun: true);
    DotNetRuntimeEnvironment.ConfigureChildProcess(startInfo, root);
    return startInfo;
}

static void AddShellArguments(
    ProcessStartInfo startInfo,
    bool focusCommandPalette,
    bool prewarm,
    bool shutdownShell,
    bool throughDotnetRun = false)
{
    if (!focusCommandPalette && !prewarm && !shutdownShell)
    {
        return;
    }

    if (throughDotnetRun)
    {
        startInfo.ArgumentList.Add("--");
    }

    if (focusCommandPalette)
    {
        startInfo.ArgumentList.Add("--command-palette");
    }

    if (prewarm)
    {
        startInfo.ArgumentList.Add("--prewarm");
    }

    if (shutdownShell)
    {
        startInfo.ArgumentList.Add("--shutdown-shell");
    }
}

static string FindRepositoryRoot(string start)
{
    var directory = new DirectoryInfo(start);
    while (directory is not null)
    {
        if (File.Exists(Path.Combine(directory.FullName, "MyPowerTools.slnx")))
        {
            return directory.FullName;
        }

        if (Directory.Exists(Path.Combine(directory.FullName, "modules")) &&
            Directory.Exists(Path.Combine(directory.FullName, "schemas")))
        {
            return directory.FullName;
        }

        directory = directory.Parent;
    }

    return Directory.GetCurrentDirectory();
}

static string ExecutableName(string baseName) =>
    OperatingSystem.IsWindows() ? baseName + ".exe" : baseName;
