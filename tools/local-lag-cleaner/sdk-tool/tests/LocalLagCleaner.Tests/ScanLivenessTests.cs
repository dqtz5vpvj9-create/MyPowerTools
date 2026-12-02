using LocalLagCleaner.Tool;
using MyPowerTools.Abstractions;
using MyPowerTools.AvaloniaSdk;

namespace LocalLagCleaner.Tests;

public sealed class ScanLivenessTests
{
    [Fact]
    public async Task Cancellation_and_probe_failure_both_restore_commands()
    {
        var count = 0;
        using var model = new LocalLagCleanerViewModel(new MptAvaloniaSurfaceContext("local-lag-cleaner", "", "", "",
            async (cmd, args, token) =>
            {
                if (++count == 1) await Task.Delay(Timeout.Infinite, token);
                throw new IOException("scan failed");
            }, null!, null!, _ => {}));
        var scan = model.QuickScanCommand.ExecuteAsync();
        Assert.True(model.CancelScanCommand.CanExecute(null));
        await model.CancelScanCommand.ExecuteAsync();
        await scan.WaitAsync(TimeSpan.FromSeconds(3));
        Assert.False(model.IsBusy);
        Assert.False(model.CancelScanCommand.CanExecute(null));
        await model.DeepScanCommand.ExecuteAsync();
        Assert.Equal(2, count);
        Assert.False(model.IsBusy);
    }
}
