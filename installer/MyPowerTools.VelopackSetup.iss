#ifndef MyAppVersion
  #define MyAppVersion "0.3.26"
#endif
#ifndef VelopackSetupPath
  #define VelopackSetupPath "..\artifacts\release\velopack-stage\MyPowerToolsApp-win-Setup.raw.exe"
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
Source: "clean-velopack-locks.ps1"; DestDir: "{tmp}"; Flags: dontcopy
Source: "{#VelopackSetupPath}"; DestDir: "{tmp}"; Flags: dontcopy

[Code]
function ReadUtf8Report(const Path: String): String;
var
  AnsiText: AnsiString;
begin
  Result := '';
  if FileExists(Path) and LoadStringFromFile(Path, AnsiText) then
    Result := UTF8Decode(AnsiText);
end;

function CleanExistingVelopackDirectory(SilentMode: Boolean): Boolean;
var
  CleanerScript: String;
  ReportPath: String;
  VelopackRoot: String;
  Params: String;
  ResultCode: Integer;
  Details: String;
begin
  Result := True;
  VelopackRoot := ExpandConstant('{localappdata}\MyPowerToolsApp');
  ExtractTemporaryFile('clean-velopack-locks.ps1');
  CleanerScript := ExpandConstant('{tmp}\clean-velopack-locks.ps1');
  ReportPath := ExpandConstant('{tmp}\mpt-lock-report.txt');
  Params := '-NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + CleanerScript +
    '" -TargetRoot "' + VelopackRoot + '" -ReportPath "' + ReportPath + '"';

  while True do
  begin
    if not Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
      Params, ExpandConstant('{tmp}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    begin
      Log('Failed to run clean-velopack-locks.ps1');
      exit;
    end;

    if ResultCode = 0 then
      exit;

    Details := ReadUtf8Report(ReportPath);
    if Details = '' then
      Details := '安装目录 ' + VelopackRoot + ' 仍被其他进程占用。';

    if SilentMode then
    begin
      Log('Cleaner failed (exit ' + IntToStr(ResultCode) + '): ' + Details);
      Result := False;
      exit;
    end;

    if MsgBox('检测到旧版安装目录仍被占用，暂时无法覆盖：' + #13#10#13#10 + Details + #13#10#13#10 +
      '点击“重试”可再次自动清理并继续安装，点击“取消”退出安装。', mbError, MB_RETRYCANCEL) <> IDRETRY then
    begin
      Result := False;
      exit;
    end;
  end;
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

  if not CleanExistingVelopackDirectory(SilentMode) then
  begin
    Result := False;
    exit;
  end;

  ExtractTemporaryFile('MyPowerToolsApp-win-Setup.raw.exe');
  ExtractedSetup := ExpandConstant('{tmp}\MyPowerToolsApp-win-Setup.raw.exe');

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
