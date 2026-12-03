using System.Net.Sockets;
using System.IO.Pipes;
using Grpc.Core;
using Grpc.Core.Interceptors;
using Grpc.Net.Client;
using MyPowerTools.Platform.Abstractions;

namespace MyPowerTools.Ipc;

/// <summary>
/// Builds authenticated gRPC channels over OS-native IPC transports
/// (Windows named pipe or Unix domain socket). Shared by every MPT host
/// (Runner HostControl, ServiceManager) so the wire/auth shape is uniform.
/// </summary>
public static class IpcChannelFactory
{
    /// <summary>
    /// Creates a channel for the default Runner HostControl endpoint with no auth token.
    /// </summary>
    public static GrpcChannel ForDefaultEndpoint()
    {
        return ForEndpoint(IpcEndpoint.RunnerDefault(PlatformId.Current()));
    }

    /// <summary>
    /// Creates an unauthenticated channel for <paramref name="endpoint"/>.
    /// Callers that need auth should use <see cref="ForEndpoint(IpcEndpoint, string?, string?)"/>.
    /// </summary>
    public static GrpcChannel ForEndpoint(IpcEndpoint endpoint)
    {
        return ForEndpoint(endpoint, headerName: null, authToken: null, connectTimeout: null);
    }

    /// <summary>
    /// Creates an unauthenticated channel for <paramref name="endpoint"/> with a custom connect timeout.
    /// </summary>
    public static GrpcChannel ForEndpoint(IpcEndpoint endpoint, TimeSpan connectTimeout)
    {
        return ForEndpoint(endpoint, headerName: null, authToken: null, connectTimeout: connectTimeout);
    }

    /// <summary>
    /// Creates a channel for <paramref name="endpoint"/>, optionally layering a bearer-token
    /// client interceptor identified by <paramref name="headerName"/>.
    /// </summary>
    public static GrpcChannel ForEndpoint(IpcEndpoint endpoint, string? headerName, string? authToken)
    {
        return ForEndpoint(endpoint, headerName, authToken, connectTimeout: null);
    }

    /// <summary>
    /// Creates a channel for <paramref name="endpoint"/> with an explicit transport connect timeout.
    /// When the local IPC endpoint is absent, connect timeout throws <see cref="TimeoutException"/>
    /// (translated to gRPC <c>Unavailable</c>) instead of cancelling the call token and surfacing
    /// <c>StatusCode.Cancelled</c>.
    /// </summary>
    public static GrpcChannel ForEndpoint(
        IpcEndpoint endpoint,
        string? headerName,
        string? authToken,
        TimeSpan? connectTimeout)
    {
        var effectiveConnectTimeout = connectTimeout is { } t && t > TimeSpan.Zero
            ? t
            : TimeSpan.FromSeconds(10);

        var handler = new SocketsHttpHandler
        {
            ConnectTimeout = effectiveConnectTimeout + TimeSpan.FromSeconds(2),
            ConnectCallback = async (_, cancellationToken) =>
            {
                if (endpoint.Transport == IpcTransport.NamedPipe)
                {
                    var stream = new NamedPipeClientStream(".", endpoint.Address, PipeDirection.InOut, MptNamedPipePolicy.ClientOptions);
                    try
                    {
                        using var connectCts = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
                        connectCts.CancelAfter(effectiveConnectTimeout);
                        try
                        {
                            await stream.ConnectAsync(connectCts.Token);
                        }
                        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
                        {
                            throw new TimeoutException(
                                $"Timed out connecting to named pipe '{endpoint.Address}' after {effectiveConnectTimeout.TotalMilliseconds:0} ms.");
                        }

                        return stream;
                    }
                    catch
                    {
                        stream.Dispose();
                        throw;
                    }
                }

                if (endpoint.Transport == IpcTransport.UnixDomainSocket)
                {
                    var socket = new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified);
                    try
                    {
                        using var connectCts = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
                        connectCts.CancelAfter(effectiveConnectTimeout);
                        try
                        {
                            await socket.ConnectAsync(new UnixDomainSocketEndPoint(endpoint.Address), connectCts.Token);
                        }
                        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
                        {
                            throw new TimeoutException(
                                $"Timed out connecting to unix socket '{endpoint.Address}' after {effectiveConnectTimeout.TotalMilliseconds:0} ms.");
                        }

                        return new NetworkStream(socket, ownsSocket: true);
                    }
                    catch
                    {
                        socket.Dispose();
                        throw;
                    }
                }

                throw new NotSupportedException($"Unsupported IPC transport: {endpoint.Transport}");
            }
        };

        var channel = GrpcChannel.ForAddress("http://localhost", new GrpcChannelOptions
        {
            HttpHandler = handler,
            // The channel owns this per-client handler and its pipe/socket pool.
            DisposeHttpClient = true
        });

        return channel;
    }

    /// <summary>
    /// Wraps <paramref name="channel"/>'s call invoker with a bearer-token interceptor when both
    /// <paramref name="headerName"/> and <paramref name="authToken"/> are present; otherwise returns
    /// the channel's own invoker.
    /// </summary>
    public static CallInvoker AuthenticatedInvoker(GrpcChannel channel, string? headerName, string? authToken)
    {
        var baseInvoker = channel.CreateCallInvoker();
        return string.IsNullOrWhiteSpace(headerName) || string.IsNullOrWhiteSpace(authToken)
            ? baseInvoker
            : baseInvoker.Intercept(new BearerTokenAuthClientInterceptor(headerName, authToken));
    }

    public static CallInvoker AuthenticatedInvoker(GrpcChannel channel, string? headerName, Func<string?>? authTokenProvider)
    {
        var baseInvoker = channel.CreateCallInvoker();
        return string.IsNullOrWhiteSpace(headerName) || authTokenProvider is null
            ? baseInvoker
            : baseInvoker.Intercept(new BearerTokenAuthClientInterceptor(headerName, authTokenProvider));
    }

    /// <summary>Windows named pipe endpoint helper.</summary>
    public static IpcEndpoint ForNamedPipe(string address)
        => new IpcEndpoint(IpcTransport.NamedPipe, address);

    /// <summary>Unix domain socket endpoint helper.</summary>
    public static IpcEndpoint ForUnixSocket(string address)
        => new IpcEndpoint(IpcTransport.UnixDomainSocket, address);
}
