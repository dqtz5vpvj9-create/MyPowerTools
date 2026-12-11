using System.Diagnostics;
using System.Reflection;
using System.Runtime.Loader;
using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.RegularExpressions;
using Avalonia.Controls;
using MyPowerTools.Abstractions;
using MyPowerTools.AvaloniaSdk;
using MyPowerTools.ServiceManager.Client;
using MyPowerTools.HostControl;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Shell.Avalonia.ViewModels;
using MyPowerTools.Shell.Avalonia.Views;
using MyPowerTools.WebSurface.Avalonia;
using HostProto = MyPowerTools.Protocol.HostControl.V1;

namespace MyPowerTools.Shell.Avalonia.Services;

public sealed partial class ShellWorkspaceController
{
    private static readonly HttpClient ExternalToolHttpClient = new(new SocketsHttpHandler
    {
        PooledConnectionLifetime = TimeSpan.FromMinutes(2)
    });
    private static readonly Regex ExternalToolSettingToken = new(
        @"\$\{settings\.(?<name>[A-Za-z0-9_.-]+)\}",
        RegexOptions.Compiled | RegexOptions.CultureInvariant | RegexOptions.IgnoreCase);

    private async Task LoadExternalSdkToolAsync(HostProto.ToolDescriptor descriptor, string routeId)
    {
        var identity = _workspaceIdentity.Capture();
        var route = descriptor.Routes.FirstOrDefault(route =>
                        string.Equals(route.RouteId, routeId, StringComparison.OrdinalIgnoreCase))
                    ?? descriptor.Routes.FirstOrDefault()
                    ?? throw new InvalidDataException($"Tool '{descriptor.ToolId}' has no route.");
        var source = ResolveExternalSurfaceUri(descriptor, route);
        var isWebSurface = descriptor.ToolType == "web-surface" || route.SurfaceKind == "web";
        var effectiveToolType = isWebSurface ? "web-surface" : descriptor.ToolType;
        var recoveryKey = CurrentRecoveryKey;
        if (descriptor.State is "quarantined" or "circuit-open" or "stopped" or "failed" or "degraded" &&
            TryBeginAutomaticRecovery(identity))
        {
            await HealToolBackendAsync(descriptor, identity);
            if (IsDisposed || !_workspaceIdentity.IsCurrent(identity)) return;
        }

        void ConfigureRecovery(ExternalSdkToolViewModel model)
        {
            model.SurfaceReady = () =>
            {
                if (_workspaceIdentity.IsCurrent(identity)) _recovery.Clear(recoveryKey);
            };
            model.TryRecoverOpeningSurface = () =>
            {
                if (descriptor.State is "unsupported" or "disabled" ||
                    model.IsRecovering || !TryBeginAutomaticRecovery(identity)) return false;
                PostUiEvent(async () =>
                {
                    await HealToolBackendAsync(descriptor, identity);
                    if (IsDisposed || !_workspaceIdentity.IsCurrent(identity) || model.IsSurfaceReady) return;
                    try
                    {
                        if (!model.ReloadWebSurface())
                            await LoadExternalSdkToolAsync(descriptor, routeId);
                    }
                    catch (Exception ex)
                    {
                        model.ReportSurface("failed", ex.GetBaseException().Message, allowAutomaticRecovery: false);
                    }
                }, "Recover tool surface");
                return true;
            };
        }

        if (isWebSurface && TryGetCachedWebTool(descriptor.ToolId, route.RouteId, out var cachedWebTool))
        {
            ConfigureRecovery(cachedWebTool.ViewModel);
            ShowCachedWebTool(cachedWebTool);
            if (cachedWebTool.ViewModel.IsSurfaceReady) _recovery.Clear(recoveryKey);
            cachedWebTool.ViewModel.ReviveFailedWebSurface();
            return;
        }
        Func<Task>? launch = route.SurfaceKind == "native" && !string.IsNullOrWhiteSpace(route.Source)
            ? () => LaunchExternalAsync(route.Source)
            : null;
        IMptWebSurfaceSession? webSurfaceSession = null;
        var commands = descriptor.Commands
            .Where(command => !isWebSurface ||
                              !(command.Id.EndsWith(".refresh", StringComparison.OrdinalIgnoreCase) ||
                                command.Id.EndsWith(".open-external", StringComparison.OrdinalIgnoreCase)))
            .Select(command => new ExternalToolCommandViewModel(
                command.Title,
                command.Description,
                () => InvokeExternalToolCommandAsync(descriptor, route, command, CancellationToken.None),
                message => SetStatus($"{descriptor.Title}: {message}")))
            .ToArray();
        ExternalSdkToolViewModel? surfaceViewModel = null;
        var viewModel = new ExternalSdkToolViewModel(
            descriptor.ToolId,
            descriptor.Title,
            descriptor.Description,
            effectiveToolType,
            string.IsNullOrWhiteSpace(route.Title) ? descriptor.Title : route.Title,
            source,
            route.OpenExternal,
            commands,
            descriptor.Settings?.ValuesPath,
            request => HandleExternalWebBridgeRequestAsync(descriptor, route, request),
            refresh: () => RecoverToolSurfaceAsync(surfaceViewModel, () => ReloadToolSurfaceAsync(webSurfaceSession, descriptor.ToolId, route.RouteId)),
            returnToTools: () => ShowPageAsync(ToolsPage),
            launch: launch,
            navigate: target =>
            {
                (webSurfaceSession as IPersistentWebSurfaceSession)?.Navigate(target);
                return Task.CompletedTask;
            },
            titleChanged: title => _chromeViewModel.RenameOpenTool(descriptor.ToolId, title));
        surfaceViewModel = viewModel;
        ConfigureRecovery(viewModel);
        ApplyToolRecoveryPresentation(viewModel);
        var view = new ExternalSdkToolView { DataContext = viewModel };
        if (isWebSurface)
        {
            _chromeViewModel.HeaderContent = viewModel;
        }

        if (isWebSurface)
        {
            try
            {
                if (source is null)
                {
                    throw new InvalidDataException("The web surface source is not configured or its static entry point is missing.");
                }
                if (_webSurfaceService is null)
                {
                    viewModel.ReportSurface("unavailable", "This Shell does not provide the Web Surface host capability.", false);
                }
                else
                {
                    webSurfaceSession = _webSurfaceService.CreateSession(CreateExternalWebSurfaceRequest(
                        descriptor,
                        route,
                        source,
                        (request, _) => HandleExternalWebBridgeRequestAsync(descriptor, route, request)));
                    viewModel.SetWebSurfaceSession(webSurfaceSession);
                    view.SetHostedSurface(webSurfaceSession.View);
                    CacheWebTool(
                        descriptor.ToolId,
                        route.RouteId,
                        view,
                        viewModel,
                        webSurfaceSession);
                    ShowCachedWebTool(_cachedWebTools[WebToolKey(descriptor.ToolId, route.RouteId)]);
                    return;
                }
            }
            catch (Exception ex)
            {
                webSurfaceSession?.Dispose();
                webSurfaceSession = null;
                viewModel.ReportSurface("failed", ex.GetBaseException().Message,
                    ex.GetBaseException() is not (InvalidDataException or FileNotFoundException));
            }
        }
        else if (descriptor.ToolType == "dotnet-surface")
        {
            try
            {
                var loadedSurface = await CreateExternalDotnetSurfaceAsync(descriptor, route);
                viewModel.SetOwnedSurface(loadedSurface);
                view.SetManagedSurface(loadedSurface.Control);
            }
            catch (Exception ex)
            {
                viewModel.ReportSurface("failed", ex.GetBaseException().Message,
                    ex.GetBaseException() is not (InvalidDataException or FileNotFoundException));
            }
        }
        else if (descriptor.ToolType is "native-tool" or "headless-tool")
        {
            viewModel.ReportSurface("ready", "External runtime contract loaded.");
        }

        if (!_workspaceIdentity.IsCurrent(identity))
        {
            viewModel.Dispose();
            return;
        }

        SetOwnedContent(_contentHost, view);
        SetStatus($"Opened {descriptor.Title} from {descriptor.SourceDirectory}.");
        await Task.CompletedTask;
    }

    private async Task<DotnetSurfaceLoader.LoadedSurface> CreateExternalDotnetSurfaceAsync(
        HostProto.ToolDescriptor descriptor,
        HostProto.ToolRoute route)
    {
        if (string.IsNullOrWhiteSpace(route.Assembly) || !File.Exists(route.Assembly))
        {
            throw new FileNotFoundException("Dotnet surface assembly was not found.", route.Assembly);
        }
        if (string.IsNullOrWhiteSpace(route.Type))
        {
            throw new InvalidDataException("Dotnet surface type is required.");
        }

        var dataDirectory = ResolveExternalToolDataDirectory(descriptor.ToolId);

        // Track every event subscription created by this surface so unloading the surface
        // detaches all delegates from _runnerEvents and lets the collectible ALC unload cleanly.
        var subscriptionScope = new SurfaceSubscriptionScope();

        // Load into a collectible, shadow-copied AssemblyLoadContext so the surface can be unloaded
        // on refresh or removal without leaking assemblies into the default context.
        var context = new MptAvaloniaSurfaceContext(
            descriptor.ToolId,
            route.RouteId,
            dataDirectory,
            _appearance.CurrentTheme,
            async (commandId, args, cancellationToken) =>
            {
                var invocationId = Guid.NewGuid().ToString("N");
                var result = await ExecuteRuntimeCommandAsync(
                    commandId,
                    args,
                    invocationId,
                    cancellationToken);
                return ToSurfaceCommandExecutionResult(invocationId, commandId, result);
            },
            (toolId, targetRouteId, _) => ShowToolPageAsync(toolId, targetRouteId),
            new ScopedServiceUnitClient(_serviceManagerAdmin, descriptor.ToolId),
            entry => SetStatus($"[{entry.Level}] {entry.Message}"),
            callback => SubscribeSurfaceEvents(descriptor.OwnerModuleId, callback, subscriptionScope))
        {
            OpenShortcutSettingsAsync = owner => OpenShortcutsForToolAsync(owner),
            OpenModuleSettingsAsync = moduleId => ShowModuleSettingsPageAsync(
                string.IsNullOrWhiteSpace(moduleId) ? descriptor.OwnerModuleId : moduleId),
            ExecuteCommandWithInvocationAsync = async (invocationId, commandId, args, cancellationToken) =>
            {
                var result = await ExecuteRuntimeCommandAsync(commandId, args, invocationId, cancellationToken);
                return ToSurfaceCommandExecutionResult(invocationId, commandId, result);
            },
            ScanConnectionCodeAsync = _scanConnectionCodeAsync,
            OpenFileAsync = _openNativeFileAsync,
            AuthorizeCloudAccountAsync = _authorizeCloudAccountAsync ?? (OperatingSystem.IsWindows() ? DesktopCloudLogin.AuthorizeAsync : null),
            WebSurfaces = _webSurfaceService
       };
       try
       {
           if (_devSource.SyncOnRefresh)
           {
                var outcome = await _devSource.SyncForToolAsync(descriptor.ToolId, enabledOnly: true);
               if (outcome.UpdatedFiles > 0)
                {
                    SetStatus($"Synced {outcome.UpdatedFiles} file(s) from developer sources for {descriptor.ToolId}.");
                }
            }
        }
        catch (Exception devSourceEx)
        {
            SetStatus($"Developer source sync skipped: {devSourceEx.Message}");
        }
        // Surface factories construct Avalonia controls and bindings, which must belong to the UI thread.
        try
        {
            return await global::Avalonia.Threading.Dispatcher.UIThread.InvokeAsync(
                () => _dotnetSurfaceLoader.Load(descriptor, route, context, subscriptionScope));
        }
        catch
        {
            subscriptionScope.Dispose();
            throw;
        }
    }

    internal static CommandExecutionResult ToSurfaceCommandExecutionResult(
        string invocationId,
        string commandId,
        CommandExecutionStatus result)
    {
        var success = result.State is "succeeded" or "success" or "ready";
        return new CommandExecutionResult(
            invocationId,
            commandId,
            result.State,
            success,
            string.IsNullOrWhiteSpace(result.Output) ? result.Message : result.Output,
            success ? null : new MptRuntimeError("command.failed", result.Message));
    }

    private IDisposable SubscribeSurfaceEvents(
        string sourceId,
        Action<MptSurfaceEvent> callback,
        SurfaceSubscriptionScope scope)
    {
        Action<HostProto.HostEvent> bridge = evt =>
        {
            if (!string.Equals(evt.SourceId, sourceId, StringComparison.OrdinalIgnoreCase))
            {
                return;
            }

            var payload = JsonStructMapper.ToJsonObject(evt.Payload);
            payload["shellBridgeReceivedUtc"] = DateTimeOffset.UtcNow.ToString("O");
            callback(new MptSurfaceEvent(
                evt.Seq,
                evt.SourceId,
                evt.Type,
                evt.Time.ToDateTimeOffset(),
                payload));
        };

        CallbackDisposable? subscription = null;
        subscription = new CallbackDisposable(() =>
        {
            _runnerEvents.HostEventReceived -= bridge;
            scope.Untrack(subscription!);
        });

        _runnerEvents.HostEventReceived += bridge;
        if (!scope.TryTrack(subscription))
        {
            subscription.Dispose();
        }

        return subscription;
    }

    private sealed class SurfaceSubscriptionScope : IDisposable
    {
        private readonly object _gate = new();
        private readonly HashSet<IDisposable> _subscriptions = new(ReferenceEqualityComparer.Instance);
        private bool _disposed;

        public bool TryTrack(IDisposable subscription)
        {
            lock (_gate)
            {
                if (_disposed)
                {
                    return false;
                }

                _subscriptions.Add(subscription);
                return true;
            }
        }

        public void Untrack(IDisposable subscription)
        {
            lock (_gate)
            {
                _subscriptions.Remove(subscription);
            }
        }

        public void Dispose()
        {
            IDisposable[] toDispose;
            lock (_gate)
            {
                if (_disposed)
                {
                    return;
                }

                _disposed = true;
                toDispose = [.. _subscriptions];
                _subscriptions.Clear();
            }

            foreach (var subscription in toDispose)
            {
                try { subscription.Dispose(); } catch { }
            }
        }
    }

    private sealed class CallbackDisposable(Action callback) : IDisposable
    {
        private Action? _callback = callback;

        public void Dispose() => Interlocked.Exchange(ref _callback, null)?.Invoke();
    }

    private static Uri? ResolveExternalSurfaceUri(HostProto.ToolDescriptor descriptor, HostProto.ToolRoute route)
    {
        var settings = LoadExternalToolSettings(descriptor);
        var sourceValue = ExpandExternalToolSettings(route.Source, settings);
        if (!string.IsNullOrWhiteSpace(sourceValue))
        {
            if (!Uri.TryCreate(sourceValue, UriKind.Absolute, out var source) ||
                source.Scheme is not ("http" or "https") ||
                !string.IsNullOrEmpty(source.UserInfo))
            {
                throw new InvalidDataException($"Tool '{descriptor.ToolId}' panel URL must be an absolute HTTP(S) URL.");
            }
            return source;
        }
        var staticRoot = ExpandExternalToolSettings(route.StaticRoot, settings);
        if (!string.IsNullOrWhiteSpace(staticRoot))
        {
            var path = Directory.Exists(staticRoot)
                ? Path.Combine(staticRoot, "index.html")
                : staticRoot;
            if (File.Exists(path))
            {
                return new Uri(Path.GetFullPath(path));
            }
        }
        return null;
    }

    private static IReadOnlyList<Uri> ResolveExternalAllowedOrigins(
        HostProto.ToolDescriptor descriptor,
        HostProto.ToolRoute route)
    {
        var settings = LoadExternalToolSettings(descriptor);
        var origins = new List<Uri>();
        foreach (var value in route.AllowedOrigins)
        {
            var expanded = ExpandExternalToolSettings(value, settings);
            if (!Uri.TryCreate(expanded, UriKind.Absolute, out var origin) ||
                (origin.Scheme is not ("http" or "https") && !origin.IsFile) ||
                !string.IsNullOrEmpty(origin.UserInfo))
            {
                throw new InvalidDataException($"Tool '{descriptor.ToolId}' declares an invalid allowed web origin.");
            }
            origins.Add(origin);
        }
        return origins;
    }

    private static IReadOnlyDictionary<string, string> LoadExternalToolSettings(HostProto.ToolDescriptor descriptor)
    {
        var path = descriptor.Settings?.ValuesPath;
        if (string.IsNullOrWhiteSpace(path) || !File.Exists(path) || JsonNode.Parse(File.ReadAllText(path)) is not JsonObject values)
        {
            return new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        }
        return values
            .Where(item => item.Value is JsonValue)
            .ToDictionary(
                item => item.Key,
                item => item.Value is JsonValue value && value.TryGetValue<string>(out var text)
                    ? text
                    : item.Value!.ToJsonString(),
                StringComparer.OrdinalIgnoreCase);
    }

    private static string ExpandExternalToolSettings(string value, IReadOnlyDictionary<string, string> settings)
    {
        return ExternalToolSettingToken.Replace(value ?? "", match =>
        {
            var name = match.Groups["name"].Value;
            if (!settings.TryGetValue(name, out var settingValue) || string.IsNullOrWhiteSpace(settingValue))
            {
                throw new InvalidDataException($"Required tool setting '{name}' is missing. Open Settings and configure it first.");
            }
            return settingValue;
        });
    }

    private static Task LaunchExternalAsync(string source)
    {
        Process.Start(new ProcessStartInfo(source) { UseShellExecute = true });
        return Task.CompletedTask;
    }

    private async Task<string> InvokeExternalToolCommandAsync(
        HostProto.ToolDescriptor descriptor,
        HostProto.ToolRoute route,
        HostProto.ToolCommand command,
        CancellationToken cancellationToken)
    {
        if (command.Id.EndsWith(".open-external", StringComparison.OrdinalIgnoreCase))
        {
            var source = ResolveExternalSurfaceUri(descriptor, route) ?? throw new InvalidDataException("The external URL is not configured.");
            Process.Start(new ProcessStartInfo(source.AbsoluteUri) { UseShellExecute = true });
            return "Opened in the default browser.";
        }

        if (descriptor.Runtime is not null &&
            !string.IsNullOrWhiteSpace(descriptor.Runtime.Endpoint) &&
            !string.IsNullOrWhiteSpace(command.Path))
        {
            var settings = LoadExternalToolSettings(descriptor);
            var runtimeEndpoint = ExpandExternalToolSettings(descriptor.Runtime.Endpoint, settings);
            if (!Uri.TryCreate(runtimeEndpoint, UriKind.Absolute, out var runtimeUri) ||
                runtimeUri.Scheme is not ("http" or "https") ||
                !string.IsNullOrEmpty(runtimeUri.UserInfo))
            {
                throw new InvalidDataException($"Tool '{descriptor.ToolId}' API endpoint must be an absolute HTTP(S) URL.");
            }
            var endpoint = runtimeUri.AbsoluteUri.TrimEnd('/') + "/" + command.Path.TrimStart('/');
            using var request = new HttpRequestMessage(
                new HttpMethod(string.IsNullOrWhiteSpace(command.Method) ? "POST" : command.Method),
                endpoint);
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(TimeSpan.FromMilliseconds(Math.Max(100, descriptor.Runtime.TimeoutMs)));
            using var response = await ExternalToolHttpClient.SendAsync(request, timeout.Token);
            var body = await response.Content.ReadAsStringAsync(timeout.Token);
            response.EnsureSuccessStatusCode();
            return string.IsNullOrWhiteSpace(body)
                ? $"{command.Title} completed ({(int)response.StatusCode})."
                : body;
        }

        var result = await ExecuteRuntimeCommandAsync(command.Id, new JsonObject(), cancellationToken: cancellationToken);
        if (result.State is not ("succeeded" or "success" or "ready"))
        {
            throw new InvalidOperationException(result.Message);
        }
        return result.Message;
    }
}
