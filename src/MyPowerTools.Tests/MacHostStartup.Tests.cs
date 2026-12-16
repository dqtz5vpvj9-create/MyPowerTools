using System.Diagnostics;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.ServiceManager.Client;

namespace MyPowerTools.Tests;

public sealed class MacHostStartupTests
{
    private const string Root = "/Applications/My Power Tools.app/Contents/MacOS";
    private const string Data = "/Users/example/Library/Application Support/MyPowerTools";

    [Theory]
    [InlineData("Runner", "com.mypowertools.runner")]
    [InlineData("ServiceManager", "com.mypowertools.servicemanager")]
    public void Wait_for_matching_login_agent_before_it_has_a_pid(string name, string label)
    {
        var file = $"{Root}/Helpers/MyPowerTools {name}.app/Contents/MacOS/MyPowerTools.{name}";
        var start = new ProcessStartInfo(file) { WorkingDirectory = Root };
        string[] args = name == "Runner"
            ? ["--modules", Root + "/modules", "--data-root", Data]
            : ["--data-root", Data, "--deploy-root", Root + "/ServiceUnits"];
        foreach (var value in args) start.ArgumentList.Add(value);
        if (name == "ServiceManager")
        {
            start.ArgumentList.Add("--install-root");
            start.ArgumentList.Add(Root);
        }
        var job = "state = not running\n\tprogram = " + file + "\n\targuments = {\n\t\t" +
            file + "\n\t\t" + string.Join("\n\t\t", args) + "\n\t}\n\truns = 0";
        Assert.Equal(label, MacHostStartup.AgentLabel(start));
        Assert.True(MacHostStartup.MatchesJob(start, job));
        Assert.True(MacHostStartup.MatchesJob(start, job.Replace("not running", "xpcproxy")));
        Assert.False(MacHostStartup.MatchesJob(start, job.Replace(Data, Data + "-test")));
        Assert.False(MacHostStartup.MatchesJob(start, job.Replace(Root, Root + "-other")));
        Assert.False(MacHostStartup.MatchesJob(start, job.Replace("program = ", "program = /other")));
        Assert.False(MacHostStartup.MatchesJob(start, job.Replace("}", "")));
        Assert.False(MacHostStartup.MatchesJob(start, "state = running"));
        start.ArgumentList.Add("--endpoint-address");
        start.ArgumentList.Add("/tmp/isolated.sock");
        Assert.Null(MacHostStartup.AgentLabel(start));
        Assert.False(MacHostStartup.MatchesJob(start, job));
    }

    [Fact]
    public void Recovery_manager_uses_bundled_catalog_only_for_default_mac_install()
    {
        var root = Path.Combine(Path.GetTempPath(), "mpt-agent-test-" + Guid.NewGuid().ToString("N"));
        var catalog = Path.Combine(root, "ServiceUnits");
        Directory.CreateDirectory(Path.Combine(catalog, "units"));
        try
        {
            var path = Path.Combine(root, "ServiceManager");
            Directory.CreateDirectory(path);
            var executable = Path.Combine(path, "MyPowerTools.ServiceManager" + (OperatingSystem.IsWindows() ? ".exe" : ""));
            File.WriteAllText(executable, "");
            var info = ServiceManagerProcessLauncher.CreateStartInfo(root, root)!;
            if (OperatingSystem.IsWindows())
                Assert.DoesNotContain("--deploy-root", info.ArgumentList);
            else
                Assert.Contains(catalog, info.ArgumentList);
            var isolated = ServiceManagerProcessLauncher.CreateStartInfo(root, root,
                new IpcEndpoint(IpcTransport.UnixDomainSocket, Path.Combine(root, "test.sock")))!;
            Assert.DoesNotContain("--deploy-root", isolated.ArgumentList);
            Assert.Null(MacHostStartup.AgentLabel(isolated));
        }
        finally
        {
            Directory.Delete(root, recursive: true);
        }
    }
}
