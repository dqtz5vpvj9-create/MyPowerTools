using Avalonia;
using Avalonia.Controls;
using Avalonia.Media;
using Avalonia.Platform;
using Avalonia.Threading;
using MyPowerTools.Platform;
using MyPowerTools.Shell.Avalonia.Services;
using MyPowerTools.Shell.Avalonia.ViewModels;
using MyPowerTools.Shell.Avalonia.Views;
using MyPowerTools.UI;
using MyPowerTools.UI.Controls;
using MyPowerTools.WebSurface.Avalonia;

namespace MyPowerTools.Shell.Avalonia;

public sealed partial class MainWindow : Window
{
    private readonly string _windowCaption;
    private readonly ShellStartupOptions _startupOptions;
    private readonly Task<ShellRunnerBootstrapResult> _runnerBootstrapTask;
    private readonly Task<ShellHomeSnapshot?> _cachedHomeSnapshotTask;
    private readonly WebSurfaceOcclusionState _webSurfaceOcclusion;
    private readonly ShellChromeViewModel _chromeViewModel;
    private readonly ShellChromeView _chrome;
    private readonly TaskCompletionSource<bool> _workspaceOpened = new(TaskCreationOptions.RunContinuationsAsynchronously);
    private ShellWorkspaceController? _workspace;
    private ShellActivationPipe? _activationPipe;
    private ShellActivationRequest? _startupActivation;
    private int _workspaceInitializationStarted;
    private int _windowClosed;
    private int _suppressInitialPresentation;
    private readonly bool _trayAvailable;
    private MacWindowMemory? _macMemory;
    private string? _bootstrapFailureMessage;

    public MainWindow()
        : this(ShellStartupOptions.Default)
    {
    }

    public MainWindow(ShellStartupOptions startupOptions)
        : this(
            startupOptions,
            Task.FromResult(new ShellRunnerBootstrapResult("already-running", "Runner bootstrap already completed.")),
            Task.FromResult<ShellHomeSnapshot?>(null))
    {
    }

    internal MainWindow(
        ShellStartupOptions startupOptions,
        Task<ShellRunnerBootstrapResult> runnerBootstrapTask,
        Task<ShellHomeSnapshot?> cachedHomeSnapshotTask)
    {
        _startupOptions = startupOptions;
        _runnerBootstrapTask = runnerBootstrapTask;
        _cachedHomeSnapshotTask = cachedHomeSnapshotTask;
        _trayAvailable = PlatformPackFactory.Create().Capabilities.Resolve("tray").Supported;
        var runtimeIdentity = ShellRuntimeIdentityResolver.Resolve(AppContext.BaseDirectory);
        _windowCaption = runtimeIdentity.WindowCaption;
        ShellApplicationLifecycle.RegisterPermanentShutdown(ShutdownPermanently);
        Title = OperatingSystem.IsWindows() ? "" : _windowCaption;
        Width = 1280;
        Height = 800;
        MinWidth = 640;
        MinHeight = 480;
        Background = MptThemeTokens.TransparentBrush;
        if (!OperatingSystem.IsWindows() && !OperatingSystem.IsMacOS())
        {
            Icon = new WindowIcon(AssetLoader.Open(new Uri("avares://MyPowerTools.Shell.Avalonia/Assets/MyPowerTools.ico")));
        }
        ExtendClientAreaToDecorationsHint = true;
        ExtendClientAreaTitleBarHeightHint = MptThemeTokens.LayoutTopBarHeight;
        TransparencyLevelHint =
        [
            WindowTransparencyLevel.Mica,
            WindowTransparencyLevel.None
        ];

        _webSurfaceOcclusion = new WebSurfaceOcclusionState();
        _chromeViewModel = new ShellChromeViewModel(
            ShellWorkspaceController.PageLabels,
            page => _workspace?.ShowPageAsync(page) ?? Task.CompletedTask,
            () => _workspace?.RefreshAsync() ?? Task.CompletedTask,
            () => _workspace?.OpenCommandPaletteAsync() ?? Task.CompletedTask,
            () => _workspace?.CloseCommandPaletteAsync() ?? Task.CompletedTask,
            () => _workspace?.DismissPermissionPromptAsync() ?? Task.CompletedTask,
            runtimeIdentity.ModeLabel,
            runtimeIdentity.LocationLabel,
            runtimeIdentity.DisplayText);
        _chrome = new ShellChromeView
        {
            DataContext = _chromeViewModel,
            WebSurfaceOcclusion = _webSurfaceOcclusion
        };
        Content = _chrome;

        if (OperatingSystem.IsMacOS())
        {
            MacMemoryPreference.Current.Changed += ApplyMemoryPreference;
            PropertyChanged += OnMemoryVisibilityChanged;
            ApplyMemoryPreference();
        }

        KeyDown += OnShellKeyDown;
        Opened += OnWindowOpened;
        ActualThemeVariantChanged += OnActualThemeVariantChanged;
        Closed += OnWindowClosed;
        ShellStartupDiagnostics.Mark("window-constructed");
    }



}
