using System.Runtime.InteropServices;
using System.Runtime.Versioning;
using System.Security.Cryptography;
using System.Text;

namespace MyPowerTools.ServiceManager.Server;

/// <summary>Check one already image-matched macOS worker before considering it for re-adoption.</summary>
internal static class MacUnitArguments
{
    private const int CtlKern = 1;
    private const int KernArgMax = 8;
    private const int KernProcArgs2 = 49;

    [SupportedOSPlatform("macos")]
    public static unsafe bool Matches(int pid, IReadOnlyList<string> expected)
    {
        int* mib = stackalloc int[] { CtlKern, KernArgMax, pid };
        int capacity = 0;
        nuint size = sizeof(int);
        if (Sysctl(mib, 2, &capacity, &size, null, 0) != 0 || size != sizeof(int) ||
            capacity is <= 0 or > 16 * 1024 * 1024)
        {
            return false;
        }

        // As in Apple's ps, read argc, skip the saved exec_path and its padding, then
        // consume just argv. Never log the block or decode anything after the last argument.
        mib[1] = KernProcArgs2;
        size = (nuint)capacity;
        var buffer = (byte*)NativeMemory.Alloc(size);
        try
        {
            return Sysctl(mib, 3, buffer, &size, null, 0) == 0 &&
                   size <= (nuint)capacity &&
                   MatchesArguments(new ReadOnlySpan<byte>(buffer, (int)size), expected);
        }
        finally
        {
            CryptographicOperations.ZeroMemory(new Span<byte>(buffer, capacity));
            NativeMemory.Free(buffer);
        }
    }

    internal static bool MatchesArguments(ReadOnlySpan<byte> block, IReadOnlyList<string> expected)
    {
        if (block.Length < sizeof(int) || BitConverter.ToInt32(block) != expected.Count + 1)
            return false;

        var rest = block[sizeof(int)..];
        var pathEnd = rest.IndexOf((byte)0);
        if (pathEnd <= 0)
            return false;

        rest = rest[pathEnd..].TrimStart((byte)0);
        var nameEnd = rest.IndexOf((byte)0);
        if (nameEnd <= 0)
            return false;

        rest = rest[(nameEnd + 1)..];
        foreach (var argument in expected)
        {
            var end = rest.IndexOf((byte)0);
            if (end < 0 || !rest[..end].SequenceEqual(Encoding.UTF8.GetBytes(argument)))
                return false;
            rest = rest[(end + 1)..];
        }

        return true;
    }

    [DllImport("/usr/lib/libSystem.B.dylib", EntryPoint = "sysctl")]
    private static extern unsafe int Sysctl(int* name, uint length, void* output, nuint* size, void* input, nuint inputSize);
}
