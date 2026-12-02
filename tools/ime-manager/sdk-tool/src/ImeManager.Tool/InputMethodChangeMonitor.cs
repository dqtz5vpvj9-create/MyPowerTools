using Microsoft.Win32;
using Microsoft.Win32.SafeHandles;
using System.Runtime.InteropServices;
using System.Runtime.Versioning;

namespace ImeManager.Tool;

[SupportedOSPlatform("windows")]
internal sealed class InputMethodChangeMonitor : IDisposable
{
    private readonly RegistryKey _key;
    private readonly AutoResetEvent _signal = new(false);
    private readonly RegisteredWaitHandle _wait;
    private readonly object _gate = new();
    private bool _disposed;

    private InputMethodChangeMonitor(RegistryKey key, Action changed)
    {
        _key = key;
        if (!Arm())
        {
            _signal.Dispose();
            throw new IOException("无法订阅输入法注册表更改。");
        }
        _wait = ThreadPool.RegisterWaitForSingleObject(_signal, (_, _) =>
        {
            lock (_gate)
            {
                if (_disposed) return;
                Arm();
                changed();
            }
        }, null, Timeout.Infinite, executeOnlyOnce: false);
    }

    public static InputMethodChangeMonitor? Open(string path, Action changed)
    {
        var key = Registry.CurrentUser.OpenSubKey(path);
        if (key is null) return null;
        try { return new InputMethodChangeMonitor(key, changed); }
        catch { key.Dispose(); throw; }
    }

    private bool Arm()
    {
        const uint flags = 1 | 4 | 0x10000000; // Subkey names, values, thread-independent notification.
        return RegNotifyChangeKeyValue(_key.Handle, true, flags, _signal.SafeWaitHandle, true) == 0;
    }

    public void Dispose()
    {
        lock (_gate)
        {
            _disposed = true;
            _wait.Unregister(null);
            _key.Dispose();
            _signal.Dispose();
        }
    }

    [DllImport("advapi32.dll")]
    private static extern int RegNotifyChangeKeyValue(SafeRegistryHandle key, bool subtree, uint filter,
        SafeWaitHandle signal, bool asynchronous);
}
