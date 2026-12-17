using System.Diagnostics;
using System.Runtime.InteropServices;

namespace MyPowerTools.Platform.Abstractions;

/// <summary>Coordinate the installed Mac helpers when login restores a window before its agents.</summary>
public static class MacHostStartup
{
    public static bool RunnerHostsServices(string applicationRoot) =>
        File.Exists(Path.Combine(applicationRoot, "ServiceUnits", "runner-hosted"));

    public static void UseBundledUnits(ProcessStartInfo host, string applicationRoot)
    {
        var units = Path.Combine(applicationRoot, "ServiceUnits");
        if (Path.GetFileName(host.FileName) == "MyPowerTools.ServiceManager" &&
            Directory.Exists(Path.Combine(units, "units")))
        {
            host.ArgumentList.Add("--deploy-root");
            host.ArgumentList.Add(units);
        }
    }

    // RunAtLoad + KeepAlive jobs may still be queued (no pid) during login.
    // Starting the helper directly then creates a competing owner of the IPC
    // socket. Let the callers use their existing readiness probes in that case.
    public static async Task<bool> OwnedByLaunchdAsync(ProcessStartInfo host, CancellationToken cancellationToken)
    {
        if (!OperatingSystem.IsMacOS()) return false;
        var label = AgentLabel(host);
        if (label is null) return false;
        var info = new ProcessStartInfo("/bin/launchctl")
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            ArgumentList = { "print", $"gui/{GetEffectiveUserId()}/{label}" }
        };
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(TimeSpan.FromSeconds(2));
        using var process = new Process { StartInfo = info };
        try
        {
            if (!process.Start()) return false;
            var output = process.StandardOutput.ReadToEndAsync(timeout.Token);
            var errors = process.StandardError.ReadToEndAsync(timeout.Token);
            await process.WaitForExitAsync(timeout.Token).ConfigureAwait(false);
            await errors.ConfigureAwait(false);
            var text = await output.ConfigureAwait(false);
            return process.ExitCode == 0 && MatchesJob(host, text);
        }
        catch (OperationCanceledException)
        {
            try { if (!process.HasExited) process.Kill(); }
            catch (Exception ex) when (ex is InvalidOperationException or System.ComponentModel.Win32Exception) { }
            cancellationToken.ThrowIfCancellationRequested();
            return false;
        }
        catch (Exception ex) when (ex is IOException or System.ComponentModel.Win32Exception)
        {
            return false;
        }
    }

    internal static string? AgentLabel(ProcessStartInfo host)
    {
        if (host.ArgumentList.Contains("--endpoint-address") || host.ArgumentList.Contains("--instance-name"))
            return null;
        return Path.GetFileName(host.FileName) switch
        {
            "MyPowerTools.Runner" => "com.mypowertools.runner",
            "MyPowerTools.ServiceManager" => "com.mypowertools.servicemanager",
            _ => null
        };
    }

    internal static bool MatchesJob(ProcessStartInfo host, string output)
    {
        if (AgentLabel(host) is null) return false;
        var lines = output.Split('\n', StringSplitOptions.TrimEntries);
        var first = Array.IndexOf(lines, "arguments = {");
        if (first < 0) return false;
        var end = Array.IndexOf(lines, "}", first + 1);
        if (end <= first + 1 || lines[first + 1] != host.FileName) return false;
        var program = lines.FirstOrDefault(line => line.StartsWith("program = ", StringComparison.Ordinal));
        if (program != null && program != "program = " + host.FileName) return false;
        // launchd sets the working directory instead of passing --install-root.
        // Match both data and catalog roots. A custom instance must stay isolated.
        var expected = new List<string>();
        for (int i = 0; i < host.ArgumentList.Count; ++i)
        {
            var argument = host.ArgumentList[i];
            if (argument == "--install-root" && i + 1 < host.ArgumentList.Count &&
                host.ArgumentList[i + 1] == host.WorkingDirectory)
            {
                ++i;
                continue;
            }
            expected.Add(argument);
        }
        return expected.Contains("--data-root") &&
               (expected.Contains("--deploy-root") || expected.Contains("--modules")) &&
               lines[(first + 2)..end].SequenceEqual(expected, StringComparer.Ordinal);
    }

    [DllImport("/usr/lib/libSystem.B.dylib", EntryPoint = "geteuid")]
    private static extern uint GetEffectiveUserId();
}
