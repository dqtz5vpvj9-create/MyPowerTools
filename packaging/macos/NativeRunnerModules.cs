using System.Security.Cryptography;
using MyPowerTools.Abstractions;
using MyPowerTools.Packaging;

namespace MyPowerTools.Runner;

internal static class NativeRunnerModules
{
    // Only the exact module definitions compiled into this build can activate a
    // linked implementation. No type or assembly is resolved from a string.
    public static IMptModule Create(MptModuleDefinition module, MptEntrypointManifest entry)
    {
        using var stream = File.OpenRead(module.ManifestPath);
        var digest = Convert.ToHexString(SHA256.HashData(stream));
        if (BundledToolCatalog.Create(typeof(MptModuleManifest), digest) is not MptModuleManifest known ||
            known.Id != module.Manifest.Id || !known.Entrypoints.Any(e => e.Kind == "inproc-dotnet" &&
                e.Assembly == entry.Assembly && e.Type == entry.Type))
            throw new NotSupportedException("This module requires rebuilding the native Runner.");

        return known.Id switch
        {
            "adb-forwarder" => new AdbForwarder.MyPowerTools.AdbForwarderServiceProxyModule(),
            "doubao-agent" => new DoubaoAgent.MyPowerTools.DoubaoAgentModule(),
            "file-transfer" => new FileTransfer.MyPowerTools.FileTransferModule(),
            "paste-image" => new PasteImage.MyPowerTools.PasteImageModule(),
            "remote-tool-gateway" => new RemoteToolGateway.MyPowerTools.RemoteToolGatewayModule(),
            "screenease" => new ScreenEase.MyPowerTools.ScreenEaseServiceProxyModule(),
            "screenshot" => new Screenshot.MyPowerTools.ScreenshotModule(),
            "smartbird-thermostat" => new SmartBirdThermostat.MyPowerTools.SmartBirdThermostatModule(),
            _ => throw new NotSupportedException($"Module '{known.Id}' is not linked into this native Runner.")
        };
    }
}
