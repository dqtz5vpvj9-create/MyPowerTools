using System.Diagnostics;
using MyPowerTools.Ipc;
using MyPowerTools.Platform.Abstractions;
using MyPowerTools.Protocol;
using MyPowerTools.Protocol.Module.V1;

if (!OperatingSystem.IsMacOS() || args.Length != 1 || !File.Exists(args[0]) ||
    Path.GetFileName(args[0]) != "MPTAndroidTools.Runtime")
    throw new ArgumentException("Pass the path to the macOS MPTAndroidTools.Runtime executable.");

var directory = Path.Combine("/tmp", "mpt-test-" + Guid.NewGuid().ToString("N"));
Directory.CreateDirectory(directory, UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute);
var socket = Path.Combine(directory, "test.sock");
var options = new ProcessStartInfo(Path.GetFullPath(args[0]))
{
    ArgumentList = { "--socket-path", socket },
    WorkingDirectory = directory,
    UseShellExecute = false,
    CreateNoWindow = true,
    RedirectStandardInput = true,
    Environment =
    {
        ["HOME"] = directory,
        ["MPT_DATA_ROOT"] = directory,
        ["MPT_HOST_PROCESS_ID"] = Environment.ProcessId.ToString(),
        ["MPT_HOST_LIFETIME"] = "stdin"
    }
};
using var limit = new CancellationTokenSource(TimeSpan.FromSeconds(35));
var token = limit.Token;
using var host = new Process { StartInfo = options };
var started = false;
try
{
    started = host.Start();
    Require(started, "start");
    while (!File.Exists(socket) && !host.HasExited) await Task.Delay(50, token);
    Require(!host.HasExited, "socket");
    using var channel = IpcChannelFactory.ForEndpoint(new IpcEndpoint(IpcTransport.UnixDomainSocket, socket));
    var client = new ModuleControl.ModuleControlClient(channel);
    const string monitor = "android-tools.process-monitor";
    const string catalog = "android-tools.remote-commands";
    const string fixture = "mpt_process_fixture";
    foreach (var id in new[] { monitor, catalog })
    {
        var state = Path.Combine(directory, "state", "modules", id);
        var result = await client.InitializeAsync(new InitializeRequest
        {
            HostVersion = ProtocolConstants.HostVersion,
            ProtocolVersion = ProtocolConstants.ModuleProtocolVersion,
            PackageId = "android-tools-suite", ModuleId = id,
            DataDir = Path.Combine(state, "data"), CacheDir = Path.Combine(state, "cache"),
            LogDir = Path.Combine(state, "logs"), Platform = "macos"
        }, cancellationToken: token);
        Require(result.Ok, id + " initialization");
        var status = await client.GetStatusAsync(new GetStatusRequest { ModuleId = id }, cancellationToken: token);
        var commands = await client.ListCommandsAsync(new ListCommandsRequest { ModuleId = id }, cancellationToken: token);
        var settings = await client.GetSettingsAsync(new GetSettingsRequest { ModuleId = id }, cancellationToken: token);
        var schema = await client.GetSettingsSchemaAsync(new GetSettingsSchemaRequest { ModuleId = id }, cancellationToken: token);
        Require(status.ModuleId == id && commands.Commands.Count > 0 && settings.ModuleId == id && schema.ModuleId == id,
            id + " status, catalog and settings");
        if (id == catalog) Require(commands.Commands.Count > 2, "bundled command catalog");
        Console.WriteLine($"{id} commands={commands.Commands.Count}");
    }

    // Exercise JSON serialization and reload in a private state tree. No real
    // remote commands, devices, user settings or notifications are involved.
    foreach (var operation in new[] { "watch.save", "watch.list" })
    {
        var json = operation == "watch.save" ? "{\"processes\":[\"" + fixture + "\"]}" : "{}";
        Console.WriteLine("Checking " + operation);
        var reply = await client.ExecuteCommandAsync(new ExecuteCommandRequest
        {
            ModuleId = monitor, CommandId = monitor + "." + operation,
            InvocationId = Guid.NewGuid().ToString("N"),
            TypedArgs = Google.Protobuf.WellKnownTypes.Struct.Parser.ParseJson(json),
            ArgsJson = json
        }, cancellationToken: token);
        Require(reply.Success && (operation == "watch.save" || reply.Output.Contains(fixture)), operation);
    }
    using (var stream = client.SubscribeEvents(new SubscribeEventsRequest { ModuleId = monitor }, cancellationToken: token))
    {
        Require(await stream.ResponseStream.MoveNext(token) && stream.ResponseStream.Current.ModuleId == monitor,
            "initial module event");
    }
    Console.WriteLine($"Both modules live, pid={host.Id}");
    await Task.Delay(1500, token);
    foreach (var id in new[] { catalog, monitor })
        await client.DisposeAsync(new DisposeRequest { ModuleId = id }, cancellationToken: token);
    host.StandardInput.Close();
    await host.WaitForExitAsync(token);
    Require(host.ExitCode == 0, "owner pipe");
    Console.WriteLine("Android module isolation, settings, catalog, events and owner exit passed.");
}
finally
{
    if (started && !host.HasExited)
    {
        host.Kill();
        await host.WaitForExitAsync();
    }
    Directory.Delete(directory, recursive: true);
}

static void Require(bool ok, string stage)
{
    if (!ok) throw new InvalidOperationException("Android runtime probe failed at " + stage);
}
