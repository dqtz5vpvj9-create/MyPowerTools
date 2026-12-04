using System.Text.Json;
using System.Text.Json.Nodes;
using Velopack;
using Velopack.Locators;
using Velopack.Sources;

namespace MyPowerTools.Shell.Avalonia.Services;

internal sealed class VelopackUpdateService
{
    internal const string Repository = "https://github.com/dqtz5vpvj9-create/MyPowerTools";
    private readonly string? _feed;
    private readonly string? _channel;
    private IVelopackLocator? _locator;

    public VelopackUpdateService() : this(Environment.GetEnvironmentVariable("MPT_VELOPACK_FEED_URL"),
        Environment.GetEnvironmentVariable("MPT_UPDATE_CHANNEL"), null) { }

    internal VelopackUpdateService(string? feed, string? channel, IVelopackLocator? locator)
    {
        _feed = feed?.Trim();
        _channel = string.IsNullOrWhiteSpace(channel) ? null : channel.Trim().ToLowerInvariant();
        _locator = locator;
    }

    private IVelopackLocator Locator => _locator ??= VelopackLocator.IsCurrentSet
        ? VelopackLocator.Current
        : VelopackLocator.CreateDefaultForPlatform();
    internal string? InstalledVersion => Locator.CurrentlyInstalledVersion?.ToString();
    private string Channel => (_channel ?? Locator.Channel)?.ToLowerInvariant() switch
    {
        "nightly" or "win-nightly" => "nightly",
        null or "" or "win" => "stable",
        var channel => channel
    };
    private string Source => string.IsNullOrEmpty(_feed) ? Repository : _feed;

    internal IUpdateSource ResolveSource()
    {
        if (string.IsNullOrEmpty(_feed))
            return new GithubSource(Repository, accessToken: null, prerelease: Channel == "nightly");

        if (Uri.TryCreate(_feed, UriKind.Absolute, out var uri))
        {
            if (uri.Scheme is "http" or "https")
                return new SimpleWebSource(uri);
            if (uri.IsFile)
                return new SimpleFileSource(new DirectoryInfo(uri.LocalPath));
            throw new ArgumentException("更新源须为 HTTP(S) 地址或本地目录。");
        }

        return new SimpleFileSource(new DirectoryInfo(_feed));
    }

    private UpdateManager CreateManager() =>
        new(ResolveSource(), new UpdateOptions
        {
            // The Windows publisher emits releases.win.json and releases.win-nightly.json.
            ExplicitChannel = _channel switch { "stable" => "win", "nightly" => "win-nightly", _ => _channel }
        }, Locator);

    public static bool IsManagedInstall() => new VelopackUpdateService().IsVelopackManagedInstall;

    public bool IsVelopackManagedInstall
    {
        get
        {
            if (!OperatingSystem.IsWindows()) return false;
            try
            {
                // Detection must also work when the configured feed is invalid.
                var manager = new UpdateManager(new SimpleFileSource(new DirectoryInfo(AppContext.BaseDirectory)), locator: Locator);
                return manager.IsInstalled && !manager.IsPortable &&
                    !ShellRuntimeIdentityResolver.Resolve(AppContext.BaseDirectory).IsDevelopment;
            }
            catch (Exception ex)
            {
                ShellCommandFaultLog.Write("Detect Velopack installation", ex, "ota");
                return false;
            }
        }
    }

    public string GetStatusJson()
    {
        try
        {
            return JsonSerializer.Serialize(new
            {
                currentVersion = InstalledVersion,
                channel = Channel,
                source = Source,
                isVelopackManagedInstall = IsVelopackManagedInstall
            });
        }
        catch (Exception ex) { return Error(ex); }
    }

    public async Task<string> CheckAsync(CancellationToken ct)
    {
        try
        {
            ct.ThrowIfCancellationRequested();
            var manager = CreateManager();
            var update = await manager.CheckForUpdatesAsync().WaitAsync(ct).ConfigureAwait(false);
            var available = update != null;
            return JsonSerializer.Serialize(new
            {
                success = true,
                available,
                updateAvailable = available,
                currentVersion = manager.CurrentVersion?.ToString(),
                latestVersion = (update?.TargetFullRelease.Version ?? manager.CurrentVersion)?.ToString(),
                hasDelta = update?.DeltasToTarget is { Length: > 0 },
                channel = Channel,
                source = Source,
                reason = available ? "发现新版本" : "当前版本已是最新版本"
            });
        }
        catch (Exception ex) { return Error(ex); }
    }

    public async Task<string> ApplyAsync(Action<OtaDownloadProgress>? onProgress, CancellationToken ct)
    {
        try
        {
            ct.ThrowIfCancellationRequested();
            var manager = CreateManager();
            var update = await manager.CheckForUpdatesAsync().WaitAsync(ct).ConfigureAwait(false);
            if (update is null)
                return Error(new InvalidOperationException("当前版本已是最新版本。"));

            var target = update.TargetFullRelease;
            await manager.DownloadUpdatesAsync(update, percent =>
                onProgress?.Invoke(OtaDownloadProgress.FromPercentage(target.FileName, percent)), ct).ConfigureAwait(false);
            ct.ThrowIfCancellationRequested();

            var path = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "MyPowerTools", "ota-state", "last-update.json");
            var pending = JsonSerializer.Serialize(new
            {
                velopackPending = true,
                toVersion = target.Version.ToString(),
                fromVersion = manager.CurrentVersion?.ToString(),
                startedAtUtc = DateTimeOffset.UtcNow
            });
            WriteState(path, pending);
            try
            {
                // Gracefully stop supervised service units, ServiceManager, and Runner before
                // Velopack Update.exe swaps current\ so no background daemon locks the directory.
                await StopBackgroundHostsForUpdateAsync().ConfigureAwait(false);
                manager.ApplyUpdatesAndRestart(update);
                return pending; // Velopack normally exits the process here.
            }
            catch (Exception ex)
            {
                var error = Error(ex);
                WriteState(path, error);
                return error;
            }
        }
        catch (Exception ex) { return Error(ex); }
    }

    private static async Task StopBackgroundHostsForUpdateAsync()
    {
        try
        {
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(4));
            using var services = MyPowerTools.ServiceManager.Client.ServiceManagerAdminClient.ForDefaultEndpoint();
            try
            {
                var listed = await services.ListUnitsAsync(cancellationToken: timeout.Token).ConfigureAwait(false);
                var stopTasks = listed.Units
                    .Where(static u => u.State is MyPowerTools.Protocol.ServiceManager.V1.UnitState.Active
                        or MyPowerTools.Protocol.ServiceManager.V1.UnitState.Activating
                        or MyPowerTools.Protocol.ServiceManager.V1.UnitState.Degraded)
                    .Select(u => services.StopAsync(u.UnitId, timeout.Token))
                    .ToArray();
                if (stopTasks.Length > 0)
                {
                    await Task.WhenAll(stopTasks).ConfigureAwait(false);
                }
            }
            catch
            {
                // Best-effort unit stop before shutting down ServiceManager.
            }

            await services.ShutdownAsync(timeout.Token).ConfigureAwait(false);
        }
        catch
        {
            // ServiceManager may already be stopped.
        }

        try
        {
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(3));
            using var runner = MyPowerTools.HostControl.HostControlClient.ForDefaultEndpoint();
            await runner.QuitRunnerAsync(timeout.Token).ConfigureAwait(false);
        }
        catch
        {
            // Runner may already be stopped.
        }
    }

    internal static string ConfirmRestart(JsonObject pending, string? currentVersion)
    {
        var target = pending["toVersion"]?.GetValue<string>();
        bool success = currentVersion != null && currentVersion == target;
        pending.Remove("velopackPending");
        pending["success"] = success;
        pending["health"] = new JsonObject { ["ok"] = success };
        if (!success) pending["error"] = $"重启后未检测到目标版本 {target}。";
        return pending.ToJsonString();
    }

    internal static void WriteState(string path, string json)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        var temp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            File.WriteAllText(temp, json);
            File.Move(temp, path, overwrite: true);
        }
        finally { File.Delete(temp); }
    }

    private string Error(Exception ex)
    {
        var message = ex switch
        {
            OperationCanceledException => "更新请求已取消或超时，请重试。",
            HttpRequestException => $"无法访问更新源，请检查网络连接后重试。{ex.Message}",
            _ => $"更新器无法完成操作：{ex.Message}"
        };
        return JsonSerializer.Serialize(new { success = false, available = false, updateAvailable = false,
            channel = _channel, source = Source, error = message });
    }
}
