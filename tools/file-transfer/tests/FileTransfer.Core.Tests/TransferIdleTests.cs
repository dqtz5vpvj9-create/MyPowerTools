using System.Diagnostics;
using FileTransfer.Core;

namespace FileTransfer.Tests;

[CollectionDefinition("Transfer idle timers", DisableParallelization = true)]
public sealed class TransferIdleTimerCollection;

[Collection("Transfer idle timers")]
public sealed class TransferIdleTests
{
    [Fact]
    public async Task HalfOpenReadReturnsToRetryInsteadOfHanging()
    {
        using var input = new PacedStream(Timeout.InfiniteTimeSpan);
        using var output = new MemoryStream();
        var error = await Assert.ThrowsAsync<IOException>(() => TransferFiles.CopyWithIdleTimeoutAsync(
            input, output, 1, null, TimeSpan.FromMilliseconds(100), CancellationToken.None));
        Assert.Contains("没有进展", error.Message);
        Assert.Empty(output.ToArray());
    }

    [Fact]
    public async Task ProgressRenewsBudgetRatherThanLimitingTotalDuration()
    {
        // Exercise the real cancellation timer without competing with the HTTP fixture suites.
        // Each read is comfortably inside its idle window, but the entire file must exceed it.
        var idleWindow = TimeSpan.FromSeconds(1);
        using var input = new PacedStream(TimeSpan.FromMilliseconds(125));
        using var output = new MemoryStream();
        var elapsed = Stopwatch.StartNew();
        await TransferFiles.CopyWithIdleTimeoutAsync(input, output, 12, null,
            idleWindow, CancellationToken.None);
        Assert.True(elapsed.Elapsed > idleWindow, "The file must outlast one idle window to prove the budget is renewed.");
        Assert.Equal(Enumerable.Repeat((byte)42, 12), output.ToArray());
    }

    [Fact]
    public async Task PartialCleanupFailureReleasesReceiverForNextFile()
    {
        var directory = Directory.CreateTempSubdirectory();
        try
        {
            var broken = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
            var secret = new string('a', 32);
            await using var receiver = new DirectReceiver("127.0.0.1", 0, secret, directory.FullName, 1024, (_, _, _, state) =>
            {
                if (state != "failed") return;
                var partial = Directory.GetFiles(directory.FullName, "*.part").Single();
                File.Delete(partial);
                Directory.CreateDirectory(partial);
                broken.TrySetResult();
            });
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(5));
            using (var client = new System.Net.Sockets.TcpClient())
            {
                await client.ConnectAsync("127.0.0.1", receiver.Port, timeout.Token);
                var stream = client.GetStream();
                await DirectTransfer.WriteJsonAsync(stream, new DirectTransfer.Offer(1, secret, "first", 5), timeout.Token);
                Assert.True((await DirectTransfer.ReadJsonAsync<DirectTransfer.Reply>(stream, timeout.Token)).Ok);
            }
            await broken.Task.WaitAsync(timeout.Token);
            var path = Path.Combine(directory.FullName, "second");
            await File.WriteAllTextAsync(path, "ok", timeout.Token);
            await DirectTransfer.SendAsync("127.0.0.1", receiver.Port, secret, path, null, timeout.Token);
        }
        finally { directory.Delete(true); }
    }

    [Fact]
    public async Task MissingEndOfPayloadDoesNotHoldTheDownloadOpen()
    {
        using var source = new PacedStream(Timeout.InfiniteTimeSpan);
        await Assert.ThrowsAsync<IOException>(() => TransferFiles.AtEndAsync(source, default, TimeSpan.FromMilliseconds(100))
            .WaitAsync(TimeSpan.FromSeconds(2)));
    }

    [Fact]
    public async Task UploadWaitForAcknowledgementEndsAfterLastByte()
    {
        using var client = new HttpClient(new NoAcknowledgement());
        using var request = new HttpRequestMessage(HttpMethod.Put, "http://localhost/")
        { Content = new TransferUploadContent(new MemoryStream([42]), 1) };
        await Assert.ThrowsAsync<IOException>(() => TransferUploadContent.SendAsync(client, request,
            TimeSpan.FromMilliseconds(100), default).WaitAsync(TimeSpan.FromSeconds(2)));
    }

    private sealed class NoAcknowledgement : HttpMessageHandler
    {
        protected override async Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken token)
        {
            await request.Content!.CopyToAsync(Stream.Null, token);
            await Task.Delay(Timeout.Infinite, token);
            throw new InvalidOperationException();
        }
    }

    [Fact]
    public async Task UserCancellationRemainsCancellation()
    {
        using var input = new PacedStream(Timeout.InfiniteTimeSpan);
        using var output = new MemoryStream();
        using var cancel = new CancellationTokenSource(50);
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => TransferFiles.CopyWithIdleTimeoutAsync(
            input, output, 1, null, TimeSpan.FromSeconds(2), cancel.Token));
    }

    private sealed class PacedStream(TimeSpan delay) : MemoryStream
    {
        public override async ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default)
        {
            await Task.Delay(delay, cancellationToken);
            buffer.Span[0] = 42;
            return 1;
        }
    }
}
