using System.Diagnostics;
using System.Buffers.Binary;
using System.Net.Sockets;
using MyPowerTools.Abstractions;
using MyPowerTools.ServiceManager.Server;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.ServiceManager.Client;

namespace MyPowerTools.Tests;

public sealed class MacHostStartupTests
{
    [Fact]
    public void OnlyTheMarkedBundleDelegatesServiceManagementToRunner()
    {
        var root = Directory.CreateTempSubdirectory("mpt-embedded-");
        try
        {
            var units = root.CreateSubdirectory("ServiceUnits");
            units.CreateSubdirectory("units");
            Assert.False(MacHostStartup.RunnerHostsServices(root.FullName));
            File.WriteAllText(Path.Combine(units.FullName, "runner-hosted"), "1");
            Assert.True(MacHostStartup.RunnerHostsServices(root.FullName));
            if (OperatingSystem.IsMacOS())
                Assert.Null(ServiceManagerProcessLauncher.CreateStartInfo(root.FullName, root.FullName));
        }
        finally { root.Delete(true); }
    }

    private const string Root = "/Applications/My Power Tools.app/Contents/MacOS";
    private const string Data = "/Users/example/Library/Application Support/MyPowerTools";

    [Theory]
    [InlineData("Runner", "com.mypowertools.runner")]
    [InlineData("ServiceManager", "com.mypowertools.servicemanager")]
    public void Wait_for_matching_login_agent_before_it_has_a_pid(string name, string label)
    {
        var file = $"{Root}/Helpers/MyPowerTools {name}.app/Contents/MacOS/MyPowerTools.{name}";
        var start = new ProcessStartInfo(file)
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            WorkingDirectory = Root
        };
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
    public async Task Delayed_socket_can_recover_on_status_without_restarting_the_service()
    {
        if (!OperatingSystem.IsMacOS()) return;
        var root = Path.Combine("/tmp", "mpt-ready-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(root, UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute);
        try
        {
            var address = Path.Combine(root, "unit.sock");
            var manifest = new ServiceUnitManifest("wait.service", "wait", "Wait", "/bin/sleep", ["25"],
                Readiness: new ServiceUnitReadiness("unix-socket", address, TimeSpan.FromMilliseconds(100)),
                StopTimeout: TimeSpan.FromMilliseconds(50));
            await using var unit = new UnitSupervisor(manifest, new UnitEventBus(), new UnitStateStore(root));
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(10));
            var token = timeout.Token;
            try
            {
                var initial = await unit.StartAsync(token);
                Assert.Equal(ServiceUnitState.Degraded, initial.State);
                await unit.RefreshReadinessIfDegradedAsync(token);
                Assert.Equal(initial.LastError, unit.Snapshot().LastError);
                using var listener = new Socket(AddressFamily.Unix, SocketType.Stream, ProtocolType.Unspecified);
                listener.Bind(new UnixDomainSocketEndPoint(address));
                listener.Listen(1);
                var refresh = unit.RefreshReadinessIfDegradedAsync(token);
                using var client = await listener.AcceptAsync(token);
                await using var stream = new NetworkStream(client);
                var header = new byte[4];
                await stream.ReadExactlyAsync(header, token);
                var request = new byte[BinaryPrimitives.ReadInt32LittleEndian(header)];
                await stream.ReadExactlyAsync(request, token);
                Assert.Equal("{\"command\":\"ping\"}", System.Text.Encoding.UTF8.GetString(request));
                var payload = "{\"ok\":true}"u8.ToArray();
                BinaryPrimitives.WriteInt32LittleEndian(header, payload.Length);
                await stream.WriteAsync(header, token);
                await stream.WriteAsync(payload, token);
                await refresh;
                var recovered = unit.Snapshot();
                Assert.Equal(ServiceUnitState.Active, recovered.State);
                Assert.Equal(initial.Pid, recovered.Pid);
                Assert.Null(recovered.LastError);
                await unit.RefreshReadinessIfDegradedAsync(token);
                Assert.False(listener.Poll(0, SelectMode.SelectRead));
            }
            finally
            {
                await unit.StopAsync();
            }
        }
        finally
        {
            Directory.Delete(root, recursive: true);
        }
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
