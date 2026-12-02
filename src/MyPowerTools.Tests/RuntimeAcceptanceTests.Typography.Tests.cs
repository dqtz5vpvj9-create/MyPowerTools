using System.Globalization;
using System.Xml.Linq;

namespace MyPowerTools.Tests;

public sealed partial class RuntimeAcceptanceTests
{
    [Fact]
    public void Typography_allows_natural_line_height_and_pairs_semantic_text_metrics()
    {
        var theme = XElement.Load(Path.Combine(Root, "src", "MyPowerTools.UI", "Themes", "MptTypography.axaml"));
        XNamespace ui = theme.Name.Namespace;
        XNamespace xaml = "http://schemas.microsoft.com/winfx/2006/xaml";
        var metrics = theme.Element(ui + "Styles.Resources")!.Elements(xaml + "Double")
            .ToDictionary(e => (string)e.Attribute(xaml + "Key")!, e => (double)e);
        var styles = theme.Elements(ui + "Style").ToLookup(e => (string)e.Attribute("Selector")!);

        foreach (var selector in new[] { "TextBlock", "SelectableTextBlock" })
        {
            var setters = styles[selector].SelectMany(style => style.Elements(ui + "Setter"));
            Assert.DoesNotContain(setters, s => (string?)s.Attribute("Property") == "LineHeight");
        }

        string[] semanticClasses = ["MptPageTitle", "MptPageSubtitle", "MptSectionTitle", "MptCardTitle", "MptBody", "MptMeta", "MptMono"];
        foreach (var name in semanticClasses)
        {
            Assert.Contains(styles["TextBlock." + name].SelectMany(style => style.Elements(ui + "Setter")),
                s => (string?)s.Attribute("Property") == "LineHeight");
        }

        foreach (var style in theme.Elements(ui + "Style"))
        {
            var setters = style.Elements(ui + "Setter").ToDictionary(s => (string)s.Attribute("Property")!, s => (string)s.Attribute("Value")!);
            if (setters.TryGetValue("LineHeight", out var height))
            {
                Assert.True(Resolve(height) >= Resolve(setters["FontSize"]) * 1.25,
                    $"Insufficient line height in {style.Attribute("Selector")?.Value}");
            }
        }

        double Resolve(string value)
        {
            const string prefix = "{DynamicResource ";
            return value.StartsWith(prefix, StringComparison.Ordinal) && value.EndsWith('}')
                ? metrics[value[prefix.Length..^1]]
                : double.Parse(value, CultureInfo.InvariantCulture);
        }
    }
}
