; Inno Setup script for PyClipboardHistory.
; Built in CI with: ISCC.exe installer\PyClipboardHistory.iss /DAppVersion=2026.1225.183550 /DWinVersion=2026.1225.1835.0
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
; PE version resource needs 4 numeric fields <= 65535 (timestamp version shortened to yyyy.MMdd.HHmm.0).
#ifndef WinVersion
  #define WinVersion "0.0.0.0"
#endif

#define AppName "PyClipboardHistory"
#define AppPublisher "ID-VerNe"
#define AppExeName "PyClipboardHistory.exe"
#define ProjectUrl "https://github.com/ID-VerNe/PyClipboardHistory"

[Setup]
AppId={{269B6C36-048A-443D-9B37-D5FE381B4BED}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#ProjectUrl}
AppSupportURL={#ProjectUrl}/issues
AppUpdatesURL={#ProjectUrl}/releases
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=admin
; Admin mode is required to register the logon scheduled task; per-user paths are
; intentional (same elevated user) so do not warn about mixing admin and user areas.
UsedUserAreasWarning=no
OutputDir=..\rust\dist
OutputBaseFilename=PyClipboardHistory-{#AppVersion}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=force
RestartApplications=yes
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\{#AppExeName}
SetupIconFile=..\rust\app\assets\icon.ico
VersionInfoVersion={#WinVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} installer

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "autostart"; Description: "Start {#AppName} automatically when I sign in"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[InstallDelete]
; Clean up a legacy per-user install by an older setup (before this installer switched
; to admin mode and a common Start Menu shortcut) so it does not leave a second
; uninstall entry or shortcut behind.
Type: files; Name: "{app}\unins000.exe"; Check: HasLegacyPerUserInstall
Type: files; Name: "{app}\unins000.dat"; Check: HasLegacyPerUserInstall
Type: files; Name: "{app}\unins000.msg"; Check: HasLegacyPerUserInstall
Type: filesandordirs; Name: "{userprograms}\PyClipboardHistory"; Check: HasLegacyPerUserInstall

[Registry]
; Remove the legacy per-user uninstall registration.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Uninstall\{{269B6C36-048A-443D-9B37-D5FE381B4BED}_is1"; Flags: deletekey

[Files]
Source: "..\rust\target\release\pyclip-app.exe"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "autostart.ps1"; DestDir: "{tmp}"; Flags: deleteafterinstall; Tasks: autostart

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
Filename: "{sysnative}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{tmp}\autostart.ps1"" -Exe ""{app}\{#AppExeName}"" -TaskName ""PyClipboardHistory"""; StatusMsg: "Configuring autostart task..."; Flags: runhidden waituntilterminated; Tasks: autostart
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall

[UninstallRun]
Filename: "{sysnative}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -Command ""Get-ScheduledTask -TaskName 'PyClipboardHistory' -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false -ErrorAction SilentlyContinue; exit 0"""; Flags: runhidden waituntilterminated; RunOnceId: "RemoveAutostartTask"

[Code]
function HasLegacyPerUserInstall(): Boolean;
begin
  Result := FileExists(ExpandConstant('{userprograms}\PyClipboardHistory\PyClipboardHistory.lnk'));
end;