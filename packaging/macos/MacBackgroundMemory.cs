using System;
using System.Runtime;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;

namespace MyPowerTools.MacPackaging;

/// <summary>Release transient startup allocations once, after a quiet window.</summary>
internal static class MacBackgroundMemory
{
    private const long MiB = 1024 * 1024;

    [ModuleInitializer]
    internal static void Start()
    {
        if (OperatingSystem.IsMacOS() &&
            AppContext.TryGetSwitch("MyPowerTools.MacExtremeMemory", out var active) && active)
            _ = AfterStartupAsync();
    }

    internal static bool ShouldCompact(long committed, long estimatedHeap, long allocationDelta,
        long pending, GCLatencyMode latency)
        => (committed >= 8 * MiB || estimatedHeap >= 8 * MiB)
            && allocationDelta is >= 0 and < MiB
            && pending == 0
            && latency is GCLatencyMode.Interactive or GCLatencyMode.Batch;

    private static async Task AfterStartupAsync()
    {
        // Bounded observations, with no periodic worker and no new retry timer
        // during a busy launch. The OS can reclaim unused native pages too.
        await Task.Delay(TimeSpan.FromSeconds(35)).ConfigureAwait(false);
        var allocated = GC.GetTotalAllocatedBytes();
        await Task.Delay(TimeSpan.FromSeconds(6)).ConfigureAwait(false);
        if (!ShouldCompact(GC.GetGCMemoryInfo().TotalCommittedBytes, GC.GetTotalMemory(false),
                GC.GetTotalAllocatedBytes() - allocated, ThreadPool.PendingWorkItemCount, GCSettings.LatencyMode))
            return;

        GCSettings.LargeObjectHeapCompactionMode = GCLargeObjectHeapCompactionMode.CompactOnce;
        GC.Collect(GC.MaxGeneration, GCCollectionMode.Aggressive, blocking: true, compacting: true);
        _ = RelieveMallocPressure(0, 0);
    }

    [DllImport("/usr/lib/libSystem.B.dylib", EntryPoint = "malloc_zone_pressure_relief")]
    private static extern nuint RelieveMallocPressure(nint zone, nuint goal);
}
