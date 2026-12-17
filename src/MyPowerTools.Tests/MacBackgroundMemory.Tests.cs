using System.Runtime;
using MyPowerTools.MacPackaging;

namespace MyPowerTools.Tests;

public sealed class MacBackgroundMemoryTests
{
    private const long MiB = 1024 * 1024;

    [Fact]
    public void NativeManagerCanCompactASmallerQuietHeap()
    {
        Assert.True(MacBackgroundMemory.ShouldCompact(5 * MiB, 0, 0, 0, GCLatencyMode.Interactive, 4 * MiB));
        Assert.False(MacBackgroundMemory.ShouldCompact(5 * MiB, 0, MiB, 0, GCLatencyMode.Interactive, 4 * MiB));
    }

    [Theory]
    [InlineData(8, 0, 0, 0, GCLatencyMode.Interactive, true)]
    [InlineData(0, 8, MiB - 1, 0, GCLatencyMode.Batch, true)]
    [InlineData(7, 5, 0, 0, GCLatencyMode.Interactive, false)]
    [InlineData(8, 8, MiB, 0, GCLatencyMode.Interactive, false)]
    [InlineData(8, 8, 0, 1, GCLatencyMode.Interactive, false)]
    [InlineData(8, 8, 0, 0, GCLatencyMode.LowLatency, false)]
    [InlineData(8, 8, 0, 0, GCLatencyMode.NoGCRegion, false)]
    [InlineData(8, 8, 0, 0, GCLatencyMode.SustainedLowLatency, false)]
    public void StartupTrimRequiresUnusedCapacityAndQuietNormalLatency(
        long committed, long heap, long delta, int queued, GCLatencyMode latency, bool expected)
        => Assert.Equal(expected, MacBackgroundMemory.ShouldCompact(
            committed * MiB, heap * MiB, delta, queued, latency));
}
