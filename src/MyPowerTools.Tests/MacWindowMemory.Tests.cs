using MyPowerTools.Shell.Avalonia.Services;
using Xunit;

namespace MyPowerTools.Tests;

public sealed class MacWindowMemoryTests
{
    [Fact]
    public void SmallMachinesAndCompactBundlesDefaultOnAndRememberAnExplicitChoice()
    {
        const long gib = 1024L * 1024 * 1024;
        Assert.True(MacMemoryPreference.DefaultEnabled(false, 8 * gib));
        Assert.False(MacMemoryPreference.DefaultEnabled(false, 16 * gib));
        Assert.False(MacMemoryPreference.DefaultEnabled(false, 0));
        Assert.True(MacMemoryPreference.DefaultEnabled(true, 16 * gib));
        var directory = Directory.CreateTempSubdirectory("mpt-mac-preference-");
        try
        {
            var path = Path.Combine(directory.FullName, "memory");
            var preference = new MacMemoryPreference(path, true);
            var changes = 0;
            preference.Changed += () => changes++;
            preference.Save(false);
            preference.Save(false);
            Assert.Equal(1, changes);
            Assert.False(new MacMemoryPreference(path, true).Enabled);
            preference.Save(true);
            Assert.True(new MacMemoryPreference(path, false).Enabled);
            File.WriteAllText(path, "truncated");
            Assert.False(new MacMemoryPreference(path, false).Enabled);
        }
        finally
        {
            directory.Delete(recursive: true);
        }
    }

    [Fact]
    public void DisablingRestoresCacheLimitsOnceAndCancelsThePendingTrim()
    {
        Action? pending = null;
        var restored = 0;
        var memory = new MacWindowMemory(callback =>
        {
            pending = callback;
            return new Cancel(() => { });
        }, () => Assert.Fail("A disabled preference must cancel pending work"), () => restored++);
        memory.SetHidden(true);
        memory.Dispose();
        memory.Dispose();
        pending!();
        Assert.Equal(1, restored);
    }

    [Fact]
    public void RestoringOrClosingCancelsQueuedWorkEvenAfterTheTimerFires()
    {
        var callbacks = new List<Action>();
        var trims = 0;
        var cancellations = 0;
        using var memory = new MacWindowMemory(callback =>
        {
            callbacks.Add(callback);
            return new Cancel(() => cancellations++);
        }, () => trims++);

        memory.SetHidden(false);
        Assert.Empty(callbacks);
        memory.SetHidden(true);
        memory.SetHidden(true);
        Assert.Single(callbacks);
        memory.SetHidden(false);
        memory.SetHidden(true);
        callbacks[0]();
        Assert.Equal(0, trims);
        callbacks[1]();
        callbacks[1]();
        memory.SetHidden(true);
        Assert.Equal(1, trims);
        Assert.Equal(2, callbacks.Count);
        memory.SetHidden(false);
        memory.SetHidden(true);
        memory.Dispose();
        callbacks[2]();
        Assert.Equal(2, cancellations);
        Assert.Equal(1, trims);
    }

    [Fact]
    public void ApplicationHideAndWindowMinimizeShareOneTimerAndBothMustClearToRestore()
    {
        var callbacks = new List<Action>();
        var trims = 0;
        using var memory = new MacWindowMemory(callback =>
        {
            callbacks.Add(callback);
            return new Cancel(() => { });
        }, () => trims++);
        memory.SetApplicationHidden(true);
        memory.SetHidden(true);
        memory.SetApplicationHidden(false);
        Assert.Single(callbacks)();
        Assert.Equal(1, trims);
        memory.SetHidden(false);
        memory.SetApplicationHidden(true);
        memory.SetApplicationHidden(false);
        callbacks[1]();
        Assert.Equal(1, trims);
    }

    private sealed class Cancel(Action action) : IDisposable
    {
        public void Dispose() => action();
    }
}
