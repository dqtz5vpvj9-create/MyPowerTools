using System.Text.Json;
using System.Text.Json.Nodes;
using MyPowerTools.Shell.Avalonia.Services;
using Velopack.Locators;
using Velopack.Sources;

namespace MyPowerTools.Tests;

public sealed class VelopackUpdateServiceTests
{
    [Theory]
    [InlineData("stable", false)]
    [InlineData("NIGHTLY", true)]
    [InlineData("win-nightly", true)]
    public void GithubUsesSelectedChannel(string channel, bool prerelease)
    {
        var service = new VelopackUpdateService(null, channel, null);
        var github = Assert.IsType<GithubSource>(service.ResolveSource());
        Assert.Equal(new Uri(VelopackUpdateService.Repository), github.RepoUri);
        Assert.Equal(prerelease, github.Prerelease);
    }

    [Fact]
    public void MirrorOverridesGithub()
    {
        var http = new Uri("https://example.test/releases/");
        var web = new VelopackUpdateService(http.AbsoluteUri, "nightly", null);
        Assert.Equal(http, Assert.IsType<SimpleWebSource>(web.ResolveSource()).BaseUri);
        var directory = Path.GetTempPath();
        foreach (var feed in new[] { directory, new Uri(directory).AbsoluteUri })
        {
            var mirror = new VelopackUpdateService(feed, "stable", null);
            Assert.Equal(Path.TrimEndingDirectorySeparator(directory),
                Path.TrimEndingDirectorySeparator(Assert.IsType<SimpleFileSource>(mirror.ResolveSource()).BaseDirectory.FullName));
        }
    }

    [Theory]
    [InlineData("stable", "win", "1.0.0", false)]
    [InlineData("stable", "win", "2.0.0", true)]
    [InlineData("nightly", "win-nightly", "2.0.0-beta.1", true)]
    public async Task FileFeedReturnsShellCheckContract(string channel, string feedChannel, string version, bool available)
    {
        var directory = Directory.CreateTempSubdirectory();
        try
        {
            var locator = new TestVelopackLocator("MyPowerTools", "1.0.0", directory.FullName);
            var feed = new { Assets = new[] { new { PackageId = "MyPowerTools", Version = version, Type = "Full",
                FileName = $"MyPowerTools-{version}-full.nupkg", Size = 100 } } };
            File.WriteAllText(Path.Combine(directory.FullName, $"releases.{feedChannel}.json"), JsonSerializer.Serialize(feed));
            var service = new VelopackUpdateService(directory.FullName, channel, locator);
            var json = JsonNode.Parse(await service.CheckAsync(default))!;
            Assert.True(json["success"]!.GetValue<bool>(), json["error"]?.ToString());
            Assert.Equal(available, json["available"]!.GetValue<bool>());
            Assert.Equal(available, json["updateAvailable"]!.GetValue<bool>());
            Assert.False(json["hasDelta"]!.GetValue<bool>());
            Assert.Equal("1.0.0", (string?)json["currentVersion"]);
            Assert.Equal(version, (string?)json["latestVersion"]);
            Assert.Equal(channel, (string?)json["channel"]);
            Assert.Equal(directory.FullName, (string?)json["source"]);
            Assert.False(string.IsNullOrWhiteSpace((string?)json["reason"]));
        }
        finally { directory.Delete(recursive: true); }
    }

    [Fact]
    public async Task InvalidFeedReturnsDisplayableErrors()
    {
        var service = new VelopackUpdateService("ftp://example.test/releases", "stable", null);
        foreach (var output in new[] { await service.CheckAsync(default), await service.ApplyAsync(null, default) })
        {
            var json = JsonNode.Parse(output)!;
            Assert.False(json["success"]!.GetValue<bool>());
            Assert.Contains("HTTP", (string?)json["error"]);
        }
    }

    [Fact]
    public void PercentageProgressUsesTheShellDisplayFields()
    {
        var progress = OtaDownloadProgress.FromPercentage("asset.nupkg", 37);
        Assert.Equal(37, progress.PercentValue);
        Assert.Equal("37%", progress.Text);
    }

    [Fact]
    public void UnpackagedTestHostUsesCliFallback()
    {
        Assert.False(VelopackUpdateService.IsManagedInstall());
        var status = JsonNode.Parse(new VelopackUpdateService().GetStatusJson())!;
        Assert.False(status["isVelopackManagedInstall"]!.GetValue<bool>());
    }

    [Theory]
    [InlineData("2.0.0", true)]
    [InlineData("1.0.0", false)]
    public void RestartBannerChecksRunningVersion(string version, bool expected)
    {
        var pending = new JsonObject { ["velopackPending"] = true, ["toVersion"] = "2.0.0" };
        var result = JsonNode.Parse(VelopackUpdateService.ConfirmRestart(pending, version))!;
        Assert.Equal(expected, (bool?)result["success"]);
        Assert.Equal(expected, (bool?)result["health"]?["ok"]);
        Assert.Null(result["velopackPending"]);
    }
}
