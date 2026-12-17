using System.Reflection;
using System.Reflection.Metadata;
using System.Reflection.PortableExecutable;
using System.Xml.Linq;

// Inspect only compile-time inputs, never load or run a plugin. Reflection-based
// JSON in linked tools needs DTO constructors and accessors, including private
// nested records and anonymous results. Do not root every implementation method.
internal static class RunnerJsonContracts
{
    private static readonly string[] Inputs =
    [
        "MyPowerTools.Runner", "MyPowerTools.Runtime", "MyPowerTools.Packaging",
        "MyPowerTools.Abstractions", "MyPowerTools.Platform.Abstractions", "MyPowerTools.Platform.Mac",
        "AdbForwarder.MyPowerTools", "DoubaoAgent.MyPowerTools", "FileTransfer.Core",
        "FileTransfer.MyPowerTools", "PasteImage.MyPowerTools", "RemoteToolGateway.Core",
        "RemoteToolGateway.MyPowerTools", "ScreenEase.MyPowerTools", "Screenshot.MyPowerTools",
        "SmartBirdThermostat.MyPowerTools"
    ];

    internal static void Write(string directory, string destination)
    {
        var root = new XElement("linker");
        foreach (var input in Inputs)
        {
            using var file = File.OpenRead(Path.Combine(directory, input + ".dll"));
            using var pe = new PEReader(file);
            var reader = pe.GetMetadataReader();
            var assembly = new XElement("assembly", new XAttribute("fullname", input));
            foreach (var handle in reader.TypeDefinitions)
            {
                var type = reader.GetTypeDefinition(handle);
                if ((type.Attributes & (TypeAttributes.Interface | TypeAttributes.Abstract)) != 0) continue;
                var accessors = new HashSet<string>(StringComparer.Ordinal);
                bool data = false;
                foreach (var field in type.GetFields())
                {
                    var name = reader.GetString(reader.GetFieldDefinition(field).Name);
                    if (name.EndsWith(">k__BackingField", StringComparison.Ordinal) ||
                        name.EndsWith(">i__Field", StringComparison.Ordinal)) data = true;
                }
                if (!data) continue;
                foreach (var property in type.GetProperties())
                {
                    var pair = reader.GetPropertyDefinition(property).GetAccessors();
                    foreach (var accessor in new[] { pair.Getter, pair.Setter })
                    {
                        if (accessor.IsNil) continue;
                        var method = reader.GetMethodDefinition(accessor);
                        if ((method.Attributes & (MethodAttributes.MemberAccessMask | MethodAttributes.Static)) == MethodAttributes.Public)
                            accessors.Add(reader.GetString(method.Name));
                    }
                }
                if (accessors.Count == 0) continue;
                accessors.Add(".ctor");
                assembly.Add(new XElement("type", new XAttribute("fullname", FullName(reader, type)),
                    accessors.Order(StringComparer.Ordinal).Select(n => new XElement("method", new XAttribute("name", n)))));
            }
            if (assembly.HasElements) root.Add(assembly);
        }
        root.Save(destination);
        Console.WriteLine($"Generated JSON accessors for {root.Descendants("type").Count()} types.");
    }

    private static string FullName(MetadataReader reader, TypeDefinition type)
    {
        var name = reader.GetString(type.Name);
        if (type.IsNested) return FullName(reader, reader.GetTypeDefinition(type.GetDeclaringType())) + "/" + name;
        var ns = reader.GetString(type.Namespace);
        return ns.Length == 0 ? name : ns + "." + name;
    }
}
