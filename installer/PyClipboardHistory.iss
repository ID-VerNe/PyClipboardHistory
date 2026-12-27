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
PrivilegesRequired=lowest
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

[Registry]
; Register per-user autostart under HKCU\...\Run (standard user, no UAC required)
; and remove it cleanly during uninstall.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#AppName}"; ValueData: """{app}\{#AppExeName}"""; Flags: uninsdeletevalue; Tasks: autostart

[Files]
Source: "..\rust\target\release\pyclip-app.exe"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\{#AppName}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{userdesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
; Runs as standard user since PrivilegesRequired=lowest (no elevated relaunch).
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall

[Code]
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    // Ensure per-user autostart is cleanly removed even if enabled in-app after install.
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', '{#AppName}');
  end;
end;