using System.Windows.Input;
using MyPowerTools.Shell.Avalonia.Services;

namespace MyPowerTools.Shell.Avalonia.ViewModels;

public sealed class GeneralSettingsViewModel : ShellPageViewModel
{
    private readonly Func<string, Task> _selectTheme;
    private ThemeChoiceViewModel _selectedTheme;
    private string _themeApplyStatus = "";
    private string? _memoryError;

    public GeneralSettingsViewModel(
        string selectedTheme,
        Func<string, Task> selectTheme,
        Func<Task> openSystem,
        DevSourceSyncService? devSource = null,
        IReadOnlyList<GlobalHotkeyViewModel>? globalHotkeys = null,
        Func<Task>? openShortcuts = null,
        Func<Task>? openComponents = null)
        : base("Settings", "Make MyPowerTools work the way you like.", "ready")
    {
        _selectTheme = selectTheme ?? throw new ArgumentNullException(nameof(selectTheme));
        ArgumentNullException.ThrowIfNull(openSystem);

        Themes =
        [
            new ThemeChoiceViewModel(
                ShellAppearanceService.SystemTheme,
                "Use system setting",
                "Follow your device’s light or dark appearance."),
            new ThemeChoiceViewModel(
                ShellAppearanceService.LightTheme,
                "Light",
                "Keep MyPowerTools in light appearance."),
            new ThemeChoiceViewModel(
                ShellAppearanceService.DarkTheme,
                "Dark",
                "Keep MyPowerTools in dark appearance.")
        ];

        _selectedTheme = Themes.FirstOrDefault(choice =>
            string.Equals(choice.Id, selectedTheme, StringComparison.OrdinalIgnoreCase))
            ?? Themes[0];
        OpenComponentsCommand = new AsyncRelayCommand(openComponents ?? openSystem);
        OpenSystemCommand = new AsyncRelayCommand(openSystem);
        OpenShortcutsCommand = new AsyncRelayCommand(openShortcuts ?? (() => Task.CompletedTask));
        DevSource = devSource is null ? null : new DevSourceSettingsViewModel(devSource);
        GlobalHotkeys = globalHotkeys ?? [];
        var conflicts = GlobalHotkeys.Count(hotkey => hotkey.IsConflict);
        GlobalHotkeyStatusText = conflicts > 0
            ? $"{GlobalHotkeys.Count} shortcuts - {conflicts} conflict{(conflicts == 1 ? "" : "s")}"
            : $"{GlobalHotkeys.Count} shortcut{(GlobalHotkeys.Count == 1 ? "" : "s")}";
    }

    /// <summary>
    /// Every registered global hotkey across modules plus the built-in command
    /// palette (PowerToys Keyboard Manager style overview). Editing happens on
    /// each module's settings page.
    /// </summary>
    public IReadOnlyList<GlobalHotkeyViewModel> GlobalHotkeys { get; }
    public bool HasGlobalHotkeys => GlobalHotkeys.Count > 0;
    public string GlobalHotkeyStatusText { get; }

    public bool ShowMacMemoryMode => OperatingSystem.IsMacOS();
    public bool MacMemoryMode
    {
        get => MacWindowMemory.Enabled;
        set
        {
            if (!ShowMacMemoryMode || value == MacMemoryMode) return;
            try
            {
                MacMemoryPreference.Current.Save(value);
                _memoryError = null;
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException)
            {
                _memoryError = $"无法保存设置，已保留原有选项。{error.Message}";
            }
            OnPropertyChanged();
            OnPropertyChanged(nameof(MacMemoryHint));
            OnPropertyChanged(nameof(ShowMacClosePreference));
        }
    }
    public bool ShowMacClosePreference => MacMemoryMode && MacMemoryPreference.IsCompactBundle;
    public bool ExitMacUiOnClose
    {
        get => OperatingSystem.IsMacOS() && MacMemoryPreference.ClosePreference.Enabled;
        set
        {
            if (!ShowMacClosePreference || value == ExitMacUiOnClose) return;
            try
            {
                MacMemoryPreference.ClosePreference.Save(value);
                _memoryError = null;
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException)
            {
                _memoryError = $"无法保存关闭窗口的设置。{error.Message}";
            }
            OnPropertyChanged();
            OnPropertyChanged(nameof(MacMemoryHint));
        }
    }
    public string MacMemoryHint => _memoryError ?? (MacMemoryMode
        ? "隐藏或最小化 20 秒后释放绘图缓存，保留当前页面和后台任务。"
        : "保留常规绘图缓存，减少恢复窗口时的重新绘制。")
        + " GPU 缓存上限在下次启动时生效。";
    public string BackgroundDescription => OperatingSystem.IsAndroid()
        ? "在工具中开启需要的后台任务。" : "Closing the window doesn't quit MyPowerTools. Your tools keep working in the background.";
    public string BackgroundLocation => OperatingSystem.IsAndroid() ? "运行通知" : "Find it in the notification area";
    public string BackgroundHint => OperatingSystem.IsAndroid()
        ? "开启接收等后台任务后，可从通知返回 MyPowerTools 或停止任务。" : "Click the MyPowerTools icon near the clock to reopen it, or right-click it to quit.";
    public IReadOnlyList<ThemeChoiceViewModel> Themes { get; }
    public ICommand OpenComponentsCommand { get; }
    public ICommand OpenSystemCommand { get; }
    public ICommand OpenShortcutsCommand { get; }
    public DevSourceSettingsViewModel? DevSource { get; }
    public string ThemeSummary => SelectedTheme.Description;

    public ThemeChoiceViewModel SelectedTheme
    {
        get => _selectedTheme;
        set
        {
            if (value is null || !SetProperty(ref _selectedTheme, value))
            {
                return;
            }

            OnPropertyChanged(nameof(ThemeSummary));
            _ = ApplyThemeAsync(value);
        }
    }

    public string ThemeApplyStatus
    {
        get => _themeApplyStatus;
        private set => SetProperty(ref _themeApplyStatus, value);
    }

    private async Task ApplyThemeAsync(ThemeChoiceViewModel theme)
    {
        ThemeApplyStatus = "Applying appearance…";
        try
        {
            await _selectTheme(theme.Id);
            ThemeApplyStatus = $"{theme.Title} applied.";
        }
        catch (Exception ex)
        {
            ThemeApplyStatus = $"Could not apply appearance: {ex.Message}";
        }
    }
}

public sealed record ThemeChoiceViewModel(string Id, string Title, string Description);
