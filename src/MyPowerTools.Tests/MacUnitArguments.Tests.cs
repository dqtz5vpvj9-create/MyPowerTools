using System.Diagnostics;
using System.Text;
using MyPowerTools.Abstractions;
using MyPowerTools.ServiceManager.Server;

namespace MyPowerTools.Tests;

public sealed class MacUnitArgumentsTests
{
    [Fact]
    public void Same_image_and_different_socket_must_not_be_adopted()
    {
        string[] expected = ["--socket", "/tmp/通知 测试.sock", "--flag", ""];
        var block = Block(5, "/Applications/App Helper\0\0\0helper\0--socket\0/tmp/通知 测试.sock\0--flag\0\0unused\0");
        Assert.True(MacUnitArguments.MatchesArguments(block, expected));
        Assert.False(MacUnitArguments.MatchesArguments(block, ["--socket", "/tmp/other.sock", "--flag", ""]));
        Assert.False(MacUnitArguments.MatchesArguments(block, ["--socket", "/tmp/通知", "测试.sock", "--flag"]));
        Assert.False(MacUnitArguments.MatchesArguments(block, ["--socket", "/tmp/通知 测试.sock", "--flag"]));
        Assert.False(MacUnitArguments.MatchesArguments(block, [.. expected, "unused"]));
    }

    [Fact]
    public void Unknown_or_truncated_identity_is_never_a_match()
    {
        var block = Block(2, "/bin/helper\0\0helper\0one\0");
        Assert.True(MacUnitArguments.MatchesArguments(block, ["one"]));
        for (var n = 0; n < block.Length; n++)
            Assert.False(MacUnitArguments.MatchesArguments(block.AsSpan(0, n), ["one"]));
        Assert.False(MacUnitArguments.MatchesArguments(Block(-1, "bad\0bad\0"), []));
        Assert.False(MacUnitArguments.MatchesArguments(Block(1, "helper\0\0"), []));
        Assert.True(MacUnitArguments.MatchesArguments(Block(1, "/bin/helper\0helper\0"), []));
    }

    [Fact]
    public void On_mac_a_running_child_is_identified_by_its_actual_arguments()
    {
        if (!OperatingSystem.IsMacOS())
            return;

        using var child = Process.Start(new ProcessStartInfo
        {
            FileName = "/bin/sleep",
            ArgumentList = { "30" },
            UseShellExecute = false,
            CreateNoWindow = true
        })!;
        try
        {
            var expected = new ServiceUnitManifest("sample.service", "sample", "Sample", "/bin/sleep", ["30"]);
            Assert.False(UnitProcessDiscovery.Matches(child, expected with { Arguments = ["31"] }));
            Assert.True(UnitProcessDiscovery.Matches(child, expected));
        }
        finally
        {
            if (!child.HasExited) child.Kill();
            child.WaitForExit(5000);
        }
    }

    private static byte[] Block(int count, string payload) =>
        [.. BitConverter.GetBytes(count), .. Encoding.UTF8.GetBytes(payload)];
}
