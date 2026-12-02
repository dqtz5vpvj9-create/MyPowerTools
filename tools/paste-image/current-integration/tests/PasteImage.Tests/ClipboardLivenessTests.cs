using MyPowerTools.Abstractions;
using MyPowerTools.Platform.Abstractions;
using PasteImage.MyPowerTools;
using System.Text.Json.Nodes;

namespace PasteImage.Tests;

public sealed class ClipboardLivenessTests
{
    private sealed class Clipboard : IClipboardImageService
    {
        public int Attempts;
        public TaskCompletionSource Release { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public async Task<ClipboardImagePayload> ReadPngAsync(CancellationToken token)
        {
            if (Interlocked.Increment(ref Attempts) == 1)
            {
                Release.Task.GetAwaiter().GetResult(); // A provider blocked inside a synchronous native read.
                token.ThrowIfCancellationRequested();
            }
            await Task.Yield();
            throw new IOException("clipboard held by another process");
        }
        public Task WriteTextAsync(string value, CancellationToken token) => throw new InvalidOperationException();
    }

    private sealed class Notifications : INotificationService
    {
        public TaskCompletionSource Entered { get; } = new(TaskCreationOptions.RunContinuationsAsynchronously);
        public Task PublishAsync(string title, string body, CancellationToken cancellationToken)
        {
            Entered.TrySetResult();
            return Task.Delay(Timeout.Infinite, cancellationToken);
        }
    }

    [Fact]
    public async Task Shutdown_releases_an_inflight_error_notification_and_rejects_later_commands()
    {
        var dir = Directory.CreateTempSubdirectory();
        var module = new PasteImageModule();
        var notifications = new Notifications();
        try
        {
            await module.InitializeAsync(new ModuleContext("", "", module.Id, module.Id,
                dir.FullName, dir.FullName, dir.FullName, "windows", [],
                new Dictionary<string, object> { ["notification.desktop"] = notifications }), default);
            var request = new CommandRequest("test", "paste-image.upload", []);
            var failed = module.ExecuteCommandAsync(request, default).AsTask();
            await notifications.Entered.Task.WaitAsync(TimeSpan.FromSeconds(3));
            await module.DisposeAsync(default);
            Assert.False((await failed.WaitAsync(TimeSpan.FromSeconds(3))).Success);
            var next = await module.ExecuteCommandAsync(request, default);
            Assert.Equal(global::MyPowerTools.Protocol.MptErrorCodes.CommandCancelled, next.Error!.Code);
        }
        finally { await module.DisposeAsync(default); dir.Delete(true); }
    }

    [Fact]
    public async Task Deadline_terminates_child_with_blocked_stdin()
    {
        var start = new System.Diagnostics.ProcessStartInfo("pwsh")
        {
            RedirectStandardInput = true, RedirectStandardError = true,
            UseShellExecute = false, CreateNoWindow = true
        };
        foreach (var arg in new[] { "-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60" })
            start.ArgumentList.Add(arg);
        using var process = System.Diagnostics.Process.Start(start)!;
        try
        {
            using var deadline = new CancellationTokenSource(TimeSpan.FromMilliseconds(500));
            var transfer = Task.Run(() => PasteImageModule.TransferAsync(process, new byte[4 * 1024 * 1024],
                System.Diagnostics.Stopwatch.StartNew(), deadline.Token));
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => transfer.WaitAsync(TimeSpan.FromSeconds(10)));
            Assert.True(process.WaitForExit(5000));
        }
        finally { if (!process.HasExited) process.Kill(entireProcessTree: true); }
    }

    [Fact]
    public async Task Capture_deadline_releases_gate_for_the_next_hotkey()
    {
        var dir = Directory.CreateTempSubdirectory();
        var module = new PasteImageModule();
        var clipboard = new Clipboard();
        try
        {
            await module.InitializeAsync(new ModuleContext("", "", module.Id, module.Id,
                dir.FullName, dir.FullName, dir.FullName, "windows", [],
                new Dictionary<string, object> { ["clipboard.image"] = clipboard }), default);
            await module.ApplySettingsAsync(new SettingsSnapshotDocument(module.Id, 1, new JsonObject
            {
                ["remoteHost"] = "example.test",
                ["uploadTimeoutSeconds"] = 5
            }, DateTimeOffset.UtcNow), default);
            var request = new CommandRequest("test", "paste-image.upload", []);
            using var stop = new CancellationTokenSource(TimeSpan.FromSeconds(10));
            var expired = await module.ExecuteCommandAsync(request, stop.Token);
            Assert.False(expired.Success);
            Assert.Contains("exceeded 5 seconds", expired.Error!.Message);
            Assert.False(stop.IsCancellationRequested);
            var next = await module.ExecuteCommandAsync(request, default);
            Assert.Equal(2, clipboard.Attempts);
            Assert.Contains("clipboard held", next.Error!.Message);
        }
        finally { clipboard.Release.TrySetResult(); await module.DisposeAsync(default); dir.Delete(true); }
    }
}
