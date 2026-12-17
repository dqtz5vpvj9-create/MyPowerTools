using System.Runtime.Versioning;
using System.Security.Cryptography;
using System.Text;

namespace MyPowerTools.Platform.Abstractions;

/// <summary>Local per-profile AES-GCM vault. Access to the directory grants access
/// to its contents. Only the operating system's file permissions isolate users.</summary>
internal sealed class UnixFileSecretStore(string root, bool useLegacyLinuxNames = false) : ISecretStore
{
    private const UnixFileMode PrivateDirectory = UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute;
    private const UnixFileMode PrivateFile = UnixFileMode.UserRead | UnixFileMode.UserWrite;
    private const UnixFileMode PermissionMask = (UnixFileMode)0x1FF;

    private readonly string _root = Path.GetFullPath(root);

    [SupportedOSPlatformGuard("linux")]
    [SupportedOSPlatformGuard("macos")]
    private static bool IsSupported => OperatingSystem.IsLinux() || OperatingSystem.IsMacOS();

    public async Task<SecretReference> SaveAsync(string moduleId, string name, string secret, CancellationToken cancellationToken)
    {
        ArgumentNullException.ThrowIfNull(secret);
        var reference = SecretReference.Create(moduleId, name);
        var path = EntryPath(reference);
        cancellationToken.ThrowIfCancellationRequested();

        if (!IsSupported)
        {
            throw new PlatformNotSupportedException("The service vault requires Unix file permissions.");
        }

        EnsureDirectory();
        var key = await LoadKeyAsync(create: true, cancellationToken);
        var plain = Encoding.UTF8.GetBytes(secret);
        var payload = new byte[1 + 12 + 16 + plain.Length];
        payload[0] = 1;
        RandomNumberGenerator.Fill(payload.AsSpan(1, 12));

        try
        {
            using var aes = new AesGcm(key, 16);
            aes.Encrypt(
                payload.AsSpan(1, 12),
                plain,
                payload.AsSpan(29),
                payload.AsSpan(13, 16),
                Encoding.UTF8.GetBytes(reference.Uri));
            await WriteAtomicAsync(path, payload, overwrite: true, cancellationToken);
        }
        finally
        {
            CryptographicOperations.ZeroMemory(key);
            CryptographicOperations.ZeroMemory(plain);
        }

        return reference;
    }

    public async Task<string?> ReadAsync(SecretReference reference, CancellationToken cancellationToken)
    {
        var path = EntryPath(reference);
        cancellationToken.ThrowIfCancellationRequested();

        if (!IsSupported)
        {
            throw new PlatformNotSupportedException("The service vault requires Unix file permissions.");
        }

        if (!Directory.Exists(_root))
        {
            if (File.Exists(_root) || new DirectoryInfo(_root).LinkTarget is not null)
                throw new IOException("Invalid credential directory.");
            return null;
        }

        EnsureDirectory();
        byte[] payload;
        try
        {
            CheckPrivateFile(path);
            payload = await File.ReadAllBytesAsync(path, cancellationToken);
        }
        catch (FileNotFoundException)
        {
            return null;
        }

        if (payload.Length < 29 || payload[0] != 1)
        {
            throw new InvalidDataException("Invalid encrypted credential format.");
        }

        var key = await LoadKeyAsync(create: false, cancellationToken);
        var plain = new byte[payload.Length - 29];
        try
        {
            using var aes = new AesGcm(key, 16);
            aes.Decrypt(
                payload.AsSpan(1, 12),
                payload.AsSpan(29),
                payload.AsSpan(13, 16),
                plain,
                Encoding.UTF8.GetBytes(reference.Uri));
            return Encoding.UTF8.GetString(plain);
        }
        finally
        {
            CryptographicOperations.ZeroMemory(key);
            CryptographicOperations.ZeroMemory(plain);
        }
    }

    public Task DeleteAsync(SecretReference reference, CancellationToken cancellationToken)
    {
        var path = EntryPath(reference);
        cancellationToken.ThrowIfCancellationRequested();

        if (!IsSupported)
        {
            throw new PlatformNotSupportedException("The service vault requires Unix file permissions.");
        }

        if (Directory.Exists(_root))
        {
            EnsureDirectory();
            File.Delete(path);
        }

        return Task.CompletedTask;
    }

    private string EntryPath(SecretReference reference)
    {
        ArgumentNullException.ThrowIfNull(reference);
        if (!reference.TryGetParts(out _, out _))
        {
            throw new ArgumentException("Invalid secret reference.", nameof(reference));
        }

        // Existing Linux installations use hex-encoded references. New stores use
        // fixed-length names so long account IDs fit within filesystem limits.
        var bytes = Encoding.UTF8.GetBytes(reference.Uri);
        var name = Convert.ToHexString(useLegacyLinuxNames ? bytes : SHA256.HashData(bytes));
        return Path.Combine(_root, name + ".enc");
    }

    [SupportedOSPlatform("linux")]
    [SupportedOSPlatform("macos")]
    private void EnsureDirectory()
    {
        Directory.CreateDirectory(_root, PrivateDirectory);
        if (new DirectoryInfo(_root).LinkTarget is not null)
        {
            throw new IOException("Credential directory must not be a symbolic link.");
        }

        if ((File.GetUnixFileMode(_root) & PermissionMask) != PrivateDirectory)
        {
            throw new IOException("Credential directory must have mode 0700.");
        }
    }

    [SupportedOSPlatform("linux")]
    [SupportedOSPlatform("macos")]
    private static void CheckPrivateFile(string path)
    {
        if (new FileInfo(path).LinkTarget is not null)
        {
            throw new IOException("Credential files must not be symbolic links.");
        }

        if ((File.GetUnixFileMode(path) & PermissionMask) != PrivateFile)
        {
            throw new IOException("Credential files must have mode 0600.");
        }
    }

    [SupportedOSPlatform("linux")]
    [SupportedOSPlatform("macos")]
    private async Task<byte[]> LoadKeyAsync(bool create, CancellationToken token)
    {
        var path = Path.Combine(_root, "master.key");
        if (create && !File.Exists(path))
        {
            if (Directory.EnumerateFiles(_root, "*.enc").Any() && !File.Exists(path))
            {
                throw new IOException("Service vault key is missing; restore the key before writing credentials.");
            }

            // Publish a complete key using a no-overwrite rename. Concurrent first
            // writers all use the winning key; no one reads a partially written key.
            var fresh = RandomNumberGenerator.GetBytes(32);
            try
            {
                try
                {
                    await WriteAtomicAsync(path, fresh, overwrite: false, token);
                }
                catch (IOException) when (File.Exists(path))
                {
                }
            }
            finally
            {
                CryptographicOperations.ZeroMemory(fresh);
            }
        }

        CheckPrivateFile(path);
        var key = await File.ReadAllBytesAsync(path, token);
        if (key.Length != 32)
        {
            CryptographicOperations.ZeroMemory(key);
            throw new InvalidDataException("Invalid service vault key.");
        }

        return key;
    }

    [SupportedOSPlatform("linux")]
    [SupportedOSPlatform("macos")]
    private static async Task WriteAtomicAsync(string path, byte[] bytes, bool overwrite, CancellationToken token)
    {
        var temporary = path + "." + Guid.NewGuid().ToString("N") + ".new";
        var moved = false;
        try
        {
            await using (var stream = new FileStream(temporary, new FileStreamOptions
            {
                Mode = FileMode.CreateNew,
                Access = FileAccess.Write,
                Share = FileShare.None,
                UnixCreateMode = PrivateFile,
                Options = FileOptions.Asynchronous
            }))
            {
                await stream.WriteAsync(bytes, token);
                stream.Flush(flushToDisk: true);
            }

            token.ThrowIfCancellationRequested();
            File.Move(temporary, path, overwrite);
            moved = true;
        }
        finally
        {
            if (!moved && File.Exists(temporary))
            {
                try
                {
                    File.Delete(temporary);
                }
                catch (IOException)
                {
                }
            }
        }
    }
}
