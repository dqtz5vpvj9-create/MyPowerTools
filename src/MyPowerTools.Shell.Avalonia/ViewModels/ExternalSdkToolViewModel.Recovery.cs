using MyPowerTools.Shell.Avalonia.Services;
using MyPowerTools.AvaloniaSdk;

namespace MyPowerTools.Shell.Avalonia.ViewModels;

/// <summary>Recovery state for an unreachable tool surface (docs/desktop/ui-recovery-contract.md).</summary>
public sealed partial class ExternalSdkToolViewModel
{
    private const string ReloadSurfaceLabel = "Reload tool";
    private string _recoveryActionLabel = ReloadSurfaceLabel;
    private string _surfaceDetails = "";
    private string _recoveryHint = "Reloads this tool.";
    private string _recoveryAttemptText = "";
    private string _recoveryProgressText = "";
    private bool _isRecovering;
    internal Func<bool>? TryRecoverOpeningSurface { get; set; }
    internal Action? SurfaceReady { get; set; }

    internal void ReviveFailedWebSurface()
    {
        if (_webSurfaceSession is { } session &&
            (IsSurfaceFailed || session.State is MptWebSurfaceState.Failed or MptWebSurfaceState.Unavailable))
        {
            if (TryRecoverOpeningSurface?.Invoke() == true)
                ReportSurface("loading", "Reconnecting to the tool…");
            else
                ReloadWebSurface();
        }
    }

    internal bool ReloadWebSurface()
    {
        if (_webSurfaceSession is not { } session) return false;
        session.Reload();
        // A host without a web engine can reject reload without emitting a state change.
        if (session.State is MptWebSurfaceState.Failed or MptWebSurfaceState.Unavailable)
            ReportSurface(ToSurfaceState(session.State), SurfaceDetails, allowAutomaticRecovery: false);
        return true;
    }

    internal void ResetRecoveryPresentation()
    {
        RecoveryActionLabel = ReloadSurfaceLabel;
        RecoveryHint = "Reloads this tool.";
        RecoveryAttemptText = "";
    }

    public string SurfaceDetails
    {
        get => _surfaceDetails;
        private set
        {
            if (SetProperty(ref _surfaceDetails, value))
            {
                OnPropertyChanged(nameof(HasSurfaceDetails));
            }
        }
    }

    public bool HasSurfaceDetails => !string.IsNullOrWhiteSpace(SurfaceDetails);

    public string RecoveryActionLabel
    {
        get => _recoveryActionLabel;
        private set => SetProperty(ref _recoveryActionLabel, value);
    }

    public string RecoveryHint
    {
        get => _recoveryHint;
        private set => SetProperty(ref _recoveryHint, value);
    }

    public string RecoveryAttemptText
    {
        get => _recoveryAttemptText;
        private set
        {
            if (SetProperty(ref _recoveryAttemptText, value))
            {
                OnPropertyChanged(nameof(HasRecoveryAttemptText));
            }
        }
    }

    public bool HasRecoveryAttemptText => RecoveryAttemptText.Length > 0;

    public string RecoveryProgressText
    {
        get => _recoveryProgressText;
        private set => SetProperty(ref _recoveryProgressText, value);
    }

    public bool IsRecovering
    {
        get => _isRecovering;
        private set
        {
            if (SetProperty(ref _isRecovering, value))
            {
                OnPropertyChanged(nameof(IsRecoveryIdle));
            }
        }
    }

    public bool IsRecoveryIdle => !IsRecovering;

    internal void BeginRecovery()
    {
        RecoveryProgressText = "Working…";
        IsRecovering = true;
    }

    internal void ReportRecoveryProgress(string text) => RecoveryProgressText = text;

    internal void EndRecovery() => IsRecovering = false;

    internal void ApplyRecoveryPresentation(ShellRecoveryPresentation presentation)
    {
        RecoveryActionLabel = presentation.ActionLabel == ShellRecoveryPlan.ActionLabel(ShellRecoveryStep.Reload, ShellFailureSource.Runner)
            ? ReloadSurfaceLabel
            : presentation.ActionLabel;
        RecoveryHint = presentation.ActionHint;
        RecoveryAttemptText = presentation.AttemptText;
    }
}
