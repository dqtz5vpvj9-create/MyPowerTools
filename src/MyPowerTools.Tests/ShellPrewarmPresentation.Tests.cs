using Xunit;

namespace MyPowerTools.Tests;

public sealed class ShellPrewarmPresentationTests
{
    [Fact]
    public void Present_resident_window_and_opened_handler_always_restore_opacity_and_activation()
    {
        var repoRoot = FindRepositoryRoot();
        var lifecycleSource = File.ReadAllText(
            Path.Combine(repoRoot, "src", "MyPowerTools.Shell.Avalonia", "MainWindow.Lifecycle.cs"));
        var startupSource = File.ReadAllText(
            Path.Combine(repoRoot, "src", "MyPowerTools.Shell.Avalonia", "MainWindow.Startup.cs"));

        var presentStart = lifecycleSource.IndexOf("private async Task PresentResidentWindowAsync()", StringComparison.Ordinal);
        Assert.True(presentStart >= 0, "PresentResidentWindowAsync must exist.");
        var presentSlice = lifecycleSource.Substring(presentStart, Math.Min(900, lifecycleSource.Length - presentStart));
        Assert.Contains("Opacity = 1;", presentSlice, StringComparison.Ordinal);
        Assert.Contains("ShowActivated = true;", presentSlice, StringComparison.Ordinal);
        Assert.Contains("ShowInTaskbar = true;", presentSlice, StringComparison.Ordinal);

        var openedStart = startupSource.IndexOf("private void OnWindowOpened(", StringComparison.Ordinal);
        Assert.True(openedStart >= 0, "OnWindowOpened must exist.");
        var openedSlice = startupSource.Substring(openedStart, Math.Min(650, startupSource.Length - openedStart));
        // Opacity = 1 and ShowActivated = true must sit outside the _suppressInitialPresentation branch
        // so an early FocusShell clearing _suppressInitialPresentation cannot strand the window at Opacity = 0.
        var hideIndex = openedSlice.IndexOf("HideForResidentActivation();", StringComparison.Ordinal);
        var closeBraceAfterHide = openedSlice.IndexOf('}', hideIndex);
        var opacityIndex = openedSlice.IndexOf("Opacity = 1;", StringComparison.Ordinal);
        Assert.True(hideIndex > 0 && closeBraceAfterHide > hideIndex && opacityIndex > closeBraceAfterHide,
            "OnWindowOpened must restore Opacity = 1 unconditionally after the _suppressInitialPresentation check.");
    }

    [Fact]
    public void Shell_and_app_launcher_surface_fatal_startup_errors_instead_of_failing_silently()
    {
        var repoRoot = FindRepositoryRoot();
        var shellProgram = File.ReadAllText(
            Path.Combine(repoRoot, "src", "MyPowerTools.Shell.Avalonia", "Program.cs"));
        var appProgram = File.ReadAllText(
            Path.Combine(repoRoot, "src", "MyPowerTools.App", "Program.cs"));

        Assert.Contains("ReportFatalStartupError(", shellProgram, StringComparison.Ordinal);
        Assert.Contains("shell-startup-crash.log", shellProgram, StringComparison.Ordinal);
        Assert.Contains("shell-startup-crash.log", appProgram, StringComparison.Ordinal);
        Assert.Contains("shellProcess.WaitForExit(", appProgram, StringComparison.Ordinal);
    }

    private static string FindRepositoryRoot()
    {
        var current = new DirectoryInfo(AppContext.BaseDirectory);
        while (current is not null)
        {
            if (File.Exists(Path.Combine(current.FullName, "AGENTS.md")))
            {
                return current.FullName;
            }

            current = current.Parent;
        }

        throw new DirectoryNotFoundException("Could not locate repository root from test base directory.");
    }
}
