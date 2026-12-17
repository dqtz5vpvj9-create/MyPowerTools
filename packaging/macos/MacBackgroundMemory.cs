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
#if MPT_NATIVE_MEMORY
        // A forced collection reduced live bytes but did not return physical
        // pages on the 8 GiB Mac. Run it only for an explicit heap comparison.
        if (OperatingSystem.IsMacOS() && Environment.GetEnvironmentVariable("MPT_MEMORY_DIAGNOSTICS") == "1")
#else
        if (OperatingSystem.IsMacOS() &&
            AppContext.TryGetSwitch("MyPowerTools.MacExtremeMemory", out var active) && active)
#endif
            _ = AfterStartupAsync();
    }

    internal static bool ShouldCompact(long committed, long estimatedHeap, long allocationDelta,
        long pending, GCLatencyMode latency, long threshold = 8 * MiB)
        => (committed >= threshold || estimatedHeap >= threshold)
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
        var trace = Environment.GetEnvironmentVariable("MPT_MEMORY_DIAGNOSTICS") == "1";
        if (trace) Report("startup");
#if MPT_NATIVE_MEMORY
        const long threshold = 4 * MiB;
#else
        const long threshold = 8 * MiB;
#endif
        if (!ShouldCompact(GC.GetGCMemoryInfo().TotalCommittedBytes, GC.GetTotalMemory(false),
                GC.GetTotalAllocatedBytes() - allocated, ThreadPool.PendingWorkItemCount, GCSettings.LatencyMode, threshold))
            return;

        GCSettings.LargeObjectHeapCompactionMode = GCLargeObjectHeapCompactionMode.CompactOnce;
        GC.Collect(GC.MaxGeneration, GCCollectionMode.Aggressive, blocking: true, compacting: true);
        _ = RelieveMallocPressure(0, 0);
        if (trace) Report("compacted");
    }

    private static void Report(string phase)
    {
        var gc = GC.GetGCMemoryInfo();
        Console.Error.WriteLine($"MPT GC pid={Environment.ProcessId} {phase} allocatedEstimate={GC.GetTotalMemory(false)} committed={gc.TotalCommittedBytes} lastHeap={gc.HeapSizeBytes} lastFragmented={gc.FragmentedBytes}");
    }

    [DllImport("/usr/lib/libSystem.B.dylib", EntryPoint = "malloc_zone_pressure_relief")]
    private static extern nuint RelieveMallocPressure(nint zone, nuint goal);
}
