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

[Setup]
AppId={{6A1532EA-A2F5-4C1F-AB7C-B119C9C3B54B}
AppName=MyPowerTools
AppVersion={#MyAppVersion}
AppPublisher=MyPowerTools
DefaultDirName={localappdata}\Programs\MyPowerTools
DefaultGroupName=MyPowerTools
DisableDirPage=yes
DisableProgramGroupPage=yes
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
CloseApplications=yes
CloseApplicationsFilter=MyPowerTools.exe,mpt-core.exe,mpt.exe,mpt-broker.exe,mpt-remap.exe,mpt-transfer-mcp.exe,mpt-web.exe,mpt-updater.exe,mpt-capture.exe,MyPowerTools.Shell.Avalonia.exe,MyPowerTools.Runner.exe,MyPowerTools.ServiceManager.exe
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
Source: "{#MyStagedDir}\MyPowerTools.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-core.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-broker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-remap.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-transfer-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-web.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-updater.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\mpt-capture.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#MyStagedDir}\build-provenance.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#MyStagedDir}\MyPowerTools-win-x64.manifest.json"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#MyStagedDir}\ota-signing-public-key.txt"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#MyStagedDir}\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\MyPowerTools"; Filename: "{app}\MyPowerTools.exe"; Parameters: "--data-root ""{localappdata}\MyPowerTools"""; WorkingDir: "{app}"
Name: "{autodesktop}\MyPowerTools"; Filename: "{app}\MyPowerTools.exe"; Parameters: "--data-root ""{localappdata}\MyPowerTools"""; WorkingDir: "{app}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "MyPowerTools"; ValueData: """{app}\mpt-core.exe"" --data-root ""{localappdata}\MyPowerTools"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\MyPowerTools.exe"; Parameters: "--data-root ""{localappdata}\MyPowerTools"""; Description: "启动 MyPowerTools"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; Only remove the application install root; preserve %LOCALAPPDATA%\MyPowerTools user data.
Type: filesandordirs; Name: "{app}"

[Code]
var
  LegacyBackupPath: String;
  OldInstallDir: String;
  LegacyDetected: Boolean;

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

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExpectedDir: String;
  TargetDir: String;
begin
  ExpectedDir := RemoveBackslashUnlessRoot(CanonicalAppDir);
  TargetDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  if CompareText(TargetDir, ExpectedDir) <> 0 then
    Result := 'MyPowerTools 必须安装到当前用户目录：' + ExpectedDir
  else
    Result := '';
end;

procedure StopProcessesUnderRoot(const Root: String);
var
  Locator, Service, Items, Item: Variant;
  Index, Count, ResultCode: Integer;
  Prefix, Path, ProcessIds: String;
begin
  Prefix := AddBackslash(RemoveBackslashUnlessRoot(Root));
  ProcessIds := '';
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Service := Locator.ConnectServer('.', 'root\CIMV2');
    Items := Service.ExecQuery('SELECT ProcessId, ExecutablePath FROM Win32_Process');
    Count := Items.Count;
    for Index := 0 to Count - 1 do begin
      Item := Items.ItemIndex(Index);
      if VarIsNull(Item.ExecutablePath) or VarIsEmpty(Item.ExecutablePath) then
        continue;
      Path := Item.ExecutablePath;
      if (Length(Path) > Length(Prefix)) and
         (CompareText(Copy(Path, 1, Length(Prefix)), Prefix) = 0) and
         (CompareText(Copy(ExtractFileName(Path), 1, 5), 'unins') <> 0) then
        ProcessIds := ProcessIds + ' /PID ' + IntToStr(Item.ProcessId);
    end;
  except
    Log('Process enumeration through WMI failed: ' + GetExceptionMessage);
  end;
  if ProcessIds <> '' then
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /T' + ProcessIds, '', SW_HIDE,
      ewWaitUntilTerminated, ResultCode);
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
begin
  if CurStep = ssInstall then begin
    OldInstallDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
    StopProcessesUnderRoot(OldInstallDir);
    LegacyDetected :=
      FileExists(AddBackslash(OldInstallDir) + 'Shell\MyPowerTools.Shell.Avalonia.exe') or
      DirExists(AddBackslash(OldInstallDir) + 'Runtime\dotnet');
    if LegacyDetected then begin
      LegacyBackupPath := OldInstallDir + '.__legacy_backup__.' +
        GetDateTimeString('yyyymmddhhnnss', '', '');
      Log('Legacy .NET installation detected; moving aside to ' + LegacyBackupPath);
      if not RenameFile(OldInstallDir, LegacyBackupPath) then
        RaiseException('无法备份旧版 .NET 安装目录：' + OldInstallDir);
    end;
    Sleep(300);
  end;
  if CurStep = ssPostInstall then
    SeedRustOtaState;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  AppDir: String;
begin
  AppDir := RemoveBackslashUnlessRoot(ExpandConstant('{app}'));
  if CurUninstallStep = usUninstall then
    StopProcessesUnderRoot(AppDir)
  else if (CurUninstallStep = usPostUninstall) and DirExists(AppDir) then begin
    DelTree(AppDir, True, True, True);
    if DirExists(AppDir) then
      RegWriteStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\RunOnce',
        'MyPowerToolsCleanup',
        '"' + ExpandConstant('{sys}\cmd.exe') + '" /d /c rd /s /q "' + AppDir + '"');
  end;
end;
