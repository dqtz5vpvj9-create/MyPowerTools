using MyPowerTools.Platform.Abstractions;

namespace MyPowerTools.Platform.Linux;

/// <summary>A service-owned encrypted vault; no desktop, D-Bus or unlock prompt.</summary>
public sealed class LinuxServiceSecretStore : ISecretStore
{
    private readonly UnixFileSecretStore _vault;

    public LinuxServiceSecretStore(string? root = null)
    {
        _vault = new UnixFileSecretStore(
            root
            ?? Environment.GetEnvironmentVariable("MPT_SECRET_VAULT_ROOT")
            ?? Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                "MyPowerTools",
                "secrets"), useLegacyLinuxNames: true);
    }

    public Task<SecretReference> SaveAsync(string moduleId, string name, string secret, CancellationToken cancellationToken) =>
        Vault.SaveAsync(moduleId, name, secret, cancellationToken);

    public Task<string?> ReadAsync(SecretReference reference, CancellationToken cancellationToken) =>
        Vault.ReadAsync(reference, cancellationToken);

    public Task DeleteAsync(SecretReference reference, CancellationToken cancellationToken) =>
        Vault.DeleteAsync(reference, cancellationToken);

    private UnixFileSecretStore Vault => OperatingSystem.IsLinux() ? _vault
        : throw new PlatformNotSupportedException("The service vault requires Linux file permissions.");
}
