using System.Diagnostics;
using System.Runtime.InteropServices;

namespace MyPowerTools.Platform.Mac;

public static class MacRunnerTray
{
    public static bool Enabled => OperatingSystem.IsMacOS() &&
        AppContext.TryGetSwitch("MyPowerTools.MacExtremeMemory", out var active) && active;

    public static void RunUntilExit(Task host)
    {
        if (host.IsCompleted) return;
        _ = host.ContinueWith(static _ => Stop(), CancellationToken.None,
            TaskContinuationOptions.None, TaskScheduler.Default);
        Run();
    }

    // The agent that owns the tray cannot boot itself out of launchd and then
    // continue with cleanup. Launch Services gives the exit handler its own job.
    public static void RequestExit(string root)
    {
        var shell = Path.Combine(root, "Helpers", "MyPowerTools Shell.app");
        var start = new ProcessStartInfo("/usr/bin/open")
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            ArgumentList = { "-n", "-g", "-j", shell, "--args", "--exit-mac-application" }
        };
        using var helper = Process.Start(start);
    }

    [DllImport("MptMacNative", EntryPoint = "mpt_run_status_application")]
    private static extern void Run();

    [DllImport("MptMacNative", EntryPoint = "mpt_stop_status_application")]
    private static extern void Stop();
}
