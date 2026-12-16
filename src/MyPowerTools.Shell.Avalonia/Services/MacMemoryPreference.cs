using MyPowerTools.HostControl;

namespace MyPowerTools.Shell.Avalonia.Services;

internal sealed class MacMemoryPreference
{
    private static readonly Lazy<MacMemoryPreference> Instance = new(() => new(
        Path.Combine(HostControlAuthTokenStore.DefaultDataRoot(), "state", "mac-window-memory"),
        DefaultEnabled(IsCompactBundle, GC.GetGCMemoryInfo().TotalAvailableMemoryBytes)));
    private readonly string _path;

    internal static MacMemoryPreference Current => Instance.Value;
    private static readonly Lazy<MacMemoryPreference> ExitWhenClosed = new(() => new(
        Path.Combine(HostControlAuthTokenStore.DefaultDataRoot(), "state", "mac-exit-ui-on-close"),
        fallback: false));
    internal static MacMemoryPreference ClosePreference => ExitWhenClosed.Value;
    internal static bool ShouldExitOnClose =>
        OperatingSystem.IsMacOS() && IsCompactBundle && Current.Enabled && ClosePreference.Enabled;
    internal static bool IsCompactBundle =>
        AppContext.TryGetSwitch("MyPowerTools.MacExtremeMemory", out var enabled) && enabled;
    internal static bool DefaultEnabled(bool compactBundle, long memoryBytes) =>
        compactBundle || memoryBytes is > 0 and <= 8L * 1024 * 1024 * 1024;

    internal bool Enabled { get; private set; }
    internal event Action? Changed;

    internal MacMemoryPreference(string path, bool fallback)
    {
        _path = path;
        Enabled = fallback;
        try
        {
            if (File.Exists(path) && bool.TryParse(File.ReadAllText(path), out var saved)) Enabled = saved;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            // Use the build and machine default when the preference cannot be read.
        }
    }

    internal void Save(bool enabled)
    {
        if (enabled == Enabled) return;
        Directory.CreateDirectory(Path.GetDirectoryName(_path)!);
        var temporary = _path + "." + Guid.NewGuid().ToString("N");
        try
        {
            File.WriteAllText(temporary, enabled.ToString());
            File.Move(temporary, _path, overwrite: true);
        }
        finally
        {
            if (File.Exists(temporary)) File.Delete(temporary);
        }
        Enabled = enabled;
        Changed?.Invoke();
    }
}
