using System.Diagnostics;
using System.Windows.Input;
using MyPowerTools.AvaloniaSdk;

namespace MyPowerTools.Shell.Avalonia.ViewModels;

public sealed partial class ExternalSdkToolViewModel : ShellPageViewModel, IDisposable
{
    private string _surfaceState = "loading";
    private string _surfaceMessage = "Opening…";
    private string _address;
    private string _addressError = "";
    private IDisposable? _ownedSurface;
    private IMptWebSurfaceSession? _webSurfaceSession;
    private readonly Func<Uri, Task>? _navigate;
    private readonly Action<string>? _titleChanged;
    private int _disposed;

    public ExternalSdkToolViewModel(
        string toolId,
        string title,
        string subtitle,
        string toolType,
        string routeTitle,
        Uri? source,
        bool openExternal,
        IReadOnlyList<ExternalToolCommandViewModel> commands,
        string? settingsPath,
        Func<string, Task<string>> handleBridgeRequest,
        Func<Task> refresh,
        Func<Task> returnToTools,
        Func<Task>? launch = null,
        Func<Uri, Task>? navigate = null,
        Action<string>? titleChanged = null)
        : base(title, subtitle)
    {
        ToolId = toolId;
        ToolType = toolType;
        RouteTitle = routeTitle;
        Source = source;
        _address = source?.AbsoluteUri ?? "";
        _navigate = navigate;
        _titleChanged = titleChanged;
        CanOpenExternal = openExternal && source is not null;
        Commands = commands;
        SettingsPath = settingsPath;
        CanOpenSettings = !string.IsNullOrWhiteSpace(settingsPath) && File.Exists(settingsPath);
        HandleBridgeRequestAsync = handleBridgeRequest;
        RefreshCommand = new AsyncRelayCommand(refresh);
        ReturnToToolsCommand = new AsyncRelayCommand(returnToTools);
        OpenExternalCommand = new AsyncRelayCommand(OpenExternalAsync, () => CanOpenExternal);
        OpenSettingsCommand = new AsyncRelayCommand(OpenSettingsAsync, () => CanOpenSettings);
        LaunchCommand = new AsyncRelayCommand(launch ?? (() => Task.CompletedTask), () => launch is not null);
        NavigateCommand = new AsyncRelayCommand(NavigateAsync, () => IsWeb);
    }

    public string ToolId { get; }
    public string ToolType { get; }
    public string RouteTitle { get; }
    public Uri? Source { get; }
    public bool IsWeb => ToolType == "web-surface";
    public bool IsDotnet => ToolType == "dotnet-surface";
    public bool IsNative => ToolType == "native-tool";
    public bool IsHeadless => ToolType == "headless-tool";
    public bool IsGeneric => IsNative || IsHeadless;
    public bool IsHostedSurface => IsWeb || IsDotnet;
    public bool CanOpenExternal { get; }
    public IReadOnlyList<ExternalToolCommandViewModel> Commands { get; }
    public bool HasCommands => Commands.Count > 0;
    public bool IsHostHeaderVisible => !IsDotnet || IsSurfaceFailed;
    public bool IsInlineHeaderVisible => IsHostHeaderVisible && !IsWeb;
    public bool IsHostCommandBarVisible => IsGeneric && HasCommands;
    public string? SettingsPath { get; }
    public bool CanOpenSettings { get; }
    public ICommand RefreshCommand { get; }
    public ICommand ReturnToToolsCommand { get; }
    public ICommand OpenExternalCommand { get; }
    public ICommand OpenSettingsCommand { get; }
    public ICommand LaunchCommand { get; }
    public ICommand NavigateCommand { get; }
    public Func<string, Task<string>> HandleBridgeRequestAsync { get; }

    public string SurfaceState
    {
        get => _surfaceState;
        private set
        {
            if (SetProperty(ref _surfaceState, value))
            {
                OnPropertyChanged(nameof(IsSurfaceLoading));
                OnPropertyChanged(nameof(IsSurfaceFailed));
                OnPropertyChanged(nameof(IsSurfaceReady));
                OnPropertyChanged(nameof(IsHostHeaderVisible));
                OnPropertyChanged(nameof(IsInlineHeaderVisible));
            }
        }
    }

    public string SurfaceMessage
    {
        get => _surfaceMessage;
        private set => SetProperty(ref _surfaceMessage, value);
    }

    public bool IsSurfaceLoading => SurfaceState == "loading";
    public bool IsSurfaceFailed => SurfaceState is "failed" or "unavailable";
    public bool IsSurfaceReady => SurfaceState == "ready";
    public bool HasAddressError => AddressError.Length > 0;

    public string EditableTitle
    {
        get => Title;
        set
        {
            var title = value ?? "";
            if (string.Equals(Title, title, StringComparison.Ordinal))
            {
                return;
            }
            Title = title;
            _titleChanged?.Invoke(title);
        }
    }

    public string Address
    {
        get => _address;
        set
        {
            if (SetProperty(ref _address, value ?? ""))
            {
                AddressError = "";
            }
        }
    }

    public string AddressError
    {
        get => _addressError;
        private set
        {
            if (SetProperty(ref _addressError, value))
            {
                OnPropertyChanged(nameof(HasAddressError));
            }
        }
    }

    public void ReportSurface(string state, string message = "")
        => ReportSurface(state, message, allowAutomaticRecovery: true);

    internal void ReportSurface(string state, string message, bool allowAutomaticRecovery)
    {
        var failed = state is "failed" or "unavailable";
        if (failed && allowAutomaticRecovery && TryRecoverOpeningSurface?.Invoke() == true)
        {
            SurfaceMessage = "Reconnecting to the tool…";
            SurfaceState = "loading";
            return;
        }
        if (state == "ready")
        {
            ResetRecoveryPresentation();
            SurfaceReady?.Invoke();
        }
        SurfaceDetails = failed ? message : "";
        SurfaceMessage = state switch
        {
            "failed" or "unavailable" => $"MyPowerTools couldn't load the page for {Title}.",
            _ when !string.IsNullOrWhiteSpace(message) => message,
            "ready" => "Connected.",
            _ => "It may still be starting."
        };
        SurfaceState = state;
    }

    public void SetWebSurfaceSession(IMptWebSurfaceSession session)
    {
        ArgumentNullException.ThrowIfNull(session);
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ReleaseOwnedSurface();
        _webSurfaceSession = session;
        _ownedSurface = session;
        session.StateChanged += OnWebSurfaceStateChanged;
        ReportSurface(ToSurfaceState(session.State));
    }

    public void SetOwnedSurface(IDisposable surface)
    {
        ArgumentNullException.ThrowIfNull(surface);
        ObjectDisposedException.ThrowIf(Volatile.Read(ref _disposed) != 0, this);
        ReleaseOwnedSurface();
        _ownedSurface = surface;
    }

    public void Dispose()
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return;
        }
        ReleaseOwnedSurface();
    }

    private void OnWebSurfaceStateChanged(object? sender, MptWebSurfaceStateChangedEventArgs eventArguments)
    {
        ReportSurface(ToSurfaceState(eventArguments.State), eventArguments.Message);
    }

    private void ReleaseOwnedSurface()
    {
        if (_webSurfaceSession is not null)
        {
            _webSurfaceSession.StateChanged -= OnWebSurfaceStateChanged;
            _webSurfaceSession = null;
        }
        Interlocked.Exchange(ref _ownedSurface, null)?.Dispose();
    }

    private static string ToSurfaceState(MptWebSurfaceState state) => state.ToString().ToLowerInvariant();

    private Task OpenExternalAsync()
    {
        if (TryNormalizeAddress(Address, out var target))
        {
            if (target.Scheme is not ("http" or "https") && !(target.IsFile && File.Exists(target.LocalPath)))
            {
                throw new InvalidOperationException("The configured external target is invalid.");
            }
            Process.Start(new ProcessStartInfo(target.AbsoluteUri) { UseShellExecute = true });
        }
        return Task.CompletedTask;
    }

    private async Task NavigateAsync()
    {
        if (_navigate is null)
        {
            return;
        }
        if (!TryNormalizeAddress(Address, out var target))
        {
            AddressError = "Enter an absolute HTTP, HTTPS, or file address.";
            return;
        }

        Address = target.AbsoluteUri;
        AddressError = "";
        await _navigate(target);
    }

    private static bool TryNormalizeAddress(string value, out Uri target)
    {
        var candidate = value.Trim();
        if (!candidate.Contains("://", StringComparison.Ordinal) &&
            !Path.IsPathFullyQualified(candidate))
        {
            candidate = "https://" + candidate;
        }
        if (Uri.TryCreate(candidate, UriKind.Absolute, out var parsed) &&
            parsed.IsAbsoluteUri &&
            (parsed.IsFile || parsed.Scheme is "http" or "https") &&
            string.IsNullOrEmpty(parsed.UserInfo))
        {
            target = parsed;
            return true;
        }

        target = null!;
        return false;
    }

    private Task OpenSettingsAsync()
    {
        if (CanOpenSettings)
        {
            Process.Start(new ProcessStartInfo(SettingsPath!) { UseShellExecute = true });
        }
        return Task.CompletedTask;
    }
}

public sealed class ExternalToolCommandViewModel : ObservableViewModel
{
    private const int MaximumOutputLength = 64 * 1024;
    private readonly Func<Task<string>> _execute;
    private readonly Action<string>? _reportStatus;
    private string _state = "idle";
    private string _output = "";

    public ExternalToolCommandViewModel(string title, string description, Func<Task> execute)
        : this(title, description, async () =>
        {
            await execute();
            return "Completed.";
        })
    {
    }

    public ExternalToolCommandViewModel(
        string title,
        string description,
        Func<Task<string>> execute,
        Action<string>? reportStatus = null)
    {
        Title = title;
        Description = description;
        _execute = execute;
        _reportStatus = reportStatus;
        ExecuteCommand = new AsyncRelayCommand(ExecuteAsync);
    }

    public string Title { get; }
    public string Description { get; }
    public ICommand ExecuteCommand { get; }

    public string State
    {
        get => _state;
        private set
        {
            if (SetProperty(ref _state, value))
            {
                OnPropertyChanged(nameof(IsRunning));
            }
        }
    }

    public string Output
    {
        get => _output;
        private set
        {
            if (SetProperty(ref _output, value))
            {
                OnPropertyChanged(nameof(HasOutput));
            }
        }
    }

    public bool IsRunning => State == "running";
    public bool HasOutput => !string.IsNullOrWhiteSpace(Output);

    private async Task ExecuteAsync()
    {
        State = "running";
        Output = "";
        try
        {
            Output = Bound(await _execute());
            State = "succeeded";
        }
        catch (Exception ex)
        {
            Output = Bound(ex.GetBaseException().Message);
            State = "failed";
        }
        _reportStatus?.Invoke(Output);
    }

    private static string Bound(string value)
    {
        if (string.IsNullOrWhiteSpace(value))
        {
            return "Completed.";
        }
        return value.Length <= MaximumOutputLength
            ? value
            : value[..MaximumOutputLength] + "…";
    }
}
