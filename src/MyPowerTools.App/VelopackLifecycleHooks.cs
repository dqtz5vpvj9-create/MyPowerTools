using System.Diagnostics;
using System.Runtime.Versioning;
using Velopack;

namespace MyPowerTools.App;

[SupportedOSPlatform("windows")]
internal static class VelopackLifecycleHooks
{
    internal static void Run() =>
        VelopackApp.Build()
            .OnBeforeUpdateFastCallback(_ => StopRunningProcessesUnderInstallRoot())
            .OnBeforeUninstallFastCallback(_ => StopRunningProcessesUnderInstallRoot())
            .OnAfterInstallFastCallback(_ => CleanStaleDevArtifacts(AppContext.BaseDirectory))
            .OnAfterUpdateFastCallback(_ => CleanStaleDevArtifacts(AppContext.BaseDirectory))
            .Run();

    private static void StopRunningProcessesUnderInstallRoot()
    {
        var timer = Stopwatch.StartNew();
        // The launcher lives at the payload root, including in Velopack's current directory.
        var root = AppContext.BaseDirectory;

        // Phase 1: terminate supervisors (Runner, ServiceManager) FIRST so they cannot respawn
        // Shell or service-unit children while Velopack tears down the directory.
        StopMatchingProcesses(root, supervisorsOnly: true, timer, budgetMs: 3000);

        // Phase 2: terminate all remaining UI hosts and service-unit processes under install root.
        StopMatchingProcesses(root, supervisorsOnly: false, timer, budgetMs: 6000);

        // Phase 3: final sweep in case a child was mid-spawn during Phase 1.
        StopMatchingProcesses(root, supervisorsOnly: false, timer, budgetMs: 8000);
    }

    private static void StopMatchingProcesses(string root, bool supervisorsOnly, Stopwatch timer, long budgetMs)
    {
        var stopped = new List<Process>();
        try
        {
            var candidates = new List<(int Priority, Process Process)>();
            foreach (var process in Process.GetProcesses())
            {
                try
                {
                    if (process.Id != Environment.ProcessId)
                    {
                        // Pin the process identity before inspecting its image (PIDs can be reused).
                        _ = process.SafeHandle;
                        var imagePath = process.MainModule?.FileName;
                        if (ShouldStopProcess(root, imagePath, process.Id))
                        {
                            var priority = StopOrderPriority(imagePath);
                            if (!supervisorsOnly || priority == 0)
                            {
                                candidates.Add((priority, process));
                                continue;
                            }
                        }
                    }
                }
                catch (Exception)
                {
                    // Protected processes and processes that have already exited are expected.
                }
                process.Dispose();
            }

            foreach (var (_, process) in candidates.OrderBy(static c => c.Priority))
            {
                try
                {
                    process.Kill(entireProcessTree: true);
                }
                catch (Exception)
                {
                    // Process may have exited between enumeration and Kill.
                }
                stopped.Add(process);
            }

            foreach (var process in stopped)
            {
                var remaining = budgetMs - timer.ElapsedMilliseconds;
                if (remaining <= 0)
                    break;
                try
                {
                    process.WaitForExit((int)remaining);
                }
                catch (Exception)
                {
                    // Keep waiting for the other processes within the shared deadline.
                }
            }
        }
        catch (Exception)
        {
            // A failure inspecting the process table must not abort a Velopack operation.
        }
        finally
        {
            foreach (var process in stopped)
                process.Dispose();
        }
    }

    internal static int StopOrderPriority(string? executable)
    {
        if (string.IsNullOrEmpty(executable))
            return 2;

        var fileName = Path.GetFileName(executable);
        if (string.Equals(fileName, "MyPowerTools.ServiceManager.exe", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(fileName, "MyPowerTools.Runner.exe", StringComparison.OrdinalIgnoreCase))
            return 0;

        if (string.Equals(fileName, "MyPowerTools.Shell.Avalonia.exe", StringComparison.OrdinalIgnoreCase) ||
            string.Equals(fileName, "MyPowerTools.WebToolHost.exe", StringComparison.OrdinalIgnoreCase))
            return 1;

        return 2;
    }

    internal static bool ShouldStopProcess(string root, string? executable, int pid)
    {
        if (pid == Environment.ProcessId || string.IsNullOrEmpty(executable) ||
            !Path.IsPathFullyQualified(executable))
            return false;

        var fullPath = Path.GetFullPath(executable);
        var prefix = Path.TrimEndingDirectorySeparator(Path.GetFullPath(root)) + Path.DirectorySeparatorChar;
        return fullPath.StartsWith(prefix, StringComparison.OrdinalIgnoreCase) &&
            !string.Equals(Path.GetFileName(fullPath), "Update.exe", StringComparison.OrdinalIgnoreCase);
    }

    internal static void CleanStaleDevArtifacts(string root)
    {
        try
        {
            File.Delete(Path.Combine(root, "dev-update.manifest.json"));
        }
        catch (Exception)
        {
            // A locked or inaccessible Dev marker must not fail installation.
        }
    }
}
