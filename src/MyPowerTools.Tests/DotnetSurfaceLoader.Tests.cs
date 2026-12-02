using System.Reflection;
using System.Runtime.Loader;
using MyPowerTools.Shell.Avalonia.Services;

namespace MyPowerTools.Tests;

public sealed class DotnetSurfaceLoaderTests
{
    [Fact]
    public void Host_missing_an_optional_extension_probes_the_packaged_dll()
    {
        var directory = Directory.CreateTempSubdirectory();
        var extension = new AssemblyName("Avalonia.Controls.SurfaceTestExtension");
        try
        {
            var main = Path.Combine(directory.FullName, "MyPowerTools.Tests.dll");
            File.Copy(typeof(DotnetSurfaceLoaderTests).Assembly.Location, main);
            var context = new DotnetSurfaceLoader.SurfaceLoadContext(main, []);
            try
            {
                Assert.Throws<FileNotFoundException>(() => AssemblyLoadContext.Default.LoadFromAssemblyName(extension));
                // A corrupt optional DLL must be reported by the plugin probe. A host-only
                // bind would hide it and report FileNotFoundException instead.
                File.WriteAllBytes(Path.Combine(directory.FullName, extension.Name + ".dll"), [0]);
                Assert.Throws<BadImageFormatException>(() => context.LoadFromAssemblyName(extension));
            }
            finally
            {
                context.Unload();
            }
        }
        finally
        {
            directory.Delete(recursive: true);
        }
    }

    [Theory]
    [InlineData("Avalonia")]
    [InlineData("Avalonia.Base")]
    [InlineData("Avalonia.Controls")]
    [InlineData("MyPowerTools.UI")]
    [InlineData("MyPowerTools.UI.Primitives")]
    [InlineData("SkiaSharp")]
    public void Packaged_ui_assemblies_share_the_hosts_type_identity(string name)
    {
        var expected = AssemblyLoadContext.Default.LoadFromAssemblyName(new AssemblyName(name));
        var directory = Directory.CreateTempSubdirectory();
        try
        {
            var copy = Path.Combine(directory.FullName, Path.GetFileName(expected.Location));
            File.Copy(expected.Location, copy);
            var context = new DotnetSurfaceLoader.SurfaceLoadContext(copy, []);
            try
            {
                Assert.Same(expected, context.LoadFromAssemblyName(expected.GetName()));
                Assert.Empty(context.Assemblies);
            }
            finally
            {
                context.Unload();
            }
        }
        finally
        {
            directory.Delete(recursive: true);
        }
    }
}
