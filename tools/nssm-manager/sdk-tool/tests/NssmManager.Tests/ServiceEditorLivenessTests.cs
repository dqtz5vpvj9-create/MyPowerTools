using System.Text.Json;
using MyPowerTools.Abstractions;
using MyPowerTools.AvaloniaSdk;
using NssmManager.Contracts;
using NssmManager.Tool;

namespace NssmManager.Tests;

public sealed class ServiceEditorLivenessTests
{
    [Fact]
    public async Task Outstanding_consent_does_not_hold_the_caller_after_cancellation()
    {
        var release = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        using var cancellation = new CancellationTokenSource();
        var entered = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var launch = NssmManager.Runtime.NssmElevatedClient.AwaitLaunchAsync(() =>
        {
            entered.SetResult();
            release.Task.WaitAsync(TimeSpan.FromSeconds(10)).GetAwaiter().GetResult();
            throw new OperationCanceledException();
        }, cancellation.Token);
        try
        {
            await entered.Task.WaitAsync(TimeSpan.FromSeconds(3));
            cancellation.Cancel();
            await Assert.ThrowsAnyAsync<OperationCanceledException>(() => launch.WaitAsync(TimeSpan.FromSeconds(3)));
        }
        finally { release.TrySetResult(); }
    }

    [Fact]
    public async Task Failed_service_read_invalidates_previous_editor_and_releases_busy()
    {
        var service = new NssmServiceSnapshot("mpt-test-missing", "", "", "", "", NssmServiceState.Running,
            NssmStartupType.Manual, 0, true, true);
        var fail = false;
        using var model = new NssmManagerViewModel(new MptAvaloniaSurfaceContext("nssm-manager", "", "", "",
            (cmd, args, token) =>
            {
                object payload = cmd.EndsWith(".list") ? new[] { service } : new NssmServiceConfiguration { Name = service.Name };
                if (fail && cmd.EndsWith(".get")) throw new OperationCanceledException();
                var output = JsonSerializer.Serialize(new { result = new { state = "ready", payload } });
                return Task.FromResult(new CommandExecutionResult("", cmd, "", true, output));
            }, null!, null!, _ => {}));
        await model.RefreshAsync();
        Assert.True(model.CanEdit);
        model.Application = "unsaved app";
        service = service with { State = NssmServiceState.Stopped };
        await model.StatusChangedAsync();
        Assert.True(model.CanStart);
        Assert.False(model.CanStop);
        Assert.Equal("unsaved app", model.Application);
        fail = true;
        await model.RefreshAsync();
        Assert.False(model.Busy);
        Assert.False(model.CanEdit);
        Assert.False(model.CanStop);
        fail = false;
        await model.RefreshAsync();
        Assert.True(model.CanEdit);
    }
}
