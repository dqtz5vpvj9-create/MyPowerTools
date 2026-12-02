using System.Text.Json.Nodes;
using FileTransfer.Surface;
using MyPowerTools.Abstractions;
using MyPowerTools.AvaloniaSdk;

namespace FileTransfer.Tests;

public sealed class SurfaceLivenessTests
{
    private static MptAvaloniaSurfaceContext Context(Func<string, JsonObject?, Task<JsonObject>> run) =>
        new("file-transfer", "test", Path.GetTempPath(), "light", async (id, args, _) =>
            new CommandExecutionResult("test", id, "succeeded", true, (await run(id, args)).ToJsonString()),
            (_, _, _) => Task.CompletedTask, null!, _ => { });

    [Fact]
    public async Task DetachCancelsStagingAndRemovesPartialCopy()
    {
        var directory = Directory.CreateTempSubdirectory();
        try
        {
            using var core = new TransferCore(Context((_, _) => throw new InvalidOperationException()) with { DataDirectory = directory.FullName });
            core.Attach();
            var started = new TaskCompletionSource();
            var copy = core.StageAsync("file", () => Task.FromResult<Stream>(new StalledStream(started)), default);
            await started.Task.WaitAsync(TimeSpan.FromSeconds(2));
            core.Detach();
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => copy.WaitAsync(TimeSpan.FromSeconds(2)));
            Assert.Empty(Directory.EnumerateFileSystemEntries(core.OutboxRoot));
        }
        finally { directory.Delete(true); }
    }

    private sealed class StalledStream(TaskCompletionSource started) : MemoryStream
    {
        public override async Task CopyToAsync(Stream destination, int bufferSize, CancellationToken token)
        {
            started.SetResult();
            await Task.Delay(Timeout.Infinite, token);
        }
    }

    [Fact]
    public async Task TransferIgnoresOldBusySnapshot()
    {
        var first = new TaskCompletionSource<JsonObject>();
        var calls = 0;
        using var core = new TransferCore(Context((_, _) => ++calls == 1 ? first.Task : Task.FromResult(new JsonObject())));
        var old = core.RefreshAsync();
        await core.RefreshAsync();
        first.SetResult(new JsonObject { ["busy"] = true });
        await old;
        Assert.False(core.Snapshot.Busy);
    }

    [Fact]
    public async Task AssistantIgnoresInspectFromBeforeSync()
    {
        var first = new TaskCompletionSource<JsonObject>();
        JsonObject Session(string id) => new() { ["identity"] = new JsonObject { ["id"] = id }, ["items"] = new JsonArray() };
        using var core = new AssistantCore(Context((id, _) => id.EndsWith(".inspect") ? first.Task : Task.FromResult(Session("new"))));
        var old = core.RefreshAsync();
        await core.SyncAsync();
        first.SetResult(Session("old"));
        await old;
        Assert.Equal("new", core.Snapshot.Identity.Id);
    }

    [Fact]
    public async Task RejectedCommandAndFailedInspectionReleasePendingBatch()
    {
        using var core = new TransferCore(Context((_, _) => throw new IOException()));
        await Assert.ThrowsAsync<IOException>(() => core.StartDownloadAsync(new JsonObject(), "item"));
        Assert.False(core.Snapshot.Busy);
    }

    [Fact]
    public async Task DownloadSettlesOnItsOwnReceiptWithoutASendEvent()
    {
        string? batch = null;
        using var core = new TransferCore(Context((id, args) =>
        {
            if (id.EndsWith(".download")) batch = args!["batchId"]!.GetValue<string>();
            return Task.FromResult(new JsonObject
            {
                ["batchResult"] = new JsonObject
                {
                    ["id"] = batch, ["outcomes"] = new JsonArray(new JsonObject
                    {
                        ["name"] = "attachment", ["state"] = "completed", ["delivery"] = "relay-downloaded"
                    })
                }
            });
        }));
        await core.StartDownloadAsync(new JsonObject(), "attachment");
        await core.RefreshAsync();
        Assert.False(core.Snapshot.Busy);
        Assert.Equal(1, core.Snapshot.Batch!.Delivered);
    }
}
