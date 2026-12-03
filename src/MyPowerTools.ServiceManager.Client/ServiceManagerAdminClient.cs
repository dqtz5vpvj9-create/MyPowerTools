using System.Runtime.CompilerServices;
using Grpc.Core;
using Grpc.Core.Interceptors;
using Grpc.Net.Client;
using MyPowerTools.Abstractions;
using MyPowerTools.Ipc;
using MyPowerTools.Platform.Abstractions;
using SM = MyPowerTools.Protocol.ServiceManager.V1;

namespace MyPowerTools.ServiceManager.Client;

/// <summary>
/// Cross-tool administration client for the ServiceManager process. Used by the unified
/// <c>System &gt; Services</c> page. Tool Surfaces do NOT use this; they receive a scoped
/// <see cref="IServiceUnitClient"/> injected by the host, which carries only their tool's
/// identity and never the raw admin token.
///
/// Supports crash-consistent auto-resurrection when configured with an <c>ensureStarted</c>
/// delegate: a broken or missing ServiceManager triggers a single-flight restart + channel
/// rebuild and one transparent retry across both admin and scoped clients.
/// </summary>
public sealed class ServiceManagerAdminClient : IDisposable
{
    /// <summary>Auth header for the ServiceManager process (distinct from HostControl's).</summary>
    public const string AuthHeaderName = "x-mpt-servicemanager-token";

    /// <summary>Caller-tool header injected by scoped clients so the server enforces scope.</summary>
    public const string CallerToolHeader = "x-mpt-caller-tool";

    /// <summary>Env var overriding the data root for ServiceManager token discovery.</summary>
    public const string DataRootEnvironmentVariable = "MPT_DATA_ROOT";

    /// <summary>Optional endpoint address override used by isolated installs and test instances.</summary>
    public const string EndpointEnvironmentVariable = "MPT_SERVICEMANAGER_ENDPOINT";

    private static readonly TimeSpan DefaultConnectTimeout = TimeSpan.FromMilliseconds(2500);

    private static readonly AuthTokenStore TokenStore =
        new(DataRootEnvironmentVariable, Path.Combine("state", "servicemanager.token"));

    private readonly ChannelLease _lease;
    private readonly bool _ownsLease;
    private readonly string? _scopeToolId;

    private ServiceManagerAdminClient(
        ChannelLease lease,
        bool ownsLease,
        string? scopeToolId = null)
    {
        _lease = lease;
        _ownsLease = ownsLease;
        _scopeToolId = scopeToolId;
    }

    public static ServiceManagerAdminClient ForDefaultEndpoint()
        => ForDefaultEndpoint(ensureStarted: null);

    public static ServiceManagerAdminClient ForDefaultEndpoint(Func<CancellationToken, Task<bool>>? ensureStarted)
    {
        var endpoint = ServiceManagerProcessLauncher.ResolveEndpoint();
        return ForEndpoint(endpoint, () => TokenStore.TryReadToken(), ensureStarted);
    }

    public static ServiceManagerAdminClient ForEndpoint(IpcEndpoint endpoint)
        => ForEndpoint(endpoint, () => TokenStore.TryReadToken(), ensureStarted: null);

    public static ServiceManagerAdminClient ForEndpoint(IpcEndpoint endpoint, Func<string?> authTokenProvider)
        => ForEndpoint(endpoint, authTokenProvider, ensureStarted: null);

    public static ServiceManagerAdminClient ForEndpoint(
        IpcEndpoint endpoint,
        Func<string?> authTokenProvider,
        Func<CancellationToken, Task<bool>>? ensureStarted,
        TimeSpan? connectTimeout = null)
    {
        ArgumentNullException.ThrowIfNull(authTokenProvider);
        var lease = new ChannelLease(
            endpoint,
            authTokenProvider,
            ensureStarted,
            connectTimeout ?? DefaultConnectTimeout);
        return new ServiceManagerAdminClient(lease, ownsLease: true);
    }

    public static ServiceManagerAdminClient ForEndpoint(IpcEndpoint endpoint, string? authToken)
        => ForEndpoint(endpoint, authToken, ensureStarted: null);

    public static ServiceManagerAdminClient ForEndpoint(
        IpcEndpoint endpoint,
        string? authToken,
        Func<CancellationToken, Task<bool>>? ensureStarted,
        TimeSpan? connectTimeout = null)
    {
        Func<string?>? provider = string.IsNullOrWhiteSpace(authToken) ? null : () => authToken;
        var lease = new ChannelLease(
            endpoint,
            provider,
            ensureStarted,
            connectTimeout ?? DefaultConnectTimeout);
        return new ServiceManagerAdminClient(lease, ownsLease: true);
    }

    /// <summary>
    /// Returns a new client sharing this client's channel lease, auth token provider, and
    /// auto-resurrection gate while injecting the caller-tool header so the server enforces
    /// scope. Disposing a scoped client does not dispose the shared channel lease.
    /// </summary>
    public ServiceManagerAdminClient WithScope(string toolId)
    {
        return new ServiceManagerAdminClient(_lease, ownsLease: false, scopeToolId: toolId);
    }

    /// <summary>Token store shared with the ServiceManager host so both sides read the same material.</summary>
    public static AuthTokenStore SharedTokenStore => TokenStore;

    private static DateTime DefaultDeadline(int timeoutSeconds = 15) => DateTime.UtcNow.AddSeconds(timeoutSeconds);

    private SM.ServiceManager.ServiceManagerClient CreateClient(GrpcChannel channel)
    {
        var invoker = IpcChannelFactory.AuthenticatedInvoker(channel, AuthHeaderName, _lease.AuthTokenProvider);
        if (!string.IsNullOrEmpty(_scopeToolId))
        {
            invoker = invoker.Intercept(new CallerToolHeaderInterceptor(CallerToolHeader, _scopeToolId));
        }

        return new SM.ServiceManager.ServiceManagerClient(invoker);
    }

    private async Task<TResult> ExecuteWithRecoveryAsync<TResult>(
        Func<SM.ServiceManager.ServiceManagerClient, Task<TResult>> operation,
        CancellationToken cancellationToken)
    {
        var (channel, generation) = _lease.GetSnapshot();
        try
        {
            return await operation(CreateClient(channel)).ConfigureAwait(false);
        }
        catch (RpcException ex) when (IsRecoverable(ex, cancellationToken))
        {
            if (!await _lease.TryRecoverAsync(generation, cancellationToken).ConfigureAwait(false))
            {
                throw;
            }

            var (recoveredChannel, _) = _lease.GetSnapshot();
            return await operation(CreateClient(recoveredChannel)).ConfigureAwait(false);
        }
    }

    private bool IsRecoverable(RpcException ex, CancellationToken cancellationToken)
    {
        if (cancellationToken.IsCancellationRequested || !_lease.CanRecover)
        {
            return false;
        }

        return ex.StatusCode is
            StatusCode.Unavailable or
            StatusCode.Internal or
            StatusCode.DeadlineExceeded or
            StatusCode.Cancelled or
            StatusCode.Unauthenticated;
    }

    public Task<SM.ListUnitsResponse> ListUnitsAsync(
        string? toolId = null,
        SM.UnitState stateFilter = SM.UnitState.Unspecified,
        CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync(
            async client => await client.ListUnitsAsync(new SM.ListUnitsRequest
            {
                ToolId = toolId ?? "",
                State = stateFilter
            }, deadline: DefaultDeadline(), cancellationToken: cancellationToken).ConfigureAwait(false),
            cancellationToken);
    }

    public Task<SM.UnitSnapshot> GetUnitAsync(string unitId, CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync(
            async client => await client.GetUnitAsync(
                new SM.GetUnitRequest { UnitId = unitId },
                deadline: DefaultDeadline(),
                cancellationToken: cancellationToken).ConfigureAwait(false),
            cancellationToken);
    }

    public Task<SM.UnitSnapshot> StartAsync(string unitId, CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync(
            async client => await client.StartAsync(
                new SM.UnitOpRequest { UnitId = unitId },
                deadline: DefaultDeadline(),
                cancellationToken: cancellationToken).ConfigureAwait(false),
            cancellationToken);
    }

    public Task<SM.UnitSnapshot> StopAsync(string unitId, CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync(
            async client => await client.StopAsync(
                new SM.UnitOpRequest { UnitId = unitId },
                deadline: DefaultDeadline(),
                cancellationToken: cancellationToken).ConfigureAwait(false),
            cancellationToken);
    }

    public Task<SM.UnitSnapshot> RestartAsync(string unitId, CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync(
            async client => await client.RestartAsync(
                new SM.UnitOpRequest { UnitId = unitId },
                deadline: DefaultDeadline(),
                cancellationToken: cancellationToken).ConfigureAwait(false),
            cancellationToken);
    }

    public Task<SM.ReloadResponse> ReloadAsync(CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync(
            async client => await client.ReloadAsync(
                new SM.ReloadRequest(),
                deadline: DefaultDeadline(),
                cancellationToken: cancellationToken).ConfigureAwait(false),
            cancellationToken);
    }

    /// <summary>
    /// Requests a graceful ServiceManager shutdown. Units are left running for re-adoption.
    /// Does not trigger auto-resurrection on failure.
    /// </summary>
    public async Task<bool> ShutdownAsync(CancellationToken cancellationToken = default)
    {
        var (channel, _) = _lease.GetSnapshot();
        var resp = await CreateClient(channel).ShutdownAsync(
            new SM.ShutdownRequest(),
            deadline: DefaultDeadline(),
            cancellationToken: cancellationToken).ConfigureAwait(false);
        return resp.Ok;
    }

    public Task<IReadOnlyList<SM.LogEntry>> TailLogsAsync(
        string unitId,
        uint tailLines = 200,
        CancellationToken cancellationToken = default)
    {
        return ExecuteWithRecoveryAsync<IReadOnlyList<SM.LogEntry>>(
            async client =>
            {
                using var call = client.TailLogs(
                    new SM.TailLogsRequest { UnitId = unitId, TailLines = tailLines },
                    cancellationToken: cancellationToken);
                var entries = new List<SM.LogEntry>();
                while (await call.ResponseStream.MoveNext(cancellationToken).ConfigureAwait(false))
                {
                    entries.Add(call.ResponseStream.Current);
                }

                return entries;
            },
            cancellationToken);
    }

    public async IAsyncEnumerable<SM.UnitEvent> SubscribeUnitEventsAsync(
        ulong lastEventSeq,
        string? unitId = null,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        var (channel, _) = _lease.GetSnapshot();
        using var call = CreateClient(channel).SubscribeUnitEvents(new SM.SubscribeUnitEventsRequest
        {
            LastEventSeq = lastEventSeq,
            UnitId = unitId ?? ""
        }, cancellationToken: cancellationToken);

        while (await call.ResponseStream.MoveNext(cancellationToken).ConfigureAwait(false))
        {
            yield return call.ResponseStream.Current;
        }
    }

    public void Dispose()
    {
        if (_ownsLease)
        {
            _lease.Dispose();
        }
    }

    private sealed class ChannelLease : IDisposable
    {
        private readonly IpcEndpoint _endpoint;
        private readonly Func<CancellationToken, Task<bool>>? _ensureStarted;
        private readonly TimeSpan _connectTimeout;
        private readonly SemaphoreSlim _recoveryGate = new(1, 1);
        private readonly object _sync = new();
        private readonly List<GrpcChannel> _retiredChannels = new();
        private GrpcChannel _channel;
        private long _generation;
        private bool _disposed;

        public ChannelLease(
            IpcEndpoint endpoint,
            Func<string?>? authTokenProvider,
            Func<CancellationToken, Task<bool>>? ensureStarted,
            TimeSpan connectTimeout)
        {
            _endpoint = endpoint;
            AuthTokenProvider = authTokenProvider;
            _ensureStarted = ensureStarted;
            _connectTimeout = connectTimeout;
            _channel = IpcChannelFactory.ForEndpoint(_endpoint, _connectTimeout);
        }

        public Func<string?>? AuthTokenProvider { get; }
        public bool CanRecover => _ensureStarted is not null && !_disposed;

        public (GrpcChannel Channel, long Generation) GetSnapshot()
        {
            lock (_sync)
            {
                return (_channel, _generation);
            }
        }

        public async Task<bool> TryRecoverAsync(long failedGeneration, CancellationToken cancellationToken)
        {
            if (_ensureStarted is null || _disposed)
            {
                return false;
            }

            await _recoveryGate.WaitAsync(cancellationToken).ConfigureAwait(false);
            try
            {
                if (_disposed)
                {
                    return false;
                }

                // Another concurrent caller already resurrected ServiceManager and swapped the channel.
                lock (_sync)
                {
                    if (_generation > failedGeneration)
                    {
                        return true;
                    }
                }

                var started = await _ensureStarted(cancellationToken).ConfigureAwait(false);
                if (!started)
                {
                    return false;
                }

                var freshChannel = IpcChannelFactory.ForEndpoint(_endpoint, _connectTimeout);
                lock (_sync)
                {
                    if (_disposed)
                    {
                        freshChannel.Dispose();
                        return false;
                    }

                    _retiredChannels.Add(_channel);
                    _channel = freshChannel;
                    _generation++;
                }

                return true;
            }
            catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
            {
                throw;
            }
            catch
            {
                return false;
            }
            finally
            {
                _recoveryGate.Release();
            }
        }

        public void Dispose()
        {
            lock (_sync)
            {
                if (_disposed)
                {
                    return;
                }

                _disposed = true;
                _channel.Dispose();
                foreach (var retired in _retiredChannels)
                {
                    try { retired.Dispose(); } catch { }
                }

                _retiredChannels.Clear();
            }

            _recoveryGate.Dispose();
        }
    }
}

/// <summary>
/// Client interceptor injecting the caller-tool header on every call so the ServiceManager
/// server can enforce scope (a scoped client may only see/control its own tool's units).
/// </summary>
internal sealed class CallerToolHeaderInterceptor : Interceptor
{
    private readonly string _headerName;
    private readonly string _toolId;

    public CallerToolHeaderInterceptor(string headerName, string toolId)
    {
        _headerName = headerName;
        _toolId = toolId;
    }

    public override AsyncUnaryCall<TResponse> AsyncUnaryCall<TRequest, TResponse>(
        TRequest request,
        ClientInterceptorContext<TRequest, TResponse> context,
        AsyncUnaryCallContinuation<TRequest, TResponse> continuation)
    {
        return continuation(request, WithHeader(context));
    }

    public override AsyncServerStreamingCall<TResponse> AsyncServerStreamingCall<TRequest, TResponse>(
        TRequest request,
        ClientInterceptorContext<TRequest, TResponse> context,
        AsyncServerStreamingCallContinuation<TRequest, TResponse> continuation)
    {
        return continuation(request, WithHeader(context));
    }

    private ClientInterceptorContext<TRequest, TResponse> WithHeader<TRequest, TResponse>(
        ClientInterceptorContext<TRequest, TResponse> context)
        where TRequest : class
        where TResponse : class
    {
        var headers = new Metadata();
        if (context.Options.Headers is not null)
        {
            foreach (var entry in context.Options.Headers)
            {
                headers.Add(entry);
            }
        }

        headers.Add(_headerName, _toolId);
        return new ClientInterceptorContext<TRequest, TResponse>(
            context.Method,
            context.Host,
            context.Options.WithHeaders(headers));
    }
}
