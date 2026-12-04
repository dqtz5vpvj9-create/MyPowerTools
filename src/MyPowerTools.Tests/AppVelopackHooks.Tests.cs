using System.Reflection;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;

namespace MyPowerTools.Tests;

public sealed class AppVelopackHooksTests : IDisposable
{
    private readonly DirectoryInfo sandbox = Directory.CreateTempSubdirectory("mpt-velopack-");
    private static readonly Assembly Launcher = LoadLauncher();

    [Theory]
    [InlineData("MyPowerTools/current")]
    [InlineData("Programs/MyPowerTools")]
    public void FindsPayloadRoot(string layout)
    {
        var root = sandbox.CreateSubdirectory(layout);
        var shell = root.CreateSubdirectory("Shell");
        var name = OperatingSystem.IsWindows() ? "MyPowerTools.Shell.Avalonia.exe" : "MyPowerTools.Shell.Avalonia";
        File.WriteAllText(Path.Combine(shell.FullName, name), "");
        root.CreateSubdirectory("modules");
        var find = Method<Func<string, string>>("Program", "FindApplicationRoot");

        Assert.Equal(root.FullName, find(root.FullName));
        Assert.Equal(root.FullName, find(shell.FullName));
    }

    [Theory]
    [InlineData("current/Shell/MyPowerTools.Shell.Avalonia.exe", true)]
    [InlineData("current/Runner/MyPowerTools.Runner.exe", true)]
    [InlineData("current/ServiceManager/MyPowerTools.ServiceManager.exe", true)]
    [InlineData("current/modules/worker.exe", true)]
    [InlineData("current/uPDATE.exe", false)]
    [InlineData("Update.exe", false)]
    [InlineData("current-old/MyPowerTools.Runner.exe", false)]
    [InlineData("current/../external/MyPowerTools.ServiceManager.exe", false)]
    public void MatchesOnlyExecutablesInThisPayload(string relative, bool expected)
    {
        var root = Path.Combine(sandbox.FullName, "current") + Path.DirectorySeparatorChar;
        var image = Path.Combine(sandbox.FullName, relative);
        var matches = Method<Func<string, string?, int, bool>>("VelopackLifecycleHooks", "ShouldStopProcess");

        Assert.Equal(expected, matches(root, image, -1));
        Assert.False(matches(root, image, Environment.ProcessId));
        Assert.False(matches(root, null, -1));
    }

    [Fact]
    public void StopOrderTerminatesSupervisorsBeforeUiHostsAndServiceUnits()
    {
        var priority = Method<Func<string?, int>>("VelopackLifecycleHooks", "StopOrderPriority");

        Assert.Equal(0, priority(@"C:\App\current\ServiceManager\MyPowerTools.ServiceManager.exe"));
        Assert.Equal(0, priority(@"C:\App\current\Runner\MyPowerTools.Runner.exe"));
        Assert.Equal(1, priority(@"C:\App\current\Shell\MyPowerTools.Shell.Avalonia.exe"));
        Assert.Equal(1, priority(@"C:\App\current\Shell\WebToolHost\MyPowerTools.WebToolHost.exe"));
        Assert.Equal(2, priority(@"C:\App\current\service-units\screenease.service\bin\ScreenEase.Service.exe"));
    }

    [Fact]
    public void CleanupOnlyDeletesPayloadMarkerAndToleratesMissingOrInaccessibleMarker()
    {
        const string marker = "dev-update.manifest.json";
        var root = sandbox.CreateSubdirectory("current");
        var target = Path.Combine(root.FullName, marker);
        var parentMarker = Path.Combine(sandbox.FullName, marker);
        var nestedMarker = Path.Combine(root.CreateSubdirectory("modules").FullName, marker);
        var otherFile = Path.Combine(root.FullName, "settings.json");
        foreach (var path in new[] { target, parentMarker, nestedMarker, otherFile })
            File.WriteAllText(path, "preserve");
        var clean = Method<Action<string>>("VelopackLifecycleHooks", "CleanStaleDevArtifacts");

        clean(root.FullName);
        clean(root.FullName);
        Assert.False(File.Exists(target));
        Directory.CreateDirectory(target);
        clean(root.FullName);
        Assert.True(Directory.Exists(target));
        foreach (var path in new[] { parentMarker, nestedMarker, otherFile })
            Assert.Equal("preserve", File.ReadAllText(path));
    }

    private static T Method<T>(string type, string name) where T : Delegate =>
        Launcher.GetType("MyPowerTools.App." + type, throwOnError: true)!
            .GetMethod(name, BindingFlags.Static | BindingFlags.NonPublic)!.CreateDelegate<T>();

    // The self-contained launcher is built separately from the test host.
    private static Assembly LoadLauncher([CallerFilePath] string source = "")
    {
        var output = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(source)!, "..", "..",
            "artifacts", "build", "bin", "MyPowerTools.App"));
        var config = typeof(AppVelopackHooksTests).Assembly
            .GetCustomAttribute<AssemblyConfigurationAttribute>()!.Configuration.ToLowerInvariant();
        var path = Path.Combine(output, config, "MyPowerTools.dll");
        if (!File.Exists(path))
            path = Path.Combine(output, config + "_" + RuntimeInformation.RuntimeIdentifier, "MyPowerTools.dll");
        return Assembly.LoadFrom(path);
    }

    public void Dispose() => sandbox.Delete(recursive: true);
}
