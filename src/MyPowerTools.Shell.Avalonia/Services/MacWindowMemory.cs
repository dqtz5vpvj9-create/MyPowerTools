using System.Runtime.InteropServices;
using Avalonia.Threading;
using SkiaSharp;

namespace MyPowerTools.Shell.Avalonia.Services;

/// <summary>Trim discardable render resources once per sustained period out of view.</summary>
internal sealed class MacWindowMemory : IDisposable
{
    internal const long GpuCacheBytes = 8 * 1024 * 1024;
    internal static bool Enabled => OperatingSystem.IsMacOS() && MacMemoryPreference.Current.Enabled;

    private readonly Func<Action, IDisposable> _schedule;
    private readonly Action _trim;
    private readonly Action? _restore;
    private IDisposable? _pending;
    private VisibilityChanged? _nativeCallback;
    private nint _observer;
    private bool _applicationHidden;
    private bool _windowHidden;
    private bool _hidden;
    private bool _disposed;
    private int _generation;

    internal MacWindowMemory(Func<Action, IDisposable> schedule, Action trim, Action? restore = null)
    {
        _schedule = schedule;
        _trim = trim;
        _restore = restore;
    }

    internal static MacWindowMemory Create()
    {
        var fonts = SKGraphics.GetFontCacheLimit();
        var resources = SKGraphics.GetResourceCacheTotalByteLimit();
        SKGraphics.SetFontCacheLimit(Math.Min(fonts, 2L * 1024 * 1024));
        SKGraphics.SetResourceCacheTotalByteLimit(Math.Min(resources, 4L * 1024 * 1024));
        var memory = new MacWindowMemory(callback => DispatcherTimer.RunOnce(
            callback, TimeSpan.FromSeconds(20), DispatcherPriority.Background), Trim, () =>
        {
            SKGraphics.SetFontCacheLimit(fonts);
            SKGraphics.SetResourceCacheTotalByteLimit(resources);
        });
        memory._nativeCallback = value => memory.SetApplicationHidden(value != 0);
        try { memory._observer = ObserveApplication(memory._nativeCallback); }
        catch (DllNotFoundException) { } // Managed cross-publish and test builds.
        catch (EntryPointNotFoundException) { } // Older native helper.
        return memory;
    }

    internal void SetHidden(bool hidden)
    {
        _windowHidden = hidden;
        UpdateVisibility();
    }

    internal void SetApplicationHidden(bool hidden)
    {
        _applicationHidden = hidden;
        UpdateVisibility();
    }

    private void UpdateVisibility()
    {
        var hidden = _applicationHidden || _windowHidden;
        if (_disposed || hidden == _hidden) return;
        _hidden = hidden;
        var generation = ++_generation;
        _pending?.Dispose();
        _pending = null;
        if (!hidden) return;
        _pending = _schedule(() =>
        {
            if (_disposed || !_hidden || generation != _generation || _pending is null) return;
            _pending = null;
            _trim();
        });
    }

    private static void Trim()
    {
        // Rebuildable caches only. Page instances, commands and background subscriptions stay live.
        SKGraphics.PurgeAllCaches();
        if (GC.GetGCMemoryInfo().TotalCommittedBytes >= 8 * 1024 * 1024)
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Aggressive, blocking: true, compacting: true);
        // Hand unused native pages back after dropping Skia caches. A zero goal
        // asks Darwin for all discardable memory without touching live blocks.
        _ = RelieveMallocPressure(0, 0);
    }

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        if (_observer != 0)
        {
            StopObservingApplication(_observer);
            GC.KeepAlive(_nativeCallback);
            _observer = 0;
        }
        _nativeCallback = null;
        _pending?.Dispose();
        _pending = null;
        _restore?.Invoke();
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void VisibilityChanged(int hidden);

    [DllImport("MptMacNative", EntryPoint = "mpt_observe_app_hidden")]
    private static extern nint ObserveApplication(VisibilityChanged changed);

    [DllImport("MptMacNative", EntryPoint = "mpt_stop_observing_app_hidden")]
    private static extern void StopObservingApplication(nint handle);

    [DllImport("/usr/lib/libSystem.B.dylib", EntryPoint = "malloc_zone_pressure_relief")]
    private static extern nuint RelieveMallocPressure(nint zone, nuint goal);
}
