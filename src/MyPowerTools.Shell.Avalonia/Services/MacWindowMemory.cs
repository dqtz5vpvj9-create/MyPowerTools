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
        return new(callback => DispatcherTimer.RunOnce(
            callback, TimeSpan.FromSeconds(20), DispatcherPriority.Background), Trim, () =>
        {
            SKGraphics.SetFontCacheLimit(fonts);
            SKGraphics.SetResourceCacheTotalByteLimit(resources);
        });
    }

    internal void SetHidden(bool hidden)
    {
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
    }

    public void Dispose()
    {
        if (_disposed) return;
        _disposed = true;
        _pending?.Dispose();
        _pending = null;
        _restore?.Invoke();
    }
}
