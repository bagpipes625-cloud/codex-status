#ifndef AppVersion
  #define AppVersion "0.6.30"
#endif

#define AppName "CodexStatus"
#define AppPublisher "CodexStatus contributors"
#define AppURL "https://github.com/bagpipes625-cloud/codex-status"
#define AppExeName "CodexStatus.exe"

[Setup]
AppId={{4B7D5A91-45A5-4B78-A095-A9B43A2A4F7D}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
DefaultDirName={localappdata}\Programs\CodexStatus
DisableDirPage=no
UsePreviousAppDir=yes
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\dist
OutputBaseFilename=CodexStatus-v{#AppVersion}-Setup-x64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#AppExeName}
CloseApplications=yes
RestartApplications=no
AppMutex=Local\CodexStatus.4B7D5A91-45A5-4B78-A095-A9B43A2A4F7D
MinVersion=10.0.17763

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Files]
Source: "..\dist\CodexStatus.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Tasks]
Name: "autostart"; Description: "Start with Windows"; GroupDescription: "Additional options:"; Check: not IsUpgrade

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "CodexStatus"; ValueData: """{app}\{#AppExeName}"" --background"; Tasks: autostart; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "CodexStatus"; Flags: uninsdeletevalue

[Icons]
Name: "{group}\CodexStatus"; Filename: "{app}\{#AppExeName}"
Name: "{group}\Uninstall CodexStatus"; Filename: "{uninstallexe}"

[Run]
Filename: "{app}\{#AppExeName}"; Description: "Launch CodexStatus"; Flags: nowait postinstall skipifsilent

[Code]
function IsUpgrade(): Boolean;
begin
  Result := FileExists(ExpandConstant('{app}\{#AppExeName}'));
end;
