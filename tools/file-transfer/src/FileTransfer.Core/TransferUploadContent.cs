using System.Net;

namespace FileTransfer.Core;

/// <summary>Streams an upload with a renewable inactivity deadline through the server's acknowledgement.</summary>
internal sealed class TransferUploadContent(Stream source, long? size, Action<long, long>? progress = null,
    bool leaveOpen = false) : HttpContent
{
    private Action? _advanced;

    internal static async Task<HttpResponseMessage> SendAsync(HttpClient client, HttpRequestMessage request,
        TimeSpan idleTimeout, CancellationToken token, HttpCompletionOption completion = HttpCompletionOption.ResponseHeadersRead)
    {
        using var idle = CancellationTokenSource.CreateLinkedTokenSource(token);
        void Renew() => idle.CancelAfter(idleTimeout);
        var upload = request.Content as TransferUploadContent;
        if (upload is not null) upload._advanced = Renew;
        try
        {
            Renew();
            return await client.SendAsync(request, completion, idle.Token).ConfigureAwait(false);
        }
        catch (OperationCanceledException ex) when (!token.IsCancellationRequested && idle.IsCancellationRequested)
        {
            throw new IOException("传输长时间没有进展，请检查连接。", ex);
        }
        finally { if (upload is not null) upload._advanced = null; }
    }

    protected override bool TryComputeLength(out long length)
    {
        length = size.GetValueOrDefault();
        return size.HasValue;
    }

    protected override Task SerializeToStreamAsync(Stream stream, TransportContext? context) =>
        SerializeToStreamAsync(stream, context, CancellationToken.None);

    protected override async Task SerializeToStreamAsync(Stream stream, TransportContext? context, CancellationToken token)
    {
        var buffer = new byte[128 * 1024];
        long sent = 0;
        var lastProgress = Environment.TickCount64;
        while (size is null || sent < size)
        {
            var count = size is null ? buffer.Length : (int)Math.Min(buffer.Length, size.Value - sent);
            var read = await source.ReadAsync(buffer.AsMemory(0, count), token).ConfigureAwait(false);
            if (read == 0)
            {
                if (size is not null) throw new EndOfStreamException();
                break;
            }
            _advanced?.Invoke();
            await stream.WriteAsync(buffer.AsMemory(0, read), token).ConfigureAwait(false);
            _advanced?.Invoke();
            sent += read;
            if (Environment.TickCount64 - lastProgress >= 250)
            {
                progress?.Invoke(sent, size ?? sent);
                lastProgress = Environment.TickCount64;
            }
        }
        progress?.Invoke(sent, size ?? sent);
    }

    protected override void Dispose(bool disposing)
    {
        if (disposing && !leaveOpen) source.Dispose();
        base.Dispose(disposing);
    }
}
