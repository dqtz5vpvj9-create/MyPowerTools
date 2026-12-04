#ifndef MyAppVersion
  #define MyAppVersion "0.3.26"
#endif
#ifndef VelopackSetupPath
  #define VelopackSetupPath "..\artifacts\release\velopack-stage-raw\MyPowerToolsApp-win-Setup.raw.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\artifacts\release\velopack"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "MyPowerToolsApp-win-Setup"
#endif

[Setup]
AppId={{8F9C3F3A-9D42-4B6A-B74B-91D54E3E12A4}
AppName=MyPowerTools
AppVersion={#MyAppVersion}
AppPublisher=MyPowerTools
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableWelcomePage=yes
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
DisableFinishedPage=yes
CreateAppDir=no
Uninstallable=no
CreateUninstallRegKey=no
Compression=none
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
SetupIconFile=..\assets\MyPowerTools.ico
SetupMutex=MyPowerToolsVelopackBootstrapMutex
VersionInfoVersion={#MyAppVersion}.0
VersionInfoProductVersion={#MyAppVersion}

[Files]
Source: "{#VelopackSetupPath}"; DestDir: "{tmp}"; Flags: dontcopy

[Code]
procedure StopProcessesUnderRoot(const Root: String);
var
  Locator, Service, Items, Item: Variant;
  Index, Count, ResultCode: Integer;
  Prefix, Path, ProcessIds: String;
begin
  if not DirExists(Root) then
    exit;
  Prefix := AddBackslash(RemoveBackslashUnlessRoot(Root));
  ProcessIds := '';
  try
    Locator := CreateOleObject('WbemScripting.SWbemLocator');
    Service := Locator.ConnectServer('.', 'root\CIMV2');
    Items := Service.ExecQuery('SELECT ProcessId, ExecutablePath FROM Win32_Process');
    Count := Items.Count;
    for Index := 0 to Count - 1 do
    begin
      Item := Items.ItemIndex(Index);
      if VarIsNull(Item.ExecutablePath) or VarIsEmpty(Item.ExecutablePath) then
        continue;
      Path := Item.ExecutablePath;
      if (Length(Path) > Length(Prefix)) and
         (CompareText(Copy(Path, 1, Length(Prefix)), Prefix) = 0) and
         (CompareText(ExtractFileName(Path), 'Update.exe') <> 0) then
        ProcessIds := ProcessIds + ' /PID ' + IntToStr(Item.ProcessId);
    end;
  except
    Log('WMI process enumeration failed: ' + GetExceptionMessage);
  end;
  if ProcessIds <> '' then
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /T' + ProcessIds, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure StopAllExistingMyPowerToolsProcesses;
var
  ResultCode: Integer;
  VelopackRoot: String;
  LegacyRoot: String;
begin
  VelopackRoot := ExpandConstant('{localappdata}\MyPowerToolsApp');
  LegacyRoot := ExpandConstant('{localappdata}\Programs\MyPowerTools');

  { Phase 1: stop supervisors FIRST so they cannot respawn Shell or service units. }
  Exec(ExpandConstant('{sys}\schtasks.exe'), '/End /TN "\MyPowerTools WinSpace Shift"', '',
    SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'),
    '/F /T /IM "MyPowerTools.ServiceManager.exe" /IM "MyPowerTools.Runner.exe"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(250);

  { Phase 2: stop UI hosts and every known service unit binary. }
  Exec(ExpandConstant('{sys}\taskkill.exe'),
    '/F /T /IM "MyPowerTools.Shell.Avalonia.exe" /IM "MyPowerTools.WebToolHost.exe" /IM "MyPowerTools.exe" /IM "ScreenEase.Service.exe" /IM "AdbForwarder.Service.exe" /IM "RemoteNotifications.Service.exe" /IM "DoubaoAgent.Controller.Service.exe" /IM "Xbrd.CodexQuota.Service.exe" /IM "Xbrd.Mem.Service.exe"',
    '', SW_HIDE, ewWaitUntilTerminated, ResultCode);

  { Phase 3: sweep any remaining process whose image lives under the Velopack install root. }
  StopProcessesUnderRoot(VelopackRoot);
  Sleep(400);
  { Final sweep in case a child was mid-spawn during Phase 1. }
  StopProcessesUnderRoot(VelopackRoot);
  if DirExists(LegacyRoot) then
    Log('Legacy install directory also detected at ' + LegacyRoot);
end;

function InitializeSetup(): Boolean;
var
  ExtractedSetup: String;
  PassThroughArgs: String;
  ResultCode: Integer;
  I: Integer;
  Param: String;
  SilentMode: Boolean;
begin
  StopAllExistingMyPowerToolsProcesses;

  ExtractTemporaryFile('MyPowerToolsApp-win-Setup.raw.exe');
  ExtractedSetup := ExpandConstant('{tmp}\MyPowerToolsApp-win-Setup.raw.exe');

  PassThroughArgs := '';
  SilentMode := False;
  for I := 1 to ParamCount do
  begin
    Param := ParamStr(I);
    if (CompareText(Param, '/SILENT') = 0) or (CompareText(Param, '/VERYSILENT') = 0) or
       (CompareText(Param, '--silent') = 0) or (CompareText(Param, '-s') = 0) then
    begin
      if not SilentMode then
      begin
        PassThroughArgs := PassThroughArgs + ' --silent';
        SilentMode := True;
      end;
    end
    else if Pos('--', Param) = 1 then
      PassThroughArgs := PassThroughArgs + ' ' + Param;
  end;

  if not Exec(ExtractedSetup, Trim(PassThroughArgs), ExpandConstant('{tmp}'), SW_SHOWNORMAL, ewWaitUntilTerminated, ResultCode) then
  begin
    if not SilentMode then
      MsgBox('无法启动 MyPowerTools 安装程序。', mbError, MB_OK);
  end
  else if ResultCode <> 0 then
  begin
    if not SilentMode then
      MsgBox('MyPowerTools 安装失败（退出码 ' + IntToStr(ResultCode) + '）。', mbError, MB_OK);
  end;

  { Installation is complete inside Velopack Setup; exit the bootstrapper cleanly without showing an Inno wizard. }
  Result := False;
end;
