using System.Security.Cryptography;
using System.Text;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Platform.Mac;

namespace MyPowerTools.Tests;

public sealed class MacLocalVaultTests : IDisposable
{
    private readonly string _root = Directory.CreateTempSubdirectory("mpt-local-storage-").FullName;
    private string Vault => Path.Combine(_root, "secrets");
    private ISecretStore Open() => new MacPlatformPack(_root).Secrets;

    [Fact]
    public void A_profile_uses_the_file_provider_without_creating_any_files_on_construction()
    {
        var platform = new MacPlatformPack(_root);
        Assert.Equal("Local encrypted files", platform.Capabilities.Resolve("secret.store").Provider);
        Assert.IsType<UnixFileSecretStore>(platform.Secrets);
        Assert.Empty(Directory.EnumerateFileSystemEntries(_root));
    }

    [Fact]
    public async Task Round_trip_across_restart_and_keep_profiles_separate()
    {
        if (OperatingSystem.IsWindows()) return;
        var reference = SecretReference.Create("file-transfer", "receiver-token");
        Assert.Null(await Open().ReadAsync(reference, default));
        Assert.False(Directory.Exists(Vault));
        const string value = "  设备测试-42\n";
        await Open().SaveAsync("file-transfer", "receiver-token", value, default);
        Assert.Equal(value, await Open().ReadAsync(reference, default));
        Assert.Null(await new MacPlatformPack(Path.Combine(_root, "other")).Secrets.ReadAsync(reference, default));
        Assert.Equal((UnixFileMode)0x1C0, File.GetUnixFileMode(Vault));
        foreach (string path in Directory.GetFiles(Vault))
        {
            Assert.Equal((UnixFileMode)0x180, File.GetUnixFileMode(path));
            Assert.DoesNotContain(value, Encoding.UTF8.GetString(File.ReadAllBytes(path)));
        }
        await Open().SaveAsync("file-transfer", "receiver-token", "updated", default);
        Assert.Equal("updated", await Open().ReadAsync(reference, default));
        await Open().DeleteAsync(reference, default);
        Assert.Null(await Open().ReadAsync(reference, default));
    }

    [Fact]
    public async Task Parallel_creation_uses_one_key_and_rejects_tampering_and_key_loss()
    {
        if (OperatingSystem.IsWindows()) return;
        var references = await Task.WhenAll(Enumerable.Range(0, 8).Select(i =>
            Open().SaveAsync("probe", "name-" + i, "test-" + i, default)));
        for (var i = 0; i < references.Length; i++)
            Assert.Equal("test-" + i, await Open().ReadAsync(references[i], default));
        foreach (var file in Directory.GetFiles(Vault, "*.enc"))
        {
            var bytes = File.ReadAllBytes(file);
            bytes[^1] ^= 1;
            File.WriteAllBytes(file, bytes);
        }
        await Assert.ThrowsAnyAsync<CryptographicException>(() => Open().ReadAsync(references[0], default));
        File.Delete(Path.Combine(Vault, "master.key"));
        await Assert.ThrowsAsync<IOException>(() => Open().SaveAsync("probe", "other", "test", default));
    }

    [Fact]
    public async Task Unsafe_permissions_and_redirected_directories_fail_closed()
    {
        if (OperatingSystem.IsWindows()) return;
        var other = Directory.CreateDirectory(Path.Combine(_root, "other"));
        Directory.CreateSymbolicLink(Vault, other.FullName);
        await Assert.ThrowsAsync<IOException>(() => Open().SaveAsync("probe", "name", "test", default));
        Assert.Empty(other.EnumerateFileSystemInfos());
        Directory.Delete(Vault);
        var reference = await Open().SaveAsync("probe", "name", "test", default);
        File.SetUnixFileMode(Path.Combine(Vault, "master.key"), (UnixFileMode)0x1A4);
        await Assert.ThrowsAsync<IOException>(() => Open().ReadAsync(reference, default));
    }

    public void Dispose() => Directory.Delete(_root, recursive: true);
}
