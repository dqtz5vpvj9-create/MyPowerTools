using System.Diagnostics;
using Avalonia;
using Avalonia.Controls.ApplicationLifetimes;
using Avalonia.Markup.Xaml.Styling;
using Avalonia.Styling;
using Avalonia.Themes.Fluent;
using Avalonia.Threading;
using MyPowerTools.HostControl;
using MyPowerTools.ServiceManager.Client;
using MyPowerTools.Shell.Avalonia.Services;
using MyPowerTools.Shell.Avalonia.ViewModels;
using MyPowerTools.Platform;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.UI;

namespace MyPowerTools.Shell.Avalonia;

public sealed class App : Application
{
    public static Func<global::Avalonia.Controls.Control>? SingleViewFactory { get; set; }
    private static readonly Uri ThemeBaseUri = new("avares://MyPowerTools.Shell.Avalonia/App.cs");
    // Labels written by scripts/install-macos.ps1 for the two hosts that outlive the Shell window.
    private const string LaunchdRunnerLabel = "com.mypowertools.runner";
    private const string LaunchdServiceManagerLabel = "com.mypowertools.servicemanager";
    private static readonly TimeSpan BackgroundShutdownTimeout = TimeSpan.FromSeconds(3);
    private int _deferredStylesScheduled;
    private int _deferredStylesLoaded;
    private int _criticalDesktopStylesLoaded;
    private ITrayService? _platformTray;

    internal static ShellActivationRequest? StartupActivationRequest { get; set; }
    internal static Task<ShellHomeSnapshot?> CachedHomeSnapshotTask { get; set; } =
        Task.FromResult<ShellHomeSnapshot?>(null);
    internal static Task<ShellRunnerBootstrapResult> RunnerBootstrapTask { get; set; } =
        Task.FromResult(new ShellRunnerBootstrapResult("not-requested", "Runner bootstrap was not requested."));

    public override void Initialize()
    {
        // Android has no way to set this from outside the app process, so the Shell trace is
        // written into the app's private log directory instead of being silently disabled. This
        // runs before the first Mark call initializes ShellStartupDiagnostics.
        if (OperatingSystem.IsAndroid() && string.IsNullOrWhiteSpace(
                Environment.GetEnvironmentVariable(ShellStartupDiagnostics.TracePathEnvironmentVariable)))
        {
            try
            {
                var logDirectory = Path.Combine(
                    Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                    "MyPowerTools",
                    "logs");
                Directory.CreateDirectory(logDirectory);
                Environment.SetEnvironmentVariable(
                    ShellStartupDiagnostics.TracePathEnvironmentVariable,
                    Path.Combine(logDirectory, "shell-startup.log"));
            }
            catch
            {
                // Diagnostics must never block application startup.
            }
        }

        MacIdleProgressAnimations.Install();
        Styles.Add(new FluentTheme());
        var isAndroid = OperatingSystem.IsAndroid();
        if (isAndroid || SingleViewFactory is not null)
        {
            Styles.Add(new StyleInclude(ThemeBaseUri)
            {
                Source = new Uri("avares://MyPowerTools.AvaloniaSdk/Themes/MptMobileTheme.axaml")
            });
        }
        if (isAndroid)
        {
            // Load the shared phone styles once at application scope instead of re-parsing per
            // MobileShellView instance, and defer the 16 desktop XAML files in MptThemeCritical
            // until after first frame (or before opening a tool surface / command palette).
            Styles.Add(new StyleInclude(ThemeBaseUri)
            {
                Source = new Uri("avares://MyPowerTools.Shell.Avalonia/Styles/Mobile.axaml")
            });
        }
        if (OperatingSystem.IsMacOS())
            Resources.MergedDictionaries.Add(new ResourceInclude(ThemeBaseUri)
            { Source = new Uri("avares://MyPowerTools.Shell.Avalonia/Themes/MacLowPower.axaml") });
        if (!isAndroid)
        {
            Volatile.Write(ref _criticalDesktopStylesLoaded, 1);
            Styles.Add(new StyleInclude(ThemeBaseUri)
            {
                Source = new Uri("avares://MyPowerTools.UI/Themes/MptThemeCritical.axaml")
            });
        }
        ShellAppearanceService.ApplySavedTheme(this);
        ApplyProductPalette();
        ActualThemeVariantChanged += (_, _) => ApplyProductPalette();
        ShellStartupDiagnostics.Mark("app-initialized");
    }

    public override void OnFrameworkInitializationCompleted()
    {
        // Avalonia's native macOS application now exists, so restore the
        // product name after the platform has finished its own initialization.
        Program.SetMacProcessName();
        Program.SetMacApplicationIcon();

        if (ApplicationLifetime is IClassicDesktopStyleApplicationLifetime desktop)
        {
            var runnerBootstrapTask = RunnerBootstrapTask;
            var cachedHomeSnapshotTask = CachedHomeSnapshotTask;
            RunnerBootstrapTask = Task.FromResult(
                new ShellRunnerBootstrapResult("not-requested", "Runner bootstrap was not requested."));
            CachedHomeSnapshotTask = Task.FromResult<ShellHomeSnapshot?>(null);
            var mainWindow = new MainWindow(
                ShellStartupOptions.FromArgs(desktop.Args),
                runnerBootstrapTask,
                cachedHomeSnapshotTask);
            mainWindow.Opened += (_, _) =>
            {
                Program.SetMacProcessName();
                Program.SetMacApplicationIcon();
            };
            desktop.ShutdownMode = global::Avalonia.Controls.ShutdownMode.OnExplicitShutdown;
            desktop.ShutdownRequested += (_, _) => mainWindow.AllowPermanentClose();
            mainWindow.StartActivationListener(StartupActivationRequest);
            StartupActivationRequest = null;
            desktop.MainWindow = mainWindow;
            StartPlatformTray(desktop, mainWindow);
        }

        if (SingleViewFactory is { } factory)
        {
            // The activity lifetime is the Android host. There the view is not built until the
            // shared runtime is ready, so loading the control styles on the idle queue keeps the
            // first activity frame off a nineteen-file XAML parse; every other single-view host
            // keeps the synchronous load.
            if (ApplicationLifetime is IActivityApplicationLifetime)
            {
                ScheduleDeferredStyles();
            }
            else
            {
                EnsureDeferredStyles();
            }

            if (ApplicationLifetime is IActivityApplicationLifetime activities)
                activities.MainViewFactory = factory;
            else if (ApplicationLifetime is ISingleViewApplicationLifetime single)
                single.MainView = factory();
        }
        base.OnFrameworkInitializationCompleted();
    }

    private void StartPlatformTray(
        IClassicDesktopStyleApplicationLifetime desktop,
        MainWindow mainWindow)
    {
        var platform = PlatformPackFactory.Create();
        if (Environment.GetEnvironmentVariable("MPT_TRAY_DIAGNOSTICS") == "1")
            Console.Error.WriteLine($"Tray host={platform.TrayHost}, supported={platform.Capabilities.Resolve("tray").Supported}");
        if (platform.TrayHost != PlatformTrayHost.Shell ||
            !platform.Capabilities.Resolve("tray").Supported)
        {
            return;
        }

        var iconPath = Path.GetFullPath(Path.Combine(
            AppContext.BaseDirectory,
            "..",
            "..",
            "Resources",
            "MyPowerTools.icns"));
        if (!File.Exists(iconPath))
        {
            iconPath = "";
        }
        var tray = platform.Tray;
        _ = Task.Run(async () =>
        {
            try
            {
                var result = await tray.StartAsync(
                    new TrayOptions(
                        "com.mypowertools.desktop",
                        "MyPowerTools",
                        iconPath,
                        [
                            new TrayMenuItem("open-shell", "Open MyPowerTools", IsDefault: true),
                            new TrayMenuItem("exit-application", "Exit MyPowerTools", SeparatorBefore: true)
                        ]),
                    async (invocation, cancellationToken) =>
                    {
                        cancellationToken.ThrowIfCancellationRequested();
                        if (invocation.ActionId == "open-shell")
                        {
                            await mainWindow.PresentFromPlatformTrayAsync();
                        }
                        else if (invocation.ActionId == "exit-application")
                        {
                            await StopBackgroundHostsAsync(platform, cancellationToken);
                            mainWindow.ShutdownFromPlatformTray();
                        }
                    },
                    CancellationToken.None);
                if (Environment.GetEnvironmentVariable("MPT_TRAY_DIAGNOSTICS") == "1")
                    Console.Error.WriteLine($"Tray start: {result}");
                if (!result.Success)
                {
                    await tray.DisposeAsync();
                    return;
                }

                _platformTray = tray;
            }
            catch (Exception ex)
            {
                Trace.WriteLine($"Tray start failed: {ex.Message}");
                try { await tray.DisposeAsync(); } catch { }
            }
        });
        desktop.Exit += async (_, _) =>
        {
            var activeTray = Interlocked.Exchange(ref _platformTray, null);
            if (activeTray is not null)
            {
                await activeTray.DisposeAsync();
            }
        };
    }

    /// <summary>
    /// Stops the hosts that outlive the Shell window. Where the Shell owns the tray, "Exit
    /// MyPowerTools" has to leave no MyPowerTools process running, which is what the Runner-side
    /// handler does on platforms that host the tray in the Runner.
    /// </summary>
    internal static async Task StopBackgroundHostsAsync(
        IPlatformPack platform,
        CancellationToken cancellationToken)
    {
        // Keep the embedded supervisor reachable until it has stopped the active units.
        var embedded = OperatingSystem.IsMacOS() && MacHostStartup.RunnerHostsServices(
            ShellRunnerBootstrapper.FindApplicationRoot(AppContext.BaseDirectory));
        if (OperatingSystem.IsMacOS() && !embedded)
        {
            await StopLaunchdAgentAsync(platform, LaunchdServiceManagerLabel, cancellationToken);
            await StopLaunchdAgentAsync(platform, LaunchdRunnerLabel, cancellationToken);
        }

        // Development runs start both hosts as plain child processes. There the bootout above
        // finds nothing and these RPCs are what actually stop them.
        try
        {
            using var services = ServiceManagerAdminClient.ForDefaultEndpoint();
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(BackgroundShutdownTimeout);
            try
            {
                var listed = await services.ListUnitsAsync(cancellationToken: timeout.Token);
                var stopTasks = listed.Units
                    .Where(static u => u.State is MyPowerTools.Protocol.ServiceManager.V1.UnitState.Active
                        or MyPowerTools.Protocol.ServiceManager.V1.UnitState.Activating
                        or MyPowerTools.Protocol.ServiceManager.V1.UnitState.Degraded)
                    .Select(u => services.StopAsync(u.UnitId, timeout.Token))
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

            if (!embedded) await services.ShutdownAsync(timeout.Token);
        }
        catch (Exception ex)
        {
            Trace.WriteLine($"ServiceManager shutdown from the platform tray failed: {ex.Message}");
        }

        if (embedded)
            await StopLaunchdAgentAsync(platform, LaunchdRunnerLabel, cancellationToken);

        try
        {
            using var runner = HostControlClient.ForDefaultEndpoint();
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(BackgroundShutdownTimeout);
            await runner.QuitRunnerAsync(timeout.Token);
        }
        catch (Exception ex)
        {
            Trace.WriteLine($"Runner shutdown from the platform tray failed: {ex.Message}");
        }
    }

    private static async Task StopLaunchdAgentAsync(
        IPlatformPack platform,
        string label,
        CancellationToken cancellationToken)
    {
        try
        {
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(BackgroundShutdownTimeout);
            var result = await platform.Services.StopAsync(label, timeout.Token);
            if (!result.Success)
            {
                Trace.WriteLine($"launchd agent '{label}' was not stopped: {result.Message}");
            }
        }
        catch (Exception ex)
        {
            Trace.WriteLine($"launchd agent '{label}' stop failed: {ex.Message}");
        }
    }

    internal void ScheduleDeferredStyles()
    {
        if (Interlocked.Exchange(ref _deferredStylesScheduled, 1) != 0)
        {
            return;
        }

        DispatcherTimer.RunOnce(
            EnsureDeferredStyles,
            TimeSpan.FromMilliseconds(500),
            DispatcherPriority.ApplicationIdle);
    }

    internal void EnsureDeferredStyles()
    {
        Interlocked.Exchange(ref _deferredStylesScheduled, 1);
        if (Interlocked.Exchange(ref _deferredStylesLoaded, 1) != 0)
        {
            return;
        }

        try
        {
            if (Interlocked.Exchange(ref _criticalDesktopStylesLoaded, 1) == 0)
            {
                Styles.Add(new StyleInclude(ThemeBaseUri)
                {
                    Source = new Uri("avares://MyPowerTools.UI/Themes/MptThemeCritical.axaml")
                });
            }

            Styles.Add(new StyleInclude(ThemeBaseUri)
            {
                Source = new Uri("avares://MyPowerTools.UI/Themes/MptThemeDeferred.axaml")
            });
        }
        catch (Exception ex)
        {
            Volatile.Write(ref _deferredStylesLoaded, 0);
            Volatile.Write(ref _deferredStylesScheduled, 0);
            ShellCommandFaultLog.Write("Load deferred Shell styles", ex, "startup-prefetch");
        }
    }

    private void ApplyProductPalette()
    {
        var dark = ActualThemeVariant == ThemeVariant.Dark;
        MptTheme.ApplyPalette(this, dark);
    }
}
