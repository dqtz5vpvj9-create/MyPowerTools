; Rust-native MyPowerTools Windows installer (zero .NET dependencies).
; Shares AppId and SetupMutex with the legacy .NET installer so upgrades replace
; the old layout safely while retaining %LOCALAPPDATA%\MyPowerTools user data.

#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif
#ifndef MyReleaseChannel
  #define MyReleaseChannel "stable"
#endif
#ifndef MyStagedDir
  #define MyStagedDir "..\..\..\artifacts\release\win-x64-rust"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\..\..\artifacts\release"
#endif
#ifndef MyRepositoryUrl
  #define MyRepositoryUrl "https://github.com/dqtz5vpvj9-create/MyPowerTools"
#endif
#ifndef MyRuntimeDir
  #define MyRuntimeDir MyStagedDir
#endif
#if !FileExists(MyRuntimeDir + "\Runtimes\Python312\python.exe") || !FileExists(MyRuntimeDir + "\Runtimes\Doubao\.venv\Scripts\mcp-server.exe") || !FileExists(MyRuntimeDir + "\Runtimes\SmartBird\test_tools\smartbird_thermostat.py") || !FileExists(MyRuntimeDir + "\Tools\AndroidPlatformTools\adb.exe")
  #error The full offline runtime payload must be staged before building Setup.
#endif

[Setup]
AppId={{6A1532EA-A2F5-4C1F-AB7C-B119C9C3B54B}
AppName=MyPowerTools
AppVersion={#MyAppVersion}
AppPublisher=MyPowerTools
DefaultDirName={localappdata}\Programs\MyPowerTools
DefaultGroupName=MyPowerTools
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableWelcomePage=yes
DisableFinishedPage=yes
UsePreviousTasks=yes
PrivilegesRequired=lowest
UsePreviousAppDir=no
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
OutputDir={#MyOutputDir}
OutputBaseFilename=MyPowerTools-Setup-{#MyAppVersion}-win-x64
UninstallDisplayIcon={app}\MyPowerTools.exe
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=no
RestartApplications=no
SetupMutex=MyPowerToolsSetupMutex,Global\MyPowerToolsSetupMutex
SetupLogging=yes
VersionInfoVersion={#MyAppVersion}.0
VersionInfoProductVersion={#MyAppVersion}

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加选项："; Flags: unchecked
Name: "autostart"; Description: "登录 Windows 后自动启动 MyPowerTools 后台核心"; GroupDescription: "附加选项："; Flags: unchecked

[InstallDelete]
; Remove stale dev-overlay marker when installing a release build.
Type: files; Name: "{app}\dev-update.manifest.json"

[Files]
Source: "{#MyStagedDir}\mpt-maintenance.exe"; DestDir: "{app}"; Flags: ignoreversion
#if FileExists(MyStagedDir + "\mpt-maintenance.pkg")
Source: "{#MyStagedDir}\mpt-maintenance.pkg"; DestDir: "{app}"; Flags: ignoreversion
#endif
Source: "{#MyStagedDir}\MyPowerTools.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-core.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-broker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-remap.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-transfer-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-web.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-updater.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-capture.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyRuntimeDir}\Runtimes\Python312\*"; DestDir: "{app}\Runtimes\Python312"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#MyRuntimeDir}\Runtimes\Doubao\*"; DestDir: "{app}\Runtimes\Doubao"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#MyRuntimeDir}\Runtimes\SmartBird\*"; DestDir: "{app}\Runtimes\SmartBird"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#MyRuntimeDir}\Tools\AndroidPlatformTools\*"; DestDir: "{app}\Tools\AndroidPlatformTools"; Flags: ignoreversion recursesubdirs
Source: "{#MyStagedDir}\mpt.exe"; DestDir: "{app}\Cli"; DestName: "MyPowerTools.Cli.exe"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt.exe"; DestDir: "{app}\TransferMcpCLI"; DestName: "MyPowerTools.Cli.exe"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-transfer-mcp.exe"; DestDir: "{app}\TransferMcp\Server"; DestName: "MyPowerTools.TransferMcp.exe"; Flags: ignoreversion
Source: "{#MyStagedDir}\build-provenance.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\MyPowerTools-win-x64.manifest.json"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#MyStagedDir}\ota-signing-public-key.txt"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#MyStagedDir}\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\MyPowerTools"; Filename: "{app}\MyPowerTools.exe"; Parameters: "--data-root ""{localappdata}\MyPowerTools"""; WorkingDir: "{app}"
Name: "{autodesktop}\MyPowerTools"; Filename: "{app}\MyPowerTools.exe"; Parameters: "--data-root ""{localappdata}\MyPowerTools"""; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "MyPowerTools"; ValueData: """{app}\mpt-core.exe"" --data-root ""{localappdata}\MyPowerTools"""; Flags: uninsdeletevalue; Tasks: autostart; Check: ShouldWriteAutostart

; Normal (non-silent) installs launch MyPowerTools.exe at the end of
; CurStepChanged(ssPostInstall), after TransferMcp\http.token restore and
; SeedRustOtaState, because DisableFinishedPage=yes suppresses [Run] postinstall.

[Code]
var
  LegacyBackupPath: String;
  OldInstallDir: String;
  LegacyDetected: Boolean;
  MaintenanceAttempted: Boolean;
  MaintenanceReady: Boolean;
  Reinstall: Boolean;
  PriorNativeLayout: Boolean;
  PriorAutostart: Boolean;

function CanonicalAppDir: String;
begin
  Result := ExpandConstant('{localappdata}\Programs\MyPowerTools');
end;

function JsonEscape(const Value: String): String;
begin
  Result := Value;
  StringChangeEx(Result, '\', '\\', True);
  StringChangeEx(Result, '"', '\"', True);
end;

function NormalizeWindowsPath(const Value: String): String;
begin
  Result := Trim(Value);
  if (Length(Result) >= 2) and (Result[1] = '"') and (Result[Length(Result)] = '"') then
    Result := Copy(Result, 2, Length(Result) - 2);
  StringChangeEx(Result, '/', '\', True);
end;

function IsOwnedInstalledExecutable(const Root, ExecutablePath: String): Boolean;
var
  Prefix, NormalizedExe: String;
begin
  Result := False;
  if (Trim(Root) = '') or (Trim(ExecutablePath) = '') then
    Exit;
  Prefix := AddBackslash(RemoveBackslashUnlessRoot(NormalizeWindowsPath(Root)));
  NormalizedExe := NormalizeWindowsPath(ExecutablePath);
  if (Length(NormalizedExe) <= Length(Prefix)) or
     (CompareText(Copy(NormalizedExe, 1, Length(Prefix)), Prefix) <> 0) then
    Exit;

  NormalizedExe := Copy(NormalizedExe, Length(Prefix) + 1, Length(NormalizedExe) - Length(Prefix));
  Result :=
    (CompareText(NormalizedExe, 'MyPowerTools.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-core.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-broker.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-remap.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-transfer-mcp.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-web.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-updater.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-capture.exe') = 0) or
    (CompareText(NormalizedExe, 'mpt-maintenance.exe') = 0) or
    (CompareText(NormalizedExe, 'Cli\MyPowerTools.Cli.exe') = 0) or
    (CompareText(NormalizedExe, 'TransferMcpCLI\MyPowerTools.Cli.exe') = 0) or
    (CompareText(NormalizedExe, 'TransferMcp\Server\MyPowerTools.TransferMcp.exe') = 0) or
    (CompareText(NormalizedExe, 'Shell\MyPowerTools.Shell.Avalonia.exe') = 0) or
    (CompareText(NormalizedExe, 'Runner\MyPowerTools.Runner.exe') = 0) or
    (CompareText(NormalizedExe, 'ServiceManager\MyPowerTools.ServiceManager.exe') = 0) or
    (CompareText(NormalizedExe, 'Broker\MyPowerTools.ElevatedBroker.exe') = 0) or
    (CompareText(NormalizedExe, 'InputRemap\MyPowerTools.InputRemapHost.exe') = 0) or
    (CompareText(NormalizedExe, 'WebToolHost\MyPowerTools.WebToolHost.exe') = 0);
end;

function HasNativeLayout(const Root: String): Boolean;
var
  Prefix: String;
begin
  Prefix := AddBackslash(RemoveBackslashUnlessRoot(NormalizeWindowsPath(Root)));
  Result := FileExists(Prefix + 'mpt-core.exe');
end;

function HasLegacyLayout(const Root: String): Boolean;
var
  Prefix: String;
begin
  Prefix := AddBackslash(RemoveBackslashUnlessRoot(NormalizeWindowsPath(Root)));
  Result := FileExists(Prefix + 'Shell\MyPowerTools.Shell.Avalonia.exe') or
    DirExists(Prefix + 'Runtime\dotnet');
end;

function HasPriorAutostartRegistration: Boolean;
begin
  Result :=
    RegValueExists(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'MyPowerTools') or
    RegValueExists(HKLM, 'Software\Microsoft\Windows\CurrentVersion\Run', 'MyPowerTools');
end;

function HasPriorInstallOrAutostart(const Root: String): Boolean;
begin
  Result := HasNativeLayout(Root) or HasLegacyLayout(Root) or
    FileExists(AddBackslash(RemoveBackslashUnlessRoot(NormalizeWindowsPath(Root))) + 'MyPowerTools.exe') or
    HasPriorAutostartRegistration;
end;

function ShouldWriteAutostart: Boolean;
begin
  Result := (not Reinstall) and (not PriorAutostart) and
    (not HasPriorAutostartRegistration);
end;

function ShouldSkipPage(PageID: Integer): Boolean;
begin
  Result := (PageID = wpSelectTasks) and
    HasPriorInstallOrAutostart(CanonicalAppDir);
end;

procedure TryGracefulNativeShutdown(const Root: String);
var
  Prefix, CoreExe, MptExe, DataRoot: String;
  ResultCode: Integer;
begin
  Prefix := AddBackslash(RemoveBackslashUnlessRoot(NormalizeWindowsPath(Root)));
  CoreExe := Prefix + 'mpt-core.exe';
  MptExe := Prefix + 'mpt.exe';
  if FileExists(CoreExe) and FileExists(MptExe) then begin
    DataRoot := ExpandConstant('{localappdata}\MyPowerTools');
    if Exec(MptExe, 'service shutdown --data-root "' + DataRoot + '"', '',
            SW_HIDE, ewWaitUntilTerminated, ResultCode) then
      Log(Format('Graceful service shutdown exited with code %d', [ResultCode]))
    else
      Log(Format('Graceful service shutdown failed to start (%d)', [ResultCode]));
    Sleep(500);
  end;
end;

procedure StopProcessesUnderRoot(const Root: String);
var
  Locator, Service, Items, Item: Variant;
  Index, Count, ResultCode: Integer;
  Path, ProcessIds: String;
begin
  ProcessIds := '';
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Service := Locator.ConnectServer('.', 'root\CIMV2');
    Items := Service.ExecQuery('SELECT ProcessId, ExecutablePath FROM Win32_Process');
    Count := Items.Count;
    for Index := 0 to Count - 1 do begin
      Item := Items.ItemIndex(Index);
      if VarIsNull(Item.ExecutablePath) or VarIsEmpty(Item.ExecutablePath) or
         VarIsNull(Item.ProcessId) or VarIsEmpty(Item.ProcessId) then
        continue;
      Path := Item.ExecutablePath;
      if IsOwnedInstalledExecutable(Root, Path) then
        ProcessIds := ProcessIds + ' /PID ' + IntToStr(Item.ProcessId);
    end;
  except
    Log('Process enumeration through WMI failed: ' + GetExceptionMessage);
  end;
  if ProcessIds <> '' then begin
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F' + ProcessIds, '', SW_HIDE,
      ewWaitUntilTerminated, ResultCode);
    Log(Format('Stopped owned executables exit %d:%s', [ResultCode, ProcessIds]));
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExpectedDir: String;
  TargetDir: String;
  MaintenanceExe, MaintenanceVerb: String;
  Code: Integer;
begin
  ExpectedDir := RemoveBackslashUnlessRoot(CanonicalAppDir);
  TargetDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  Result := '';
  if CompareText(TargetDir, ExpectedDir) <> 0 then begin
    Result := '请使用本机原有的安装位置。';
    Exit;
  end;
  PriorNativeLayout := HasNativeLayout(TargetDir);
  PriorAutostart := HasPriorAutostartRegistration;
  Reinstall := HasPriorInstallOrAutostart(TargetDir);
  if not MaintenanceAttempted then begin
    MaintenanceAttempted := True;
    ExtractTemporaryFile('mpt-maintenance.exe');
    #if FileExists(MyStagedDir + "\mpt-maintenance.pkg")
    ExtractTemporaryFile('mpt-maintenance.pkg');
    #endif
    MaintenanceExe := ExpandConstant('{tmp}\mpt-maintenance.exe');
    { Replacements always use the non-elevating verb, even if registration
      is damaged. Only the initial adoption of this installer may enroll. }
    if FileExists(AddBackslash(TargetDir) + 'mpt-maintenance.exe') or
       FileExists(ExpandConstant('{commonpf64}\MyPowerTools\Maintenance\enrolled.json')) then
      MaintenanceVerb := '--update'
    else
      MaintenanceVerb := '--ensure';
    MaintenanceReady := Exec(MaintenanceExe, MaintenanceVerb, ExpandConstant('{tmp}'),
      SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
    if MaintenanceReady then
      MaintenanceReady := Exec(MaintenanceExe, '--status', ExpandConstant('{tmp}'),
        SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
    Log(Format('Maintenance setup exit %d', [Code]));
  end;
  if not MaintenanceReady then begin
    Result := '安装已暂停。当前版本和个人设置均已保留。';
    Exit;
  end;
  if PriorNativeLayout then
    TryGracefulNativeShutdown(TargetDir);
  StopProcessesUnderRoot(TargetDir);
end;

procedure SeedRustOtaState;
var
  OtaDir, ManifestSrc, ManifestDst, ManifestSha, KeySrc, ReleaseJson: String;
  Lines: TArrayOfString;
begin
  OtaDir := ExpandConstant('{localappdata}\MyPowerTools\ota-state');
  if not ForceDirectories(OtaDir) then
    RaiseException('Unable to create OTA state directory: ' + OtaDir);

  ManifestSrc := ExpandConstant('{app}\MyPowerTools-win-x64.manifest.json');
  ManifestDst := OtaDir + '\installed-files.manifest.json';
  ManifestSha := '';
  if FileExists(ManifestSrc) then begin
    if FileCopy(ManifestSrc, ManifestDst, False) then
      ManifestSha := Lowercase(GetSHA256OfFile(ManifestDst));
  end;

  KeySrc := ExpandConstant('{app}\ota-signing-public-key.txt');
  if FileExists(KeySrc) then
    FileCopy(KeySrc, OtaDir + '\ota-signing-public-key.txt', False);

  ReleaseJson := '{' + #13#10 +
    '  "schemaVersion": 1,' + #13#10 +
    '  "product": "MyPowerTools",' + #13#10 +
    '  "version": "{#MyAppVersion}",' + #13#10 +
    '  "channel": "{#MyReleaseChannel}",' + #13#10 +
    '  "installedAt": "' + GetDateTimeString('yyyy-mm-dd', '-', ':') + 'T' +
      GetDateTimeString('hh:nn:ss', '-', ':') + 'Z",' + #13#10 +
    '  "installDir": "' + JsonEscape(ExpandConstant('{app}')) + '",' + #13#10 +
    '  "dataRoot": "' + JsonEscape(ExpandConstant('{localappdata}\MyPowerTools')) + '",' + #13#10 +
    '  "repository": "{#MyRepositoryUrl}",' + #13#10 +
    '  "manifestPath": "installed-files.manifest.json",' + #13#10 +
    '  "manifestSha256": "' + ManifestSha + '",' + #13#10 +
    '  "packageKind": "full",' + #13#10 +
    '  "distributionMode": "full",' + #13#10 +
    '  "runtimeIdentifier": "win-x64"' + #13#10 + '}';
  SetArrayLength(Lines, 1);
  Lines[0] := ReleaseJson;
  SaveStringsToUTF8FileWithoutBOM(OtaDir + '\installed-release.json', Lines, False);
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  AppExe: String;
  ResultCode: Integer;
begin
  if CurStep = ssInstall then begin
    OldInstallDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
    StopProcessesUnderRoot(OldInstallDir);
    LegacyDetected := HasLegacyLayout(OldInstallDir);
    if LegacyDetected then begin
      LegacyBackupPath := OldInstallDir + '.__legacy_backup__.' +
        GetDateTimeString('yyyymmddhhnnss', #0, #0);
      Log('Legacy .NET installation detected; moving aside to ' + LegacyBackupPath);
      if not RenameFile(OldInstallDir, LegacyBackupPath) then
        RaiseException('无法备份旧版 .NET 安装目录：' + OldInstallDir);
    end;
    Sleep(300);
  end;
  if CurStep = ssPostInstall then begin
    if LegacyDetected and FileExists(AddBackslash(LegacyBackupPath) + 'TransferMcp\http.token') and
       not FileExists(AddBackslash(OldInstallDir) + 'TransferMcp\http.token') then begin
      if not RenameFile(AddBackslash(LegacyBackupPath) + 'TransferMcp\http.token',
         AddBackslash(OldInstallDir) + 'TransferMcp\http.token') then
        RaiseException('原有传输连接恢复失败，已保留备份。');
    end;
    SeedRustOtaState;
    if not WizardSilent then begin
      AppExe := ExpandConstant('{app}\MyPowerTools.exe');
      if FileExists(AppExe) and
         not Exec(AppExe, '--data-root "' + ExpandConstant('{localappdata}\MyPowerTools') + '"',
                  ExpandConstant('{app}'), SW_SHOWNORMAL, ewNoWait, ResultCode) then
        Log(Format('Failed to launch MyPowerTools (%d)', [ResultCode]));
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  AppDir: String;
begin
  AppDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  { Let Inno remove only owned files. Preserve unknown files and the user's
    MCP identity for subsequent installations. }
  if CurUninstallStep = usUninstall then begin
    if HasNativeLayout(AppDir) then
      TryGracefulNativeShutdown(AppDir);
    StopProcessesUnderRoot(AppDir);
  end;
end;
