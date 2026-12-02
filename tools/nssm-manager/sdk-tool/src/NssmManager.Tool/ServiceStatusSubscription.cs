using System.Runtime.InteropServices;

namespace NssmManager.Tool;

internal sealed class ServiceStatusSubscription : IDisposable
{
    private readonly NotificationCallback _callback;
    private nint _service;
    private nint _registration;

    private ServiceStatusSubscription(nint service, Action<uint> changed)
    {
        _service = service;
        _callback = (mask, _) => changed(mask);
    }

    public static ServiceStatusSubscription? Open(string name, Action<uint> changed)
    {
        if (!OperatingSystem.IsWindows()) return null;
        var manager = OpenSCManager(null, null, 1); // SC_MANAGER_CONNECT
        if (manager == 0) return null;
        try
        {
            var service = OpenService(manager, name, 4); // SERVICE_QUERY_STATUS
            if (service == 0) return null;
            var subscription = new ServiceStatusSubscription(service, changed);
            if (SubscribeServiceChangeNotifications(service, 2, subscription._callback,
                    0, out subscription._registration) == 0) return subscription;
            subscription.Dispose();
            return null;
        }
        finally { CloseServiceHandle(manager); }
    }

    public void Dispose()
    {
        if (_registration != 0) UnsubscribeServiceChangeNotifications(_registration);
        if (_service != 0) CloseServiceHandle(_service);
        _registration = _service = 0;
        GC.KeepAlive(_callback);
    }

    private delegate void NotificationCallback(uint mask, nint context);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    private static extern nint OpenSCManager(string? machine, string? database, uint access);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    private static extern nint OpenService(nint manager, string name, uint access);
    [DllImport("advapi32.dll")]
    private static extern bool CloseServiceHandle(nint handle);
    [DllImport("sechost.dll")]
    private static extern uint SubscribeServiceChangeNotifications(nint service, int eventType,
        NotificationCallback callback, nint context, out nint subscription);
    [DllImport("sechost.dll")]
    private static extern void UnsubscribeServiceChangeNotifications(nint subscription);
}
