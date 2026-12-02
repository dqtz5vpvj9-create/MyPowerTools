using AudioRelay.Tool;
using MyPowerTools.AvaloniaSdk;
using System.Diagnostics;
using System.Text.Json;

namespace AudioRelay.Tests;

public sealed class ProcessExitTests
{
    [Fact]
    public async Task External_exit_changes_running_state_without_refresh()
    {
        if (!OperatingSystem.IsWindows()) return;
        var dir = Directory.CreateTempSubdirectory();
        try
        {
            var path = Path.Combine(dir.FullName, "AudioRelay.exe");
            File.Copy(Path.Combine(Environment.SystemDirectory, "cmd.exe"), path);
            using var process = Process.Start(new ProcessStartInfo(path, "/d /q") {
                RedirectStandardInput = true, UseShellExecute = false, CreateNoWindow = true
            })!;
            try
            {
                var output = JsonSerializer.Serialize(new { result = new { state = "ready",
                    payload = new { platform = "windows", installed = true, running = true, processIds = new[] { process.Id } } } });
                using var model = new AudioRelayViewModel(new MptAvaloniaSurfaceContext("audio-relay", "", "", "",
                    (cmd, args, token) => Task.FromResult(new MyPowerTools.Abstractions.CommandExecutionResult("", cmd, "", true, output)),
                    null!, null!, _ => {}));
                await model.RefreshAsync();
                Assert.True(model.IsRunning);
                var exited = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
                model.PropertyChanged += (_, e) => { if (e.PropertyName == nameof(model.IsRunning) && !model.IsRunning) exited.TrySetResult(); };
                process.StandardInput.Close();
                await exited.Task.WaitAsync(TimeSpan.FromSeconds(5));
                Assert.False(model.IsBusy);
            }
            finally { if (!process.HasExited) process.Kill(); process.WaitForExit(5000); }
        }
        finally { dir.Delete(true); }
    }
}
