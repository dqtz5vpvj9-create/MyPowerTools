using System.Diagnostics;
using System.Text.Json.Nodes;
using System.Xml.Linq;
using Avalonia;
using Avalonia.Headless;
using MyPowerTools.Abstractions;
using MyPowerTools.AvaloniaSdk;
using MyPowerTools.Shell.Avalonia.Services;
using Host = MyPowerTools.Protocol.HostControl.V1;

namespace MyPowerTools.Tests;

public sealed class AllInstalledToolsLivenessTests
{
    private static readonly string Root = LocateRepository();
    private static readonly Lazy<string[]> Sources = new(() =>
        new[] { "modules", "tools", "src" }.SelectMany(name => SourceFiles(Path.Combine(Root, name)))
            .Order(StringComparer.Ordinal).ToArray());

    private static string LocateRepository()
    {
        for (var dir = new DirectoryInfo(AppContext.BaseDirectory); dir != null; dir = dir.Parent)
            if (File.Exists(Path.Combine(dir.FullName, "MyPowerTools.slnx")))
                return dir.FullName;
        throw new DirectoryNotFoundException("Cannot locate MyPowerTools.slnx from the test assembly.");
    }

    private static IEnumerable<string> SourceFiles(string directory)
    {
        foreach (var entry in new DirectoryInfo(directory).EnumerateFileSystemInfos())
        {
            if (entry is FileInfo && (entry.Name is "tool.json" or "module.json" or "unit-manifest.json"
                || entry.Extension == ".csproj"))
                yield return entry.FullName;
            if (entry is not DirectoryInfo || entry.Attributes.HasFlag(FileAttributes.ReparsePoint)
                || entry.Name.StartsWith('.') || entry.Name is "bin" or "obj" or "artifacts" or "node_modules")
                continue;
            foreach (var path in SourceFiles(entry.FullName))
                yield return path;
        }
    }

    public static IEnumerable<object[]> Manifests(string name) =>
        Sources.Value.Where(path => Path.GetFileName(path) == name)
            .Select(path => new object[] { Path.GetRelativePath(Root, path) });

    private static JsonNode Read(string path) => JsonNode.Parse(File.ReadAllText(path))!.AsObject();

    [Fact]
    public void Tool_submodules_are_present_for_discovery()
    {
        foreach (var line in File.ReadLines(Path.Combine(Root, ".gitmodules")))
        {
            var setting = line.Split('=', 2, StringSplitOptions.TrimEntries);
            if (setting is not ["path", var path] || !path.StartsWith("tools/", StringComparison.Ordinal)) continue;
            Assert.True(Sources.Value.Any(file => file.StartsWith(Path.Combine(Root,
                path.Replace('/', Path.DirectorySeparatorChar)) + Path.DirectorySeparatorChar, StringComparison.Ordinal)),
                $"Missing first-party source in {path}. Initialize the tool submodules before running the audit.");
        }
    }

    [Theory]
    [MemberData(nameof(Manifests), "module.json")]
    public void Module_bounds_restarts(string manifest)
    {
        var rules = Read(Path.Combine(Root, manifest))["runtimePolicy"]?["sidecarRules"];
        RequirePositive(rules, "restartLimit", manifest);
        RequirePositive(rules, "restartWindowSeconds", manifest);
    }

    [Theory]
    [MemberData(nameof(Manifests), "unit-manifest.json")]
    public void Service_bounds_restarts(string manifest)
    {
        var rules = Read(Path.Combine(Root, manifest))["restartPolicy"];
        RequirePositive(rules, "maxRestarts", manifest);
        RequirePositive(rules, "backoffMs", manifest);
    }

    private static void RequirePositive(JsonNode? rules, string key, string manifest) =>
        Assert.True(rules?[key] is JsonValue value && value.TryGetValue<int>(out var n) && n > 0,
            $"{manifest} requires a positive integer {key}.");

    private sealed record Route(string ToolId, string RouteId, string Assembly, string Type);

    private static IEnumerable<Route> DotnetRoutes(string manifest)
    {
        var tool = Read(manifest);
        var isDotnetTool = (string?)tool["type"] == "dotnet-surface";
        var routes = tool["routes"]?.AsArray();
        if (isDotnetTool)
            Assert.True(routes?.Count > 0, $"{manifest} requires routes.");
        var ids = new HashSet<string>(StringComparer.Ordinal);
        var dotnetCount = 0;
        foreach (var route in routes ?? [])
        {
            var id = (string?)route?["routeId"];
            Assert.True(!string.IsNullOrWhiteSpace(id) && ids.Add(id), $"{manifest} invalid route '{id}'.");
            var surface = route?["surface"];
            if (isDotnetTool)
                Assert.Contains((string?)surface?["kind"], new[] { "dotnet", "web", "native", "declarative", "headless" });
            if ((string?)surface?["kind"] != "dotnet") continue;

            var toolId = (string?)tool["toolId"];
            var assembly = (string?)surface!["assembly"];
            var type = (string?)surface["type"];
            Assert.False(string.IsNullOrWhiteSpace(toolId), manifest);
            Assert.False(string.IsNullOrWhiteSpace(type), $"{manifest} {id} needs a factory type.");
            Assert.False(string.IsNullOrWhiteSpace(assembly), $"{manifest} {id} needs an assembly.");
            assembly = assembly.Replace('\\', '/');
            Assert.True(assembly.EndsWith(".dll", StringComparison.OrdinalIgnoreCase)
                && !assembly.Contains(':') && assembly.Split('/').All(part => part is not ("" or "." or "..")),
                $"{manifest} {id} invalid relative assembly path '{assembly}'.");
            dotnetCount++;
            yield return new(toolId, id!, assembly, type);
        }
        if (isDotnetTool) Assert.True(dotnetCount > 0, $"{manifest} has no dotnet route.");
    }

    [Theory]
    [MemberData(nameof(Manifests), "tool.json")]
    public void Surface_paths_resolve_to_package_files_or_build_inputs(string manifest)
    {
        var path = Path.Combine(Root, manifest);
        var directory = Path.GetDirectoryName(path)!;
        foreach (var route in DotnetRoutes(path))
        {
            if (File.Exists(Path.Combine(directory, route.Assembly))) continue;
            // Source packages acquire their DLLs during staging. Loose SDK tools keep
            // their project-relative build output, other packages stage under surface/.
            var name = Path.GetFileNameWithoutExtension(route.Assembly);
            var project = name + ".csproj";
            var staged = route.Assembly == $"surface/{name}.dll" &&
                Sources.Value.Any(file => Path.GetFileName(file) == project);
            var parts = route.Assembly.Split('/');
            var sdkProject = Path.Combine(directory, "src", name, project);
            var loose = parts is ["src", _, "bin", "Release", _, _] && parts[1] == name
                && File.Exists(sdkProject) && XDocument.Load(sdkProject).Descendants()
                    .Where(e => e.Name.LocalName is "TargetFramework" or "TargetFrameworks")
                    .Any(e => e.Value.Split(';').Contains(parts[4]));
            Assert.True(staged || loose, $"{manifest} has no build input for {route.Assembly}.");
        }
    }

    private static string Modules => Environment.GetEnvironmentVariable("MPT_LIVENESS_MODULES") ??
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
            "Programs", "MyPowerTools", "modules");

    private sealed class InstalledFactAttribute : FactAttribute
    {
        public InstalledFactAttribute()
        {
            if (Environment.GetEnvironmentVariable("MPT_LIVENESS_MODULES") is null && !Directory.Exists(Modules))
                Skip = "Set MPT_LIVENESS_MODULES to a staged modules directory to exercise packaged factories.";
        }
    }

    public static AppBuilder BuildAvaloniaApp() => AppBuilder.Configure<Shell.Avalonia.App>()
        .UseHeadless(new AvaloniaHeadlessPlatformOptions());

    [InstalledFact]
    public async Task Installed_factories_create_controls_for_every_dotnet_route()
    {
        const string scratchVariable = "MPT_SURFACE_PROBE_SCRATCH";
        var scratch = Environment.GetEnvironmentVariable(scratchVariable);
        if (scratch != null)
        {
            // A dedicated testhost owns Avalonia's process-wide dispatcher and plugin DLL mappings.
            BuildAvaloniaApp().SetupWithoutStarting();
            ExerciseRoutes(scratch);
            return;
        }

        var temporary = Directory.CreateTempSubdirectory("mpt-route-probe-");
        try
        {
            var info = new ProcessStartInfo
            {
                FileName = Environment.GetEnvironmentVariable("DOTNET_HOST_PATH") ?? "dotnet",
                UseShellExecute = false,
                CreateNoWindow = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true
            };
            info.Environment[scratchVariable] = temporary.FullName;
            info.ArgumentList.Add("vstest");
            info.ArgumentList.Add(typeof(AllInstalledToolsLivenessTests).Assembly.Location);
            info.ArgumentList.Add("--TestCaseFilter:FullyQualifiedName=" +
                typeof(AllInstalledToolsLivenessTests).FullName + "." + nameof(Installed_factories_create_controls_for_every_dotnet_route));
            using var worker = Process.Start(info)!;
            var output = worker.StandardOutput.ReadToEndAsync();
            var error = worker.StandardError.ReadToEndAsync();
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(45));
            try
            {
                await worker.WaitForExitAsync(timeout.Token);
            }
            catch (OperationCanceledException)
            {
                worker.Kill(entireProcessTree: true);
                await worker.WaitForExitAsync();
                var progress = Path.Combine(temporary.FullName, "progress");
                throw new TimeoutException("Surface probe timed out at " +
                    (File.Exists(progress) ? File.ReadAllText(progress) : "testhost startup"));
            }
            var report = await output + await error;
            Assert.True(worker.ExitCode == 0 && File.Exists(Path.Combine(temporary.FullName, "passed")), report);
        }
        finally
        {
            temporary.Delete(recursive: true);
        }
    }

    private static void ExerciseRoutes(string scratch)
    {
        var manifests = Directory.GetFiles(Modules, "tool.json", SearchOption.AllDirectories);
        Assert.NotEmpty(manifests);
        var loader = new DotnetSurfaceLoader(Path.Combine(scratch, "shadow"));
        var errors = new List<string>();
        var count = 0;
        foreach (var manifest in manifests.Order(StringComparer.Ordinal))
        {
            foreach (var route in DotnetRoutes(manifest))
            {
                count++;
                var label = $"{route.ToolId}/{route.RouteId} [{route.Type}]";
                File.WriteAllText(Path.Combine(scratch, "progress"), label);
                try
                {
                    var data = Directory.CreateDirectory(Path.Combine(scratch, $"data-{count}"));
                    var context = new MptAvaloniaSurfaceContext(route.ToolId, route.RouteId, data.FullName,
                        "light", (id, _, _) => Task.FromResult(new CommandExecutionResult("", id, "unavailable", false, "")),
                        (_, _, _) => Task.CompletedTask, new NullServiceUnitClient(route.ToolId), _ => { });
                    using var surface = loader.Load(new Host.ToolDescriptor { ToolId = route.ToolId },
                        new Host.ToolRoute { RouteId = route.RouteId, Type = route.Type,
                            Assembly = Path.Combine(Path.GetDirectoryName(manifest)!, route.Assembly) }, context);
                    Assert.NotNull(surface.Control);
                    surface.Control.Measure(new Size(1024, 768));
                    surface.Control.Arrange(new Rect(0, 0, 1024, 768));
                }
                catch (Exception ex)
                {
                    errors.Add($"{label} {ex.GetBaseException().Message}");
                }
            }
        }
        Assert.True(count > 0, "No packaged dotnet routes were exercised.");
        Assert.True(errors.Count == 0, string.Join(Environment.NewLine, errors));
        File.WriteAllText(Path.Combine(scratch, "passed"), count.ToString());
    }
}
