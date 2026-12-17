using System.Runtime.InteropServices;
using MyPowerTools.Platform.Abstractions;

namespace MyPowerTools.Platform.Mac;

public sealed class MacKeychainSecretStore : IInteractiveSecretStore
{
    private const string ServiceName = "com.mypowertools.secrets";
    private const int ItemNotFound = -25300;

    // The existing generic passwords use the file-based macOS keychain. Its UI
    // switch is process-wide. Serialize only synchronous Security.framework calls,
    // restore the prior setting, and never queue background work behind a dialog.
    private static readonly object Gate = new();
    private readonly AsyncLocal<Activation?> _activation = new();

    private sealed class Activation(string moduleId, CancellationToken token) : IDisposable
    {
        private volatile bool _closed;
        internal bool Allows(string id) => !_closed && !token.IsCancellationRequested &&
            string.Equals(id, moduleId, StringComparison.Ordinal);
        public void Dispose() => _closed = true;
    }

    public IDisposable BeginUserActivation(string moduleId, CancellationToken cancellationToken) =>
        _activation.Value = new Activation(moduleId, cancellationToken);

    internal bool AllowsInteraction(string moduleId) => _activation.Value?.Allows(moduleId) == true;

    private int Invoke(string moduleId, Func<int> operation)
    {
        if (!Monitor.TryEnter(Gate, TimeSpan.FromMilliseconds(250)))
            throw new SecretInteractionRequiredException();
        try
        {
            if (AllowsInteraction(moduleId)) return operation();
            ThrowIfFailed(MacNative.GetKeychainInteraction(out var previous), "query interaction");
            if (previous == 0) return operation();
            ThrowIfFailed(MacNative.SetKeychainInteraction(0), "disable interaction");
            try { return operation(); }
            finally { ThrowIfFailed(MacNative.SetKeychainInteraction(previous), "restore interaction"); }
        }
        finally { Monitor.Exit(Gate); }
    }

    public Task<SecretReference> SaveAsync(
        string moduleId,
        string name,
        string secret,
        CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        EnsureMacOS();
        var reference = SecretReference.Create(moduleId, name);
        ThrowIfFailed(Invoke(moduleId, () => MacNative.SaveKeychainSecret(ServiceName, Account(moduleId, name), secret)), "save");
        return Task.FromResult(reference);
    }

    public Task<string?> ReadAsync(SecretReference reference, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        EnsureMacOS();
        if (!reference.TryGetParts(out var moduleId, out var name))
        {
            throw new ArgumentException("Secret reference is invalid.", nameof(reference));
        }

        nint value = 0;
        var status = Invoke(moduleId, () => MacNative.ReadKeychainSecret(ServiceName, Account(moduleId, name), out value));
        if (status == ItemNotFound)
        {
            return Task.FromResult<string?>(null);
        }
        ThrowIfFailed(status, "read");
        try
        {
            return Task.FromResult<string?>(Marshal.PtrToStringUTF8(value));
        }
        finally
        {
            if (value != 0)
            {
                MacNative.Free(value);
            }
        }
    }

    public Task DeleteAsync(SecretReference reference, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        EnsureMacOS();
        if (!reference.TryGetParts(out var moduleId, out var name))
        {
            throw new ArgumentException("Secret reference is invalid.", nameof(reference));
        }

        var status = Invoke(moduleId, () => MacNative.DeleteKeychainSecret(ServiceName, Account(moduleId, name)));
        if (status != ItemNotFound)
        {
            ThrowIfFailed(status, "delete");
        }
        return Task.CompletedTask;
    }

    private static string Account(string moduleId, string name) => $"{moduleId}/{name}";

    private static void EnsureMacOS()
    {
        if (!OperatingSystem.IsMacOS())
        {
            throw new PlatformNotSupportedException("Keychain requires macOS.");
        }
    }

    internal static void ThrowIfFailed(int status, string operation)
    {
        // Interaction not allowed / required, authentication failed or user cancelled.
        // None of these is a missing item. Never regenerate a paired device identity.
        if (status is -25308 or -25315 or -25293 or -128)
            throw new SecretInteractionRequiredException();
        if (status != 0)
        {
            throw new InvalidOperationException($"macOS Keychain {operation} failed with OSStatus {status}.");
        }
    }
}
