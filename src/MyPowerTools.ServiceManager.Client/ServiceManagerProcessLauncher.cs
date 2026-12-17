using System.Diagnostics;
using System.IO.Pipes;
using System.Net.Sockets;
using MyPowerTools.Ipc;
using MyPowerTools.Platform.Abstractions;

namespace MyPowerTools.ServiceManager.Client;

/// <summary>
/// Canonical reachability probe and headless launcher for <c>MyPowerTools.ServiceManager</c>.
/// Used by Runner and ServiceManager clients to auto-resurrect a missing or crashed
/// ServiceManager on demand without popping a console window.
/// </summary>
public static class ServiceManagerProcessLauncher
{
    private static readonly TimeSpan ReachableProbeTimeout = TimeSpan.FromMilliseconds(100);
    private static readonly TimeSpan StartupPollInterval = TimeSpan.FromMilliseconds(100);
    private static readonly TimeSpan DefaultStartupDeadline = TimeSpan.FromSeconds(8);

    public static IpcEndpoint ResolveEndpoint(IpcEndpoint? endpoint = null)
    {
        if (endpoint is not null)
        {
            return endpoint;
        }

        var configured = Environment.GetEnvironmentVariable(ServiceManagerAdminClient.EndpointEnvironmentVariable);
        return string.IsNullOrWhiteSpace(configured)
            ? IpcEndpoint.ServiceManagerDefault(PlatformId.Current())
            : new IpcEndpoint(
                OperatingSystem.IsWindows() ? IpcTransport.NamedPipe : IpcTransport.UnixDomainSocket,
                configured);
    }

    public static async Task<bool> CanReachAsync(
        IpcEndpoint? endpoint = null,
        TimeSpan? timeoutDuration = null,
        CancellationToken cancellationToken = default)
    {
        var target = ResolveEndpoint(endpoint);
        var probeTimeout = timeoutDuration is { } t && t > TimeSpan.Zero ? t : ReachableProbeTimeout;
        try
        {
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(probeTimeout);
            switch (target.Transport)
            {
                case IpcTransport.NamedPipe:
                    await using (var pipe = new NamedPipeClientStream(
                        ".",
                        target.Address,
                        PipeDirection.InOut,
                        MptNamedPipePolicy.ClientOptions))
                    {
                        await pipe.ConnectAsync(timeout.Token).ConfigureAwait(false);
                    }
                    return true;
                case IpcTransport.UnixDomainSocket:
                    using (var socket = new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified))
                    {
                        await socket.ConnectAsync(new UnixDomainSocketEndPoint(target.Address), timeout.Token).ConfigureAwait(false);
                    }
                    return true;
                default:
                    return false;
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            throw;
        }
        catch
        {
            return false;
        }
    }

    public static async Task<bool> EnsureStartedAsync(
        string applicationRoot,
        string dataRoot,
        IpcEndpoint? endpoint = null,
        TimeSpan? startupDeadline = null,
        CancellationToken cancellationToken = default)
    {
        var target = ResolveEndpoint(endpoint);
        if (await CanReachAsync(target, ReachableProbeTimeout, cancellationToken).ConfigureAwait(false))
        {
            return true;
        }

        var startInfo = CreateStartInfo(applicationRoot, dataRoot, target);
        if (startInfo is null)
        {
            return false;
        }

        try
        {
            if (!await MacHostStartup.OwnedByLaunchdAsync(startInfo, cancellationToken).ConfigureAwait(false))
            {
                using var child = Process.Start(startInfo);
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            throw;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"[ServiceManagerLauncher] failed to start ServiceManager: {ex.Message}");
            return false;
        }

        var deadline = DateTimeOffset.UtcNow.Add(
            startupDeadline is { } d && d > TimeSpan.Zero ? d : DefaultStartupDeadline);
        while (DateTimeOffset.UtcNow < deadline)
        {
            cancellationToken.ThrowIfCancellationRequested();
            if (await CanReachAsync(target, StartupPollInterval, cancellationToken).ConfigureAwait(false))
            {
                return true;
            }

            await Task.Delay(StartupPollInterval, cancellationToken).ConfigureAwait(false);
        }

        return await CanReachAsync(target, ReachableProbeTimeout, cancellationToken).ConfigureAwait(false);
    }

    public static ProcessStartInfo? CreateStartInfo(
        string applicationRoot,
        string dataRoot,
        IpcEndpoint? endpoint = null)
    {
        if (OperatingSystem.IsMacOS() && MacHostStartup.RunnerHostsServices(applicationRoot))
            return null;
        var exePath = ResolveExecutablePath(applicationRoot);
        if (exePath is null)
        {
            return null;
        }

        var fullRoot = Path.GetFullPath(applicationRoot);
        var fullDataRoot = Path.GetFullPath(dataRoot);
        var startInfo = new ProcessStartInfo
        {
            FileName = exePath,
            WorkingDirectory = fullRoot,
            UseShellExecute = false,
            CreateNoWindow = true
        };
        startInfo.Environment[ServiceManagerAdminClient.DataRootEnvironmentVariable] = fullDataRoot;
        startInfo.ArgumentList.Add("--data-root");
        startInfo.ArgumentList.Add(fullDataRoot);
        startInfo.ArgumentList.Add("--install-root");
        startInfo.ArgumentList.Add(fullRoot);

        var defaultEndpoint = IpcEndpoint.ServiceManagerDefault(PlatformId.Current());
        if (endpoint is not null &&
            !string.Equals(endpoint.Address, defaultEndpoint.Address, StringComparison.Ordinal))
        {
            startInfo.ArgumentList.Add("--endpoint-address");
            startInfo.ArgumentList.Add(endpoint.Address);
            startInfo.ArgumentList.Add("--instance-name");
            startInfo.ArgumentList.Add($"MyPowerTools.ServiceManager.{Math.Abs(endpoint.Address.GetHashCode(StringComparison.Ordinal))}");
        }
        else
        {
            MacHostStartup.UseBundledUnits(startInfo, fullRoot);
        }

        DotNetRuntimeEnvironment.ConfigureChildProcess(startInfo, fullRoot);
        return startInfo;
    }

    public static string? ResolveExecutablePath(string applicationRoot)
    {
        var exeName = OperatingSystem.IsWindows()
            ? "MyPowerTools.ServiceManager.exe"
            : "MyPowerTools.ServiceManager";

        if (OperatingSystem.IsMacOS())
        {
            var nested = Path.Combine(
                applicationRoot,
                "Helpers",
                "MyPowerTools ServiceManager.app",
                "Contents",
                "MacOS",
                exeName);
            if (File.Exists(nested))
            {
                return nested;
            }
        }

        var releaseExe = Path.Combine(applicationRoot, "ServiceManager", exeName);
        if (File.Exists(releaseExe))
        {
            return releaseExe;
        }

        var debugExe = Path.Combine(
            applicationRoot,
            "artifacts",
            "build",
            "bin",
            "MyPowerTools.ServiceManager",
            "debug",
            exeName);
        if (File.Exists(debugExe))
        {
            return debugExe;
        }

        var releaseBuildExe = Path.Combine(
            applicationRoot,
            "artifacts",
            "build",
            "bin",
            "MyPowerTools.ServiceManager",
            "release",
            exeName);
        if (File.Exists(releaseBuildExe))
        {
            return releaseBuildExe;
        }

        return null;
    }
}
