using ImeManager.MyPowerTools;

namespace ImeManager.Tests;

public sealed class ApplyLivenessTests
{
    private const string Original = "0409:00000409";
    private const string Added = "0804:00000804";
    private sealed class Platform : IInputMethodPlatform
    {
        public HashSet<string> Enabled = [Original];
        public string Default = Original;
        public bool RejectDisable;
        public int Notifications;
        public bool IsSupported => true;
        public InputMethodSnapshot ReadSnapshot(InputMethodReadOptions options) =>
            new("windows", Enabled.Select(tip => new InputMethodInfo(tip, 0, "", "", InputMethodKind.KeyboardLayout,
                true, tip == Default, default, default, 0)).ToArray(), [], Default, SwitchHotkeys.WindowsDefault);
        public void Enable(string tip) => Enabled.Add(tip);
        public void Disable(string tip)
        {
            if (RejectDisable) throw new IOException("profile locked");
            Enabled.Remove(tip);
        }
        public void SetDefault(string tip) => Default = tip;
        public void SetHotkeys(SwitchHotkeys hotkeys) { }
        public void NotifyChanged() => Notifications++;
        public void WriteEnabledOrder(IReadOnlyList<string> tips) { }
    }

    [Fact]
    public void Rollback_continues_after_an_independent_restore_step_fails()
    {
        var platform = new Platform();
        var catalog = new InputMethodCatalog(platform);
        var desired = new InputMethodPlan([Added], Added, SwitchHotkeys.WindowsDefault);
        var error = Assert.Throws<InvalidOperationException>(() => catalog.Apply(desired,
            persistSettings: () => { platform.RejectDisable = true; throw new IOException("settings denied"); }));
        Assert.Contains("profile locked", error.Message);
        Assert.Equal(Original, platform.Default);
        Assert.Equal(2, platform.Notifications);
    }

    [Fact]
    public void Mapping_write_failure_restores_membership_and_default()
    {
        var platform = new Platform();
        var catalog = new InputMethodCatalog(platform);
        var desired = new InputMethodPlan([Added], Added, SwitchHotkeys.WindowsDefault);
        Assert.Throws<InvalidOperationException>(() => catalog.Apply(desired,
            persistSettings: () => throw new IOException("denied")));
        Assert.Equal([Original], platform.Enabled.ToArray());
        Assert.Equal(Original, platform.Default);
    }

    [Fact]
    public void Stale_editor_cannot_remove_an_externally_added_layout()
    {
        var platform = new Platform();
        var catalog = new InputMethodCatalog(platform);
        var baseline = InputMethodPlanner.FromSnapshot(catalog.Read());
        platform.Enable(Added);
        Assert.Throws<InvalidOperationException>(() => catalog.Apply(baseline, expected: baseline));
        Assert.Contains(Added, platform.Enabled);
    }
}
