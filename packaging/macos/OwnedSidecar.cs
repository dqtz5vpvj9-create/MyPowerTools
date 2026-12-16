using System;
using System.IO;
using System.Runtime.CompilerServices;
using System.Threading;

namespace MyPowerTools.MacPackaging;

internal static class OwnedSidecar
{
    [ModuleInitializer]
    internal static void Attach()
    {
        if (!OperatingSystem.IsMacOS() ||
            Environment.GetEnvironmentVariable("MPT_HOST_LIFETIME") != "stdin" ||
            !int.TryParse(Environment.GetEnvironmentVariable("MPT_HOST_PROCESS_ID"), out var owner) ||
            owner <= 0 || owner == Environment.ProcessId || !Console.IsInputRedirected)
            return;

        // Only this directly owned child exits. A blocking read has no polling
        // interval or idle timeout and never looks up or kills a process by PID.
        var input = Console.OpenStandardInput();
        new Thread(() =>
        {
            try
            {
                while (input.ReadByte() >= 0) { }
            }
            catch (IOException)
            {
                // A broken pipe, like EOF, means our owner is gone.
            }
            Environment.Exit(0);
        }) { IsBackground = true, Name = "MPT owner pipe" }.Start();
    }
}
