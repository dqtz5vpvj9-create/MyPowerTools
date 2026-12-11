using System.Diagnostics;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text.Json.Nodes;
using System.Text.Json;
using System.Text.RegularExpressions;
using System.Threading.Channels;
using MyPowerTools.Abstractions;
using MyPowerTools.Protocol;
using MyPowerTools.Platform.Abstractions;

namespace PasteImage.MyPowerTools;

public sealed partial class PasteImageModule : IMptModule
{
    private readonly Channel<MptModuleEvent> _events = Channel.CreateUnbounded<MptModuleEvent>(
        new UnboundedChannelOptions { SingleReader = true, SingleWriter = false });
    private JsonObject _settings = DefaultSettings();
    private readonly SemaphoreSlim _historyGate = new(1, 1);
    private readonly SemaphoreSlim _uploadGate = new(1, 1);
    private string _dataDirectory = "";
    private int _disposed;
    private readonly CancellationTokenSource _shutdown = new();
    private readonly CancellationToken _shutdownToken;

    public PasteImageModule() => _shutdownToken = _shutdown.Token;
    private INotificationService? _notifications;
    private IClipboardImageService? _clipboard;
    private IKeyboardShortcutService? _keyboardShortcuts;
    private long _eventSequence;

    public string Id => "paste-image";
    public string PackageId => "paste-image";
    public Version Version => new(0, 1, 0);


    public ValueTask<InitializeResult> InitializeAsync(ModuleContext context, CancellationToken cancellationToken)
    {
        _dataDirectory = context.DataDirectory;
        context.TryGetCapability<INotificationService>("notification.desktop", out _notifications);
        context.TryGetCapability<IClipboardImageService>("clipboard.image", out _clipboard);
        context.TryGetCapability<IKeyboardShortcutService>("keyboard.shortcut", out _keyboardShortcuts);
        Directory.CreateDirectory(context.DataDirectory);
        Directory.CreateDirectory(context.CacheDirectory);
        Directory.CreateDirectory(context.LogDirectory);
        return ValueTask.FromResult(new InitializeResult(
            true,
            context.ProtocolVersion,
            ["status", "commands", "settings", "logs"]));
    }

    public ValueTask<ModuleStatusSnapshot> GetStatusAsync(CancellationToken cancellationToken)
    {
        var sshPath = FindOpenSshExecutable();
        var clipboardAvailable = _clipboard is not null;
        var host = ReadSetting("remoteHost", "chris");
        var directory = ReadSetting("remoteDirectory", "/tmp");
        var destinationValid = IsValidHost(host) && IsValidRemoteDirectory(directory);
        var destinationMessage = string.IsNullOrEmpty(host)
            ? "未配置远程主机，请在 All tools → Paste Image → Settings 中填写 SSH 主机。"
            : $"{host}:{directory}";
        var checks = new[]
        {
            new HealthCheckSnapshot("openssh.ssh", "OpenSSH ssh", sshPath is not null, sshPath is null ? "The system OpenSSH client was not found." : "Available."),
            new HealthCheckSnapshot("clipboard.native", "Native clipboard", clipboardAvailable, clipboardAvailable ? "Available." : "The platform clipboard image provider is unavailable."),
            new HealthCheckSnapshot("destination.valid", "Remote destination", destinationValid, destinationMessage)
        };
        var ready = checks.All(check => check.Ok);
        return ValueTask.FromResult(new ModuleStatusSnapshot(
            Id,
            ready ? "running" : "degraded",
            ready ? $"Ready to upload clipboard images to {host}:{directory}." : string.Join("; ", checks.Where(check => !check.Ok).Select(check => check.Message)),
            DateTimeOffset.UtcNow,
            checks,
            (ulong)Math.Max(0, Interlocked.Read(ref _eventSequence))));
    }

    public ValueTask<IReadOnlyList<MptCommandDescriptor>> ListCommandsAsync(CancellationToken cancellationToken)
    {
        IReadOnlyList<MptCommandDescriptor> commands =
        [
            new MptCommandDescriptor(
                "paste-image.upload",
                Id,
                "Upload clipboard image",
                "Upload the current clipboard image over OpenSSH and copy its remote path",
                "action",
                Category: "Clipboard",
                // Descriptors may remain cached when settings change. Reserve
                // the supported maximum; the transfer enforces its configured timeout.
                TimeoutMs: 310000,
                Constraints: [MptOperationConstraints.RunsExternalProcesses],
                SupportsCancellation: true),
            new MptCommandDescriptor(
                "paste-image.inspect",
                Id,
                "Inspect Paste Image",
                "Read the configured destination and OpenSSH readiness",
                "action",
                Category: "Clipboard",
                TimeoutMs: 5000,
                SupportsCancellation: true),
            new MptCommandDescriptor(
                "paste-image.history",
                Id,
                "Recent Paste Image uploads",
                "Read recent upload records and local preview paths",
                "action",
                Category: "Clipboard",
                TimeoutMs: 5000,
                SupportsCancellation: true),
            new MptCommandDescriptor(
                "paste-image.clipboard.probe",
                Id,
                "Probe clipboard image",
                "Read and encode the current clipboard image without uploading it",
                "action",
                Category: "Clipboard",
                TimeoutMs: 10000,
                SupportsCancellation: true),
            new MptCommandDescriptor(
                "paste-image.notification.test",
                Id,
                "Test Paste Image notification",
                "Show a native desktop notification without uploading an image",
                "action",
                Category: "Clipboard",
                TimeoutMs: 5000,
                SupportsCancellation: true)
        ];
        return ValueTask.FromResult(commands);
    }

    public async ValueTask<CommandExecutionResult> ExecuteCommandAsync(CommandRequest request, CancellationToken cancellationToken)
    {
        if (Volatile.Read(ref _disposed) != 0)
            return Failed(request, MptErrorCodes.CommandCancelled, "Paste Image is shutting down.");
        using var invocation = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, _shutdownToken);
        cancellationToken = invocation.Token;
        if (string.Equals(request.CommandId, "paste-image.inspect", StringComparison.OrdinalIgnoreCase))
        {
            var status = await GetStatusAsync(cancellationToken).ConfigureAwait(false);
            var output = JsonSerializer.Serialize(new
            {
                status.State,
                status.Summary,
                remoteHost = ReadSetting("remoteHost", "chris"),
                remoteDirectory = ReadSetting("remoteDirectory", "/tmp"),
                uploadTimeoutSeconds = ReadTimeoutSeconds(),
                afterUploadShortcut = ReadAfterUploadShortcut(),
                keyboardShortcutAvailable = _keyboardShortcuts is not null,
                checks = status.Checks.Select(check => new { check.Id, check.Label, check.Ok, check.Message })
            });
            return new CommandExecutionResult(request.InvocationId, request.CommandId, "succeeded", true, output);
        }

        if (string.Equals(request.CommandId, "paste-image.history", StringComparison.OrdinalIgnoreCase))
        {
            var history = await ReadHistoryAsync(cancellationToken).ConfigureAwait(false);
            var output = JsonSerializer.Serialize(new
            {
                items = history.Select(item => new
                {
                    item.RemotePath,
                    item.LocalPreviewPath,
                    item.UploadedAt,
                    item.Width,
                    item.Height,
                    item.SizeBytes
                })
            });
            return new CommandExecutionResult(request.InvocationId, request.CommandId, "succeeded", true, output);
        }

        if (string.Equals(request.CommandId, "paste-image.clipboard.probe", StringComparison.OrdinalIgnoreCase))
        {
            var clipboard = _clipboard ??
                throw new InvalidOperationException("The platform clipboard image provider is unavailable.");
            var image = await clipboard.ReadPngAsync(cancellationToken).ConfigureAwait(false);
            var output = JsonSerializer.Serialize(new
            {
                image.Width,
                image.Height,
                SizeBytes = image.PngBytes.Length,
                image.UsedNativePng
            });
            return new CommandExecutionResult(request.InvocationId, request.CommandId, "succeeded", true, output);
        }

        if (string.Equals(request.CommandId, "paste-image.notification.test", StringComparison.OrdinalIgnoreCase))
        {
            var published = await NotifyAsync(
                "Paste Image 通知测试",
                "系统通知已启用。",
                cancellationToken).ConfigureAwait(false);
            return published
                ? new CommandExecutionResult(request.InvocationId, request.CommandId, "succeeded", true, "System notification published.")
                : Failed(request, MptErrorCodes.RuntimeUnavailable, "The desktop notification capability is unavailable.");
        }

        if (!string.Equals(request.CommandId, "paste-image.upload", StringComparison.OrdinalIgnoreCase))
        {
            return Failed(request, MptErrorCodes.NotFound, $"Command '{request.CommandId}' is not implemented by Paste Image.");
        }

        var commandStartedUtc = DateTimeOffset.UtcNow;
        var profileWatch = Stopwatch.StartNew();
        try
        {
            var upload = await UploadClipboardImageAsync(profileWatch, cancellationToken).ConfigureAwait(false);
            // TODO(handoff): the after-upload shortcut can still land in a window the user
            // switched to during the upload. Guarding it needs a foreground-window platform
            // capability; a raw user32 P/Invoke here violates the tool-module architecture
            // rule enforced by PasteImageProductTests. See docs/HANDOFF_2026_09.md.
            var shortcut = await SendAfterUploadShortcutAsync(profileWatch, cancellationToken).ConfigureAwait(false);
            PublishUploadEvent(upload, shortcut, request, commandStartedUtc, profileWatch.Elapsed.TotalMilliseconds);
            await NotifyAsync("Paste Image 上传成功", $"远端路径已复制：{upload.Item.RemotePath}", cancellationToken).ConfigureAwait(false);
            return new CommandExecutionResult(request.InvocationId, request.CommandId, "succeeded", true, upload.Item.RemotePath);
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            PublishEvent("upload.failed", "Image upload cancelled", "The clipboard image upload was cancelled.");
            await NotifyAsync("Paste Image 已取消", "剪贴板图片上传已取消。", cancellationToken).ConfigureAwait(false);
            return Failed(request, MptErrorCodes.CommandCancelled, "Clipboard image upload was cancelled.");
        }
        catch (Exception exception)
        {
            var message = MptLogRedactor.Redact(exception.Message);
            PublishEvent("upload.failed", "Image upload failed", message);
            await NotifyAsync("Paste Image 上传失败", FriendlyNotificationMessage(message), cancellationToken).ConfigureAwait(false);
            return Failed(request, MptErrorCodes.RuntimeUnavailable, message, retryable: true);
        }
    }

    public async IAsyncEnumerable<MptModuleEvent> SubscribeEventsAsync(
        EventCursor cursor,
        [EnumeratorCancellation] CancellationToken cancellationToken)
    {
        await foreach (var moduleEvent in _events.Reader.ReadAllAsync(cancellationToken))
        {
            if (moduleEvent.Seq > cursor.LastEventSeq)
            {
                yield return moduleEvent;
            }
        }
    }

    public ValueTask<SettingsSchemaDocument> GetSettingsSchemaAsync(CancellationToken cancellationToken)
    {
        return ValueTask.FromResult(new SettingsSchemaDocument(Id, """
        {
          "type": "object",
          "required": ["remoteHost", "remoteDirectory", "uploadTimeoutSeconds"],
          "properties": {
            "remoteHost": {
              "type": "string",
              "title": "Remote SSH host",
              "description": "An OpenSSH config alias, host name, or user@host destination.",
              "default": "chris"
            },
            "remoteDirectory": {
              "type": "string",
              "title": "Remote image directory",
              "description": "An absolute POSIX path. The directory is created through SSH when needed.",
              "default": "/tmp"
            },
            "uploadTimeoutSeconds": {
              "type": "integer",
              "title": "Upload timeout",
              "minimum": 5,
              "maximum": 300,
              "default": 30
            },
            "afterUploadShortcut": {
              "type": "string",
              "title": "Upload-complete shortcut",
              "description": "A keyboard shortcut sent to the foreground app after the remote path is copied. Leave empty to disable.",
              "default": "Ctrl+Shift+V"
            }
          }
        }
        """));
    }

    public ValueTask<SettingsSnapshotDocument> GetSettingsAsync(CancellationToken cancellationToken)
    {
        return ValueTask.FromResult(new SettingsSnapshotDocument(Id, 1, (JsonObject)_settings.DeepClone(), DateTimeOffset.UtcNow));
    }

    public ValueTask<SettingsValidationResult> ValidateSettingsAsync(SettingsPatch patch, CancellationToken cancellationToken)
    {
        var values = SettingsJson.Merge(_settings, patch.Patch);
        var messages = ValidateSettings(values);
        return ValueTask.FromResult(new SettingsValidationResult(
            messages.Count == 0,
            messages,
            messages.Count == 0 ? null : new MptRuntimeError(MptErrorCodes.ValidationFailed, string.Join("; ", messages))));
    }

    public ValueTask<SettingsSnapshotDocument> ApplySettingsAsync(SettingsSnapshotDocument snapshot, CancellationToken cancellationToken)
    {
        var merged = SettingsJson.Merge(DefaultSettings(), snapshot.Values);
        var messages = ValidateSettings(merged);
        if (messages.Count > 0)
        {
            throw new InvalidOperationException(string.Join("; ", messages));
        }

        _settings = merged;
        return ValueTask.FromResult(snapshot with { Values = (JsonObject)_settings.DeepClone() });
    }

    public ValueTask<IReadOnlyList<UiSurfaceDescriptor>> ListSurfacesAsync(CancellationToken cancellationToken)
    {
        IReadOnlyList<UiSurfaceDescriptor> surfaces =
        [
            new("paste-image.dashboard", "dashboard-card", "Paste Image", new JsonObject { ["state"] = "ready" }),
            new("paste-image.detail", "detail-page", "Paste Image", new JsonObject { ["moduleId"] = Id })
        ];
        return ValueTask.FromResult(surfaces);
    }

    public ValueTask DisposeAsync(CancellationToken cancellationToken)
    {
        if (Interlocked.Exchange(ref _disposed, 1) != 0)
        {
            return ValueTask.CompletedTask;
        }

        _shutdown.Cancel();
        _shutdown.Dispose();
        _events.Writer.TryComplete();
        // In-flight commands still release these managed gates in their finally blocks.
        return ValueTask.CompletedTask;
    }

    private async Task<UploadResult> UploadClipboardImageAsync(Stopwatch profileWatch, CancellationToken cancellationToken)
    {
        var clipboard = _clipboard ??
            throw new InvalidOperationException("The platform clipboard image provider is unavailable.");
        var sshPath = FindOpenSshExecutable() ??
            throw new InvalidOperationException("The system OpenSSH client was not found.");
        var host = ReadSetting("remoteHost", "chris");
        var configuredDirectory = ReadSetting("remoteDirectory", "/tmp");
        var remoteDirectory = configuredDirectory == "/" ? "/" : configuredDirectory.TrimEnd('/');
        if (!IsValidHost(host) || !IsValidRemoteDirectory(remoteDirectory))
        {
            throw new InvalidOperationException("The configured SSH host or remote directory is invalid.");
        }

        var timeoutSeconds = ReadTimeoutSeconds();
        var fileName = $"paste-image-{DateTimeOffset.UtcNow:yyyyMMdd-HHmmssfff}-{Guid.NewGuid():N}.png";
        var remotePath = remoteDirectory == "/" ? $"/{fileName}" : $"{remoteDirectory}/{fileName}";
        var uploadGateRequestedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
        if (!await _uploadGate.WaitAsync(0, cancellationToken).ConfigureAwait(false))
        {
            throw new InvalidOperationException("A clipboard image upload is already running.");
        }
        var uploadGateAcquiredMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
        try
        {
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(TimeSpan.FromSeconds(timeoutSeconds));
            var captureStartedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
            // A clipboard provider can enter a synchronous native call before returning its Task.
            // Capture is read-only. Only the invocation that still holds its deadline may transfer it.
            var captureToken = timeout.Token;
            var capture = Task.Run(() => clipboard.ReadPngAsync(captureToken), captureToken);
            ClipboardImagePayload image;
            try { image = await capture.WaitAsync(captureToken).ConfigureAwait(false); }
            catch (OperationCanceledException) when (captureToken.IsCancellationRequested)
            {
                // Observe a late provider fault after the command has relinquished the capture.
                _ = capture.ContinueWith(task => _ = task.Exception, CancellationToken.None,
                    TaskContinuationOptions.OnlyOnFaulted | TaskContinuationOptions.ExecuteSynchronously, TaskScheduler.Default);
                throw;
            }
            var captureCompletedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;

            var ssh = await UploadPngViaSshAsync(
                sshPath,
                host,
                remoteDirectory,
                remotePath,
                image.PngBytes,
                timeoutSeconds,
                profileWatch,
                timeout.Token).ConfigureAwait(false);

            Trace.WriteLine($"Paste Image: Clipboard will be overwritten with remote path: {remotePath}");
            await clipboard.WriteTextAsync(remotePath, timeout.Token).ConfigureAwait(false);
            Trace.WriteLine("Paste Image: Clipboard now contains the remote path (original image data replaced).");
            var clipboardWriteCompletedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
            var previewDirectory = Path.Combine(_dataDirectory, "history");
            Directory.CreateDirectory(previewDirectory);
            var previewPath = Path.Combine(previewDirectory, fileName);
            await File.WriteAllBytesAsync(previewPath, image.PngBytes, cancellationToken).ConfigureAwait(false);
            var previewWriteCompletedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
            var historyItem = new UploadHistoryItem(
                remotePath,
                previewPath,
                DateTimeOffset.UtcNow,
                image.Width,
                image.Height,
                image.PngBytes.Length);
            await AddHistoryAsync(historyItem, cancellationToken).ConfigureAwait(false);
            var historyWriteCompletedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
            return new UploadResult(
                historyItem,
                image.UsedNativePng,
                uploadGateRequestedMilliseconds,
                uploadGateAcquiredMilliseconds,
                captureStartedMilliseconds,
                captureCompletedMilliseconds,
                ssh.ProcessStartedMilliseconds,
                ssh.StdinWrittenMilliseconds,
                ssh.ProcessExitedMilliseconds,
                clipboardWriteCompletedMilliseconds,
                previewWriteCompletedMilliseconds,
                historyWriteCompletedMilliseconds);
        }
        catch (OperationCanceledException exception) when (!cancellationToken.IsCancellationRequested)
        {
            throw new TimeoutException($"Clipboard image upload exceeded {timeoutSeconds} seconds.", exception);
        }
        finally
        {
            _uploadGate.Release();
        }
    }

    private async Task<IReadOnlyList<UploadHistoryItem>> ReadHistoryAsync(CancellationToken cancellationToken)
    {
        await _historyGate.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            return (await ReadHistoryCoreAsync(cancellationToken).ConfigureAwait(false)).Items;
        }
        finally
        {
            _historyGate.Release();
        }
    }

    private async Task AddHistoryAsync(UploadHistoryItem item, CancellationToken cancellationToken)
    {
        await _historyGate.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            var history = await ReadHistoryCoreAsync(cancellationToken).ConfigureAwait(false);
            if (history.ReadFailed)
            {
                // upload-history.json exists but could not be read. Rewriting it here would
                // replace the whole history with this single entry, so the file is left alone.
                Trace.WriteLine("Paste Image: upload history was not readable; the existing file is kept and this upload is not recorded.");
                return;
            }

            var items = history.Items.ToList();
            items.Insert(0, item);
            var removed = items.Skip(20).ToArray();
            items = items.Take(20).ToList();
            foreach (var oldItem in removed)
            {
                TryDeletePreview(oldItem.LocalPreviewPath);
            }

            await WriteFileAtomicallyAsync(
                Path.Combine(_dataDirectory, "upload-history.json"),
                JsonSerializer.Serialize(items, new JsonSerializerOptions { WriteIndented = true }),
                cancellationToken).ConfigureAwait(false);
        }
        finally
        {
            _historyGate.Release();
        }
    }

    private async Task<HistoryReadResult> ReadHistoryCoreAsync(CancellationToken cancellationToken)
    {
        if (string.IsNullOrWhiteSpace(_dataDirectory))
        {
            return HistoryReadResult.Empty;
        }

        var historyPath = Path.Combine(_dataDirectory, "upload-history.json");
        if (!File.Exists(historyPath))
        {
            return HistoryReadResult.Empty;
        }

        try
        {
            var json = await File.ReadAllTextAsync(historyPath, cancellationToken).ConfigureAwait(false);
            return new HistoryReadResult(JsonSerializer.Deserialize<List<UploadHistoryItem>>(json) ?? [], false);
        }
        catch (Exception exception) when (exception is JsonException or IOException)
        {
            Trace.WriteLine($"Paste Image: upload-history.json could not be read: {exception.Message}");
            return new HistoryReadResult([], true);
        }
    }

    /// <summary>
    /// Writes through a temporary file in the same directory and moves it over the target, so a
    /// failed or interrupted write leaves the previous file intact.
    /// </summary>
    private static async Task WriteFileAtomicallyAsync(
        string path,
        string content,
        CancellationToken cancellationToken)
    {
        var directory = Path.GetDirectoryName(path)
            ?? throw new InvalidOperationException($"Paste Image data path '{path}' has no parent directory.");
        Directory.CreateDirectory(directory);
        var temporaryPath = Path.Combine(directory, $".{Path.GetFileName(path)}.{Guid.NewGuid():N}.tmp");
        try
        {
            await File.WriteAllTextAsync(temporaryPath, content, cancellationToken).ConfigureAwait(false);
            File.Move(temporaryPath, path, overwrite: true);
        }
        finally
        {
            if (File.Exists(temporaryPath))
            {
                File.Delete(temporaryPath);
            }
        }
    }

    private sealed record HistoryReadResult(IReadOnlyList<UploadHistoryItem> Items, bool ReadFailed)
    {
        public static HistoryReadResult Empty { get; } = new([], false);
    }

    private static void TryDeletePreview(string path)
    {
        try
        {
            if (File.Exists(path)) File.Delete(path);
        }
        catch (IOException) { }
        catch (UnauthorizedAccessException) { }
    }

    private static async Task<SshTransferProfile> UploadPngViaSshAsync(
        string sshPath,
        string host,
        string remoteDirectory,
        string remotePath,
        byte[] pngBytes,
        int timeoutSeconds,
        Stopwatch profileWatch,
        CancellationToken cancellationToken)
    {
        var startInfo = new ProcessStartInfo
        {
            FileName = sshPath,
            UseShellExecute = false,
            RedirectStandardInput = true,
            RedirectStandardError = true,
            CreateNoWindow = true
        };
        foreach (var argument in new[]
        {
            "-T",
            "-o", "BatchMode=yes",
            "-o", $"ConnectTimeout={Math.Min(timeoutSeconds, 30)}",
            "-o", "ClearAllForwardings=yes",
            "-o", "LogLevel=ERROR",
            host,
            $"mkdir -p -- {remoteDirectory} && cat > {remotePath}"
        })
        {
            startInfo.ArgumentList.Add(argument);
        }

        using var process = Process.Start(startInfo) ?? throw new InvalidOperationException("Could not start ssh.");
        return await TransferAsync(process, pngBytes, profileWatch, cancellationToken).ConfigureAwait(false);
    }

    internal static async Task<SshTransferProfile> TransferAsync(Process process, byte[] pngBytes,
        Stopwatch profileWatch, CancellationToken cancellationToken)
    {
        var processStartedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
        var stderrTask = process.StandardError.ReadToEndAsync(cancellationToken);
        // Windows anonymous-pipe writes may already be blocked inside WriteFile.
        // Closing the reader by terminating ssh unblocks the write on cancellation.
        using var abort = cancellationToken.Register(() => TryKill(process));
        double stdinWrittenMilliseconds;
        try
        {
            await process.StandardInput.BaseStream.WriteAsync(pngBytes, cancellationToken).ConfigureAwait(false);
            await process.StandardInput.BaseStream.FlushAsync(cancellationToken).ConfigureAwait(false);
            process.StandardInput.Close();
            stdinWrittenMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
            await process.WaitForExitAsync(cancellationToken).ConfigureAwait(false);
        }
        catch
        {
            TryKill(process);
            cancellationToken.ThrowIfCancellationRequested();
            throw;
        }

        var stderr = MptLogRedactor.Redact((await stderrTask.WaitAsync(cancellationToken).ConfigureAwait(false)).Trim());
        if (process.ExitCode != 0)
        {
            throw new IOException($"ssh exited with code {process.ExitCode}: {stderr}");
        }
        return new SshTransferProfile(
            processStartedMilliseconds,
            stdinWrittenMilliseconds,
            profileWatch.Elapsed.TotalMilliseconds);
    }

    private static void TryKill(Process process)
    {
        try { process.Kill(entireProcessTree: true); }
        catch (InvalidOperationException) { } // The process has already exited.
        catch (System.ComponentModel.Win32Exception exception)
        {
            Trace.TraceWarning($"Could not terminate ssh: {exception.Message}");
        }
    }

    private static string? FindOpenSshExecutable()
    {
        var path = OperatingSystem.IsWindows()
            ? Path.GetFullPath(Path.Combine(Environment.SystemDirectory, "OpenSSH", "ssh.exe"))
            : "/usr/bin/ssh";
        if (!File.Exists(path) || (File.GetAttributes(path) & FileAttributes.ReparsePoint) != 0)
        {
            return null;
        }

        return path;
    }

    private static IReadOnlyList<string> ValidateSettings(JsonObject values)
    {
        var messages = new List<string>();
        var host = SettingsJson.ReadString(values, "remoteHost") ?? "";
        var directory = SettingsJson.ReadString(values, "remoteDirectory") ?? "";
        if (!IsValidHost(host))
        {
            messages.Add("remoteHost must be an SSH alias, host name, or user@host value containing letters, digits, dots, underscores, and hyphens.");
        }
        if (!IsValidRemoteDirectory(directory))
        {
            messages.Add("remoteDirectory must be an absolute POSIX path without parent traversal, spaces, or shell metacharacters.");
        }
        if (!TryReadInteger(values, "uploadTimeoutSeconds", out var timeout) || timeout is < 5 or > 300)
        {
            messages.Add("uploadTimeoutSeconds must be between 5 and 300.");
        }
        var afterUploadShortcut = SettingsJson.ReadString(values, "afterUploadShortcut")?.Trim() ?? "";
        if (afterUploadShortcut.Length > 0 &&
            !KeyboardShortcutGesture.TryParse(afterUploadShortcut, requireModifier: false, out _, out var shortcutError))
        {
            messages.Add($"afterUploadShortcut is invalid: {shortcutError}");
        }
        return messages;
    }

    private string ReadSetting(string name, string fallback)
    {
        return SettingsJson.ReadString(_settings, name) is { Length: > 0 } value ? value.Trim() : fallback;
    }

    private int ReadTimeoutSeconds()
    {
        return TryReadInteger(_settings, "uploadTimeoutSeconds", out var timeout) && timeout is >= 5 and <= 300 ? timeout : 30;
    }

    private string ReadAfterUploadShortcut()
    {
        var value = SettingsJson.ReadString(_settings, "afterUploadShortcut");
        value = string.IsNullOrWhiteSpace(value) ? "" : value.Trim();
        if (value.Length == 0)
        {
            return "";
        }

        return KeyboardShortcutGesture.TryParse(value, requireModifier: false, out var parsed, out _)
            ? parsed!.NormalizedGesture
            : value;
    }

    private static bool TryReadInteger(JsonObject values, string name, out int value)
    {
        value = 0;
        try
        {
            return values[name] is not null && (value = values[name]!.GetValue<int>()) > 0;
        }
        catch (InvalidOperationException)
        {
            return false;
        }
    }

    private static bool IsValidHost(string value) => HostPattern().IsMatch(value.Trim());

    private static bool IsValidRemoteDirectory(string value)
    {
        value = value.Trim();
        return RemoteDirectoryPattern().IsMatch(value) &&
               !value.Split('/', StringSplitOptions.RemoveEmptyEntries).Contains("..", StringComparer.Ordinal);
    }

    private static JsonObject DefaultSettings() => new()
    {
        ["remoteHost"] = "chris",
        ["remoteDirectory"] = "/tmp",
        ["uploadTimeoutSeconds"] = 30,
        ["afterUploadShortcut"] = "Ctrl+Shift+V"
    };

    private void PublishEvent(string type, string title, string message, string? remotePath = null)
    {
        var payload = new JsonObject
        {
            ["title"] = title,
            ["message"] = message
        };
        if (!string.IsNullOrWhiteSpace(remotePath))
        {
            payload["remotePath"] = remotePath;
        }

        var sequence = (ulong)Interlocked.Increment(ref _eventSequence);
        _events.Writer.TryWrite(new MptModuleEvent(Id, sequence, type, DateTimeOffset.UtcNow, payload));
    }

    private void PublishUploadEvent(
        UploadResult upload,
        AfterUploadShortcutProfile shortcut,
        CommandRequest request,
        DateTimeOffset commandStartedUtc,
        double moduleEventPublishedMilliseconds)
    {
        var item = upload.Item;
        var payload = new JsonObject
        {
            ["title"] = "Image uploaded",
            ["message"] = $"Path copied: {item.RemotePath}",
            ["remotePath"] = item.RemotePath,
            ["localPreviewPath"] = item.LocalPreviewPath,
            ["uploadedAt"] = item.UploadedAt.ToString("O"),
            ["width"] = item.Width,
            ["height"] = item.Height,
            ["sizeBytes"] = item.SizeBytes,
            ["profileId"] = request.InvocationId,
            ["hotkeyReceivedUtc"] = ReadProfileValue(request.Args, "__mptHotkeyReceivedUtc"),
            ["commandDispatchUtc"] = ReadProfileValue(request.Args, "__mptCommandDispatchUtc"),
            ["commandStartedUtc"] = commandStartedUtc.ToString("O"),
            ["moduleEventPublishedUtc"] = DateTimeOffset.UtcNow.ToString("O"),
            ["afterUploadShortcut"] = shortcut.Gesture,
            ["afterUploadShortcutAttempted"] = shortcut.Attempted,
            ["afterUploadShortcutSent"] = shortcut.Sent,
            ["afterUploadShortcutState"] = shortcut.State,
            ["afterUploadShortcutMessage"] = shortcut.Message,
            ["afterUploadShortcutMilliseconds"] = RoundProfile(shortcut.Milliseconds),
            ["uploadGateRequestedMilliseconds"] = RoundProfile(upload.UploadGateRequestedMilliseconds),
            ["uploadGateAcquiredMilliseconds"] = RoundProfile(upload.UploadGateAcquiredMilliseconds),
            ["captureStartedMilliseconds"] = RoundProfile(upload.CaptureStartedMilliseconds),
            ["captureCompletedMilliseconds"] = RoundProfile(upload.CaptureCompletedMilliseconds),
            ["sshProcessStartedMilliseconds"] = RoundProfile(upload.SshProcessStartedMilliseconds),
            ["sshStdinWrittenMilliseconds"] = RoundProfile(upload.SshStdinWrittenMilliseconds),
            ["sshProcessExitedMilliseconds"] = RoundProfile(upload.SshProcessExitedMilliseconds),
            ["clipboardWriteCompletedMilliseconds"] = RoundProfile(upload.ClipboardWriteCompletedMilliseconds),
            ["previewWriteCompletedMilliseconds"] = RoundProfile(upload.PreviewWriteCompletedMilliseconds),
            ["historyWriteCompletedMilliseconds"] = RoundProfile(upload.HistoryWriteCompletedMilliseconds),
            ["moduleEventPublishedMilliseconds"] = RoundProfile(moduleEventPublishedMilliseconds),
            ["captureMilliseconds"] = RoundProfile(upload.CaptureCompletedMilliseconds - upload.CaptureStartedMilliseconds),
            ["transferMilliseconds"] = RoundProfile(upload.SshProcessExitedMilliseconds - upload.SshProcessStartedMilliseconds),
            ["totalMilliseconds"] = RoundProfile(moduleEventPublishedMilliseconds),
            ["usedNativePng"] = upload.UsedNativePng
        };
        var sequence = (ulong)Interlocked.Increment(ref _eventSequence);
        _events.Writer.TryWrite(new MptModuleEvent(Id, sequence, "upload.alert", DateTimeOffset.UtcNow, payload));
    }

    private static string ReadProfileValue(JsonObject args, string name) =>
        args[name]?.GetValue<string>() ?? "";

    private static double RoundProfile(double value) => Math.Round(value, 2);

    private async Task<AfterUploadShortcutProfile> SendAfterUploadShortcutAsync(Stopwatch profileWatch, CancellationToken cancellationToken)
    {
        var gesture = ReadAfterUploadShortcut();
        if (string.IsNullOrWhiteSpace(gesture))
        {
            return new AfterUploadShortcutProfile("", false, false, "disabled", "After-upload shortcut is disabled.", 0);
        }

        if (_keyboardShortcuts is null)
        {
            return new AfterUploadShortcutProfile(
                gesture,
                false,
                false,
                "unavailable",
                "The keyboard shortcut capability is unavailable on this platform.",
                0);
        }

        var startedMilliseconds = profileWatch.Elapsed.TotalMilliseconds;
        try
        {
            var result = await _keyboardShortcuts.SendAsync(gesture, cancellationToken).ConfigureAwait(false);
            return new AfterUploadShortcutProfile(
                gesture,
                true,
                result.Success,
                result.State,
                result.Message,
                profileWatch.Elapsed.TotalMilliseconds - startedMilliseconds);
        }
        catch (Exception exception)
        {
            return new AfterUploadShortcutProfile(
                gesture,
                true,
                false,
                "failed",
                MptLogRedactor.Redact(exception.Message),
                profileWatch.Elapsed.TotalMilliseconds - startedMilliseconds);
        }
    }

    private async Task<bool> NotifyAsync(string title, string body, CancellationToken cancellationToken)
    {
        if (_notifications is null) return false;
        try
        {
            await _notifications.PublishAsync(title, body, cancellationToken).ConfigureAwait(false);
            return true;
        }
        catch (Exception exception)
        {
            PublishEvent("notification.failed", "System notification failed", MptLogRedactor.Redact(exception.Message));
            return false;
        }
    }

    private static string FriendlyNotificationMessage(string message) =>
        message.Contains("No image is available in the clipboard", StringComparison.OrdinalIgnoreCase)
            ? "剪贴板中没有图片，请先复制一张图片。"
            : message;

    private static CommandExecutionResult Failed(CommandRequest request, string code, string message, bool retryable = false)
    {
        return new CommandExecutionResult(
            request.InvocationId,
            request.CommandId,
            "failed",
            false,
            "",
            new MptRuntimeError(code, message, retryable));
    }

    // OpenSSH interprets a destination beginning with '-' as an option, even
    // when passed as a separate ArgumentList item.
    [GeneratedRegex("^(?!-)(?:[A-Za-z0-9._-]+@)?[A-Za-z0-9._-]+$", RegexOptions.CultureInvariant)]
    private static partial Regex HostPattern();

    [GeneratedRegex("^/[A-Za-z0-9._/-]*$", RegexOptions.CultureInvariant)]
    private static partial Regex RemoteDirectoryPattern();

    private sealed record UploadResult(
        UploadHistoryItem Item,
        bool UsedNativePng,
        double UploadGateRequestedMilliseconds,
        double UploadGateAcquiredMilliseconds,
        double CaptureStartedMilliseconds,
        double CaptureCompletedMilliseconds,
        double SshProcessStartedMilliseconds,
        double SshStdinWrittenMilliseconds,
        double SshProcessExitedMilliseconds,
        double ClipboardWriteCompletedMilliseconds,
        double PreviewWriteCompletedMilliseconds,
        double HistoryWriteCompletedMilliseconds);

    internal sealed record SshTransferProfile(
        double ProcessStartedMilliseconds,
        double StdinWrittenMilliseconds,
        double ProcessExitedMilliseconds);

    private sealed record AfterUploadShortcutProfile(
        string Gesture,
        bool Attempted,
        bool Sent,
        string State,
        string Message,
        double Milliseconds);

    private sealed record UploadHistoryItem(
        string RemotePath,
        string LocalPreviewPath,
        DateTimeOffset UploadedAt,
        int Width,
        int Height,
        long SizeBytes);

}
