using System.Runtime.CompilerServices;
using System.Text.Json.Nodes;
using Google.Protobuf.WellKnownTypes;
using Grpc.Core;
using Grpc.Net.Client;
using MyPowerTools.Ipc;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Protocol;
using HostProto = MyPowerTools.Protocol.HostControl.V1;

namespace MyPowerTools.HostControl;

public sealed class HostControlClient : IDisposable
{
    private readonly GrpcChannel? _channel;
    private readonly HostProto.HostControl.HostControlClient _client;

    // An embedded host (Android) uses the same generated protocol and service handlers.
    // Desktop endpoint construction and its authentication remain unchanged.
    public static CallInvoker? EmbeddedInvoker { get; set; }

    private HostControlClient(CallInvoker invoker)
    {
        _client = new HostProto.HostControl.HostControlClient(invoker);
    }

    private HostControlClient(GrpcChannel channel, string? authToken)
    {
        _channel = channel;
        var invoker = IpcChannelFactory.AuthenticatedInvoker(channel, HostControlAuthTokenStore.HeaderName, authToken);
        _client = new HostProto.HostControl.HostControlClient(invoker);
    }

    private HostControlClient(GrpcChannel channel, Func<string?> authTokenProvider)
    {
        _channel = channel;
        var invoker = IpcChannelFactory.AuthenticatedInvoker(channel, HostControlAuthTokenStore.HeaderName, authTokenProvider);
        _client = new HostProto.HostControl.HostControlClient(invoker);
    }

    public static HostControlClient ForDefaultEndpoint()
    {
        if (EmbeddedInvoker is { } embedded) return new HostControlClient(embedded);
        return ForEndpoint(IpcEndpoint.RunnerDefault(PlatformId.Current()));
    }

    public static HostControlClient ForEndpoint(IpcEndpoint endpoint)
    {
        return ForEndpoint(endpoint, () => HostControlAuthTokenStore.TryReadToken());
    }

    public static HostControlClient ForEndpoint(IpcEndpoint endpoint, Func<string?> authTokenProvider)
    {
        ArgumentNullException.ThrowIfNull(authTokenProvider);
        var channel = IpcChannelFactory.ForEndpoint(endpoint);
        return new HostControlClient(channel, authTokenProvider);
    }

    public static HostControlClient ForEndpoint(IpcEndpoint endpoint, string? authToken)
    {
        var channel = IpcChannelFactory.ForEndpoint(endpoint);
        return new HostControlClient(channel, authToken);
    }

    private static DateTime DefaultDeadline(int timeoutSeconds = 15) => DateTime.UtcNow.AddSeconds(timeoutSeconds);

    public async Task<HostProto.PingResponse> PingAsync(CancellationToken cancellationToken = default)
    {
        return await _client.PingAsync(new HostProto.PingRequest { ClientId = Environment.MachineName }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.DashboardSnapshot> GetDashboardSnapshotAsync(CancellationToken cancellationToken = default)
    {
        return await _client.GetDashboardSnapshotAsync(new HostProto.DashboardSnapshotRequest { Locale = "" }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    /// <summary>
    /// Dashboard snapshot with an explicit deadline. The Runner refreshes every enabled
    /// module's health serially before answering, so on a machine where module services
    /// are unreachable (for example a headless CI runner) the call legitimately takes
    /// longer than the interactive default.
    /// </summary>
    public async Task<HostProto.DashboardSnapshot> GetDashboardSnapshotAsync(TimeSpan timeout, CancellationToken cancellationToken = default)
    {
        return await _client.GetDashboardSnapshotAsync(new HostProto.DashboardSnapshotRequest { Locale = "" }, deadline: DateTime.UtcNow.Add(timeout), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListToolsResponse> ListToolsAsync(bool includeDisabled = false, CancellationToken cancellationToken = default)
    {
        return await _client.ListToolsAsync(new HostProto.ListToolsRequest { IncludeDisabled = includeDisabled }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ToolDescriptor> GetToolAsync(string toolId, CancellationToken cancellationToken = default)
    {
        return await _client.GetToolAsync(new HostProto.GetToolRequest { ToolId = toolId }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListToolsResponse> RefreshToolsAsync(CancellationToken cancellationToken = default)
    {
        return await _client.RefreshToolsAsync(new HostProto.RefreshToolsRequest(), deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.PublishToolEventResponse> PublishToolEventAsync(
        string toolId,
        string topic,
        string payloadJson,
        CancellationToken cancellationToken = default)
    {
        return await _client.PublishToolEventAsync(new HostProto.PublishToolEventRequest
        {
            ToolId = toolId,
            Topic = topic,
            PayloadJson = payloadJson
        }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListModulesResponse> ListModulesAsync(CancellationToken cancellationToken = default)
    {
        return await _client.ListModulesAsync(new HostProto.ListModulesRequest { IncludeDisabled = true }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListPackagesResponse> ListPackagesAsync(CancellationToken cancellationToken = default)
    {
        return await _client.ListPackagesAsync(new HostProto.ListPackagesRequest { IncludeDisabled = true }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.PackageOperationResult> InstallPackageAsync(string sourceDirectory, CancellationToken cancellationToken = default)
    {
        return await _client.InstallPackageAsync(new HostProto.InstallPackageRequest { SourceDirectory = sourceDirectory }, deadline: DefaultDeadline(30), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.PackageOperationResult> RepairPackageAsync(string packageId, CancellationToken cancellationToken = default)
    {
        return await _client.RepairPackageAsync(new HostProto.PackageOperationRequest { PackageId = packageId }, deadline: DefaultDeadline(30), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.PackageOperationResult> UninstallPackageAsync(string packageId, CancellationToken cancellationToken = default)
    {
        return await _client.UninstallPackageAsync(new HostProto.PackageOperationRequest { PackageId = packageId }, deadline: DefaultDeadline(30), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.PackageOperationResult> RollbackPackageAsync(string packageId, CancellationToken cancellationToken = default)
    {
        return await _client.RollbackPackageAsync(new HostProto.PackageOperationRequest { PackageId = packageId }, deadline: DefaultDeadline(30), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.RuntimeDiagnostics> GetRuntimeDiagnosticsAsync(CancellationToken cancellationToken = default)
    {
        return await _client.GetRuntimeDiagnosticsAsync(new HostProto.RuntimeDiagnosticsRequest(), deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.RuntimeProcessRestartResult> RestartRuntimeProcessAsync(string transportKind, string poolKey, CancellationToken cancellationToken = default)
    {
        return await _client.RestartRuntimeProcessAsync(new HostProto.RestartRuntimeProcessRequest
        {
            TransportKind = transportKind,
            PoolKey = poolKey
        }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.RuntimeProcessPolicyResult> SetRuntimeProcessRestartPolicyAsync(string transportKind, string poolKey, bool paused, string reason = "", CancellationToken cancellationToken = default, string source = "client", DateTimeOffset? expiresAt = null)
    {
        var request = new HostProto.SetRuntimeProcessRestartPolicyRequest
        {
            TransportKind = transportKind,
            PoolKey = poolKey,
            Paused = paused,
            Reason = reason,
            Source = source
        };
        if (expiresAt is not null)
        {
            request.ExpiresAt = Google.Protobuf.WellKnownTypes.Timestamp.FromDateTimeOffset(expiresAt.Value.ToUniversalTime());
        }

        return await _client.SetRuntimeProcessRestartPolicyAsync(request, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ModuleDetail> GetModuleDetailAsync(string moduleId, CancellationToken cancellationToken = default)
    {
        return await _client.GetModuleDetailAsync(new HostProto.GetModuleDetailRequest { ModuleId = moduleId }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ModuleDetail> SetModuleEnabledAsync(string moduleId, bool enabled, CancellationToken cancellationToken = default)
    {
        return await _client.SetModuleEnabledAsync(new HostProto.SetModuleEnabledRequest { ModuleId = moduleId, Enabled = enabled }, deadline: DefaultDeadline(60), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListCommandsResponse> ListCommandsAsync(string query = "", CancellationToken cancellationToken = default)
    {
        return await _client.ListCommandsAsync(new HostProto.ListCommandsRequest { Query = query, IncludeDynamic = true }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.CommandExecutionResponse> ExecuteCommandAsync(string commandId, CancellationToken cancellationToken = default)
    {
        return await ExecuteCommandAsync(commandId, new JsonObject(), cancellationToken);
    }

    public async Task<HostProto.CommandExecutionResponse> ExecuteCommandAsync(string commandId, JsonObject args, CancellationToken cancellationToken = default)
    {
        return await ExecuteCommandAsync(Guid.NewGuid().ToString("N"), commandId, args, cancellationToken);
    }

    public async Task<HostProto.CommandExecutionResponse> ExecuteCommandAsync(string invocationId, string commandId, JsonObject args, CancellationToken cancellationToken = default)
    {
        // The Runner owns each command's deadline. A second client cap cancels valid long transfers.
        return await _client.ExecuteCommandAsync(new HostProto.ExecuteCommandRequest
        {
            CommandId = commandId,
            InvocationId = invocationId,
            Args = JsonStructMapper.ToStruct(args)
        }, cancellationToken: cancellationToken);
    }

    public async IAsyncEnumerable<HostProto.CommandExecutionEvent> ExecuteCommandStreamAsync(string invocationId, string commandId, JsonObject args, [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        using var call = _client.ExecuteCommandStream(new HostProto.ExecuteCommandRequest
        {
            CommandId = commandId,
            InvocationId = invocationId,
            Args = JsonStructMapper.ToStruct(args)
        }, cancellationToken: cancellationToken);
        while (await call.ResponseStream.MoveNext(cancellationToken))
        {
            yield return call.ResponseStream.Current;
        }
    }

    public async Task<HostProto.CancelCommandResponse> CancelCommandAsync(string invocationId, CancellationToken cancellationToken = default)
    {
        return await _client.CancelCommandAsync(new HostProto.CancelCommandRequest { InvocationId = invocationId }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListBrokerAuditResponse> ListBrokerAuditAsync(int limit = 20, string moduleId = "", string actionId = "", CancellationToken cancellationToken = default)
    {
        return await _client.ListBrokerAuditAsync(new HostProto.ListBrokerAuditRequest
        {
            ModuleId = moduleId,
            ActionId = actionId,
            Limit = (uint)Math.Max(1, limit)
        }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListNotificationsResponse> ListNotificationsAsync(int limit = 50, string moduleId = "", CancellationToken cancellationToken = default)
    {
        return await ListNotificationsAsync(limit, moduleId, HostProto.NotificationReadFilter.All, cancellationToken);
    }

    public async Task<HostProto.ListNotificationsResponse> ListNotificationsAsync(
        int limit,
        string moduleId,
        HostProto.NotificationReadFilter readFilter,
        CancellationToken cancellationToken = default)
    {
        return await _client.ListNotificationsAsync(new HostProto.ListNotificationsRequest
        {
            ModuleId = moduleId,
            Limit = (uint)Math.Max(1, limit),
            ReadFilter = readFilter
        }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.ListNotificationsResponse> QueryNotificationsAsync(
        int limit = 50,
        string moduleId = "",
        HostProto.NotificationReadFilter readFilter = HostProto.NotificationReadFilter.All,
        DateTimeOffset? since = null,
        DateTimeOffset? until = null,
        string level = "",
        CancellationToken cancellationToken = default)
    {
        var request = new HostProto.ListNotificationsRequest
        {
            ModuleId = moduleId, Limit = (uint)Math.Clamp(limit, 1, 200),
            ReadFilter = readFilter, Level = level
        };
        if (since is { } lower) request.Since = Google.Protobuf.WellKnownTypes.Timestamp.FromDateTimeOffset(lower);
        if (until is { } upper) request.Until = Google.Protobuf.WellKnownTypes.Timestamp.FromDateTimeOffset(upper);
        return await _client.ListNotificationsAsync(request, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.SetNotificationReadStateResponse> SetNotificationReadStateAsync(
        string notificationId,
        bool isRead,
        CancellationToken cancellationToken = default)
    {
        return await _client.SetNotificationReadStateAsync(new HostProto.SetNotificationReadStateRequest
        {
            NotificationId = notificationId,
            IsRead = isRead
        }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public Task<HostProto.SetNotificationReadStateResponse> MarkNotificationReadAsync(
        string notificationId,
        CancellationToken cancellationToken = default)
    {
        return SetNotificationReadStateAsync(notificationId, true, cancellationToken);
    }

    public async Task<HostProto.SettingsSnapshot> GetSettingsAsync(string moduleId, CancellationToken cancellationToken = default)
    {
        return await _client.GetSettingsAsync(new HostProto.GetSettingsRequest { ModuleId = moduleId }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.SettingsSchema> GetSettingsSchemaAsync(string moduleId, CancellationToken cancellationToken = default)
    {
        return await _client.GetSettingsSchemaAsync(new HostProto.GetSettingsSchemaRequest { ModuleId = moduleId }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<HostProto.SettingsSnapshot> UpdateSettingsAsync(string moduleId, ulong expectedRevision, Struct patch, CancellationToken cancellationToken = default)
    {
        return await _client.UpdateSettingsAsync(new HostProto.UpdateSettingsRequest
        {
            ModuleId = moduleId,
            ExpectedRevision = expectedRevision,
            Patch = patch
        }, deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public async Task<IReadOnlyList<HostProto.LogEntry>> TailLogsAsync(string moduleId, CancellationToken cancellationToken = default)
    {
        using var call = _client.TailLogs(new HostProto.TailLogsRequest { ModuleId = moduleId }, cancellationToken: cancellationToken);
        var entries = new List<HostProto.LogEntry>();
        while (await call.ResponseStream.MoveNext(cancellationToken))
        {
            entries.Add(call.ResponseStream.Current);
        }

        return entries;
    }

    public async IAsyncEnumerable<HostProto.HostEvent> SubscribeHostEventsAsync(ulong lastEventSeq, [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        using var call = _client.SubscribeHostEvents(new HostProto.HostEventsRequest { LastEventSeq = lastEventSeq }, cancellationToken: cancellationToken);
        while (await call.ResponseStream.MoveNext(cancellationToken))
        {
            yield return call.ResponseStream.Current;
        }
    }

    public async Task QuitRunnerAsync(CancellationToken cancellationToken = default)
    {
        await _client.QuitRunnerAsync(new HostProto.QuitRunnerRequest(), deadline: DefaultDeadline(), cancellationToken: cancellationToken);
    }

    public void Dispose()
    {
        _channel?.Dispose();
    }
}
