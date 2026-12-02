namespace FileTransfer.Surface;

// Retain the module's diagnostic for capability checks, including older modules that
// report an unsupported command only in their response text.
internal sealed class TransferCommandException(string diagnostic) : InvalidOperationException(diagnostic)
{
    internal static string UserMessage(Exception error) => error switch
    {
        TransferCommandException => "传输模块未能完成操作，请刷新状态后重试。",
        TimeoutException => "等待传输响应超时，请检查连接后重试。",
        UnauthorizedAccessException => "访问被拒绝，请检查文件权限。",
        IOException => "无法访问文件，请检查文件位置后重试。",
        // Local input validation supplies instructions for correcting the current draft.
        InvalidOperationException => error.Message,
        _ => "操作未完成，请刷新传输状态后重试。"
    };
}
