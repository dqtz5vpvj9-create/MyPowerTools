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
        var stopped = new List<Process>();
        var timer = Stopwatch.StartNew();
        try
        {
            // The launcher lives at the payload root, including in Velopack's current directory.
            var root = AppContext.BaseDirectory;
            foreach (var process in Process.GetProcesses())
            {
                try
                {
                    if (process.Id != Environment.ProcessId)
                    {
                        // Pin the process identity before inspecting its image (PIDs can be reused).
                        _ = process.SafeHandle;
                        if (ShouldStopProcess(root, process.MainModule?.FileName, process.Id))
                        {
                            process.Kill();
                            stopped.Add(process);
                            continue;
                        }
                    }
                }
                catch (Exception)
                {
                    // Protected processes and processes that have already exited are expected.
                }
                process.Dispose();
            }

            foreach (var process in stopped)
            {
                var remaining = 5000L - timer.ElapsedMilliseconds;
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
