; The setup program. Build it with scripts/package.ps1, which passes the version.
;
; It installs for the whole PC (needed for the firewall rule). Running it with
; /CURRENTUSER installs for one user without administrator rights, and without
; the firewall rule.

#ifndef Version
  #error Pass /DVersion=x.y.z, or use scripts/package.ps1
#endif

#define AppName "Tidedrop"
#define AppExe "tidedrop.exe"
; Versions up to 1.0.0 were named "Quick Share"; an upgrade clears these away
#define OldName "Quick Share"
#define OldExe "quickshare.exe"

[Setup]
; Identifies the app across versions: never change it
AppId={{BBCAE56D-E42D-47B5-A094-2B631FF0C56D}
AppName={#AppName}
AppVersion={#Version}
AppVerName={#AppName} {#Version}
AppPublisher=Tidedrop contributors
AppPublisherURL=https://github.com/DRlFTER/tidedrop
AppSupportURL=https://github.com/DRlFTER/tidedrop/issues
VersionInfoVersion={#Version}
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=commandline
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\dist
OutputBaseFilename=Tidedrop-v{#Version}-windows-x64-setup
SetupIconFile=..\app\icons\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "startup"; Description: "Start Tidedrop when I sign in"
Name: "explorer"; Description: "Add ""Send with Tidedrop"" to Explorer's right-click menu"
Name: "firewall"; Description: "Allow phones on the local network through Windows Firewall"; Check: IsAdminInstallMode
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[InstallDelete]
Type: files; Name: "{app}\{#OldExe}"
Type: files; Name: "{autoprograms}\{#OldName}.lnk"
Type: files; Name: "{autodesktop}\{#OldName}.lnk"

[Files]
Source: "..\target\release\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\NOTICE.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\dist\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
; The app sets these up itself, so they match the tray menu's options
Filename: "{app}\{#AppExe}"; Parameters: "--register-startup"; Tasks: startup; Flags: runasoriginaluser runhidden waituntilterminated
Filename: "{app}\{#AppExe}"; Parameters: "--register-explorer"; Tasks: explorer; Flags: runasoriginaluser runhidden waituntilterminated
Filename: "{app}\{#AppExe}"; Parameters: "--allow-firewall"; Tasks: firewall; Flags: runhidden waituntilterminated; StatusMsg: "Allowing Tidedrop through the firewall..."
Filename: "{app}\{#AppExe}"; Description: "Open {#AppName}"; Flags: runasoriginaluser nowait postinstall skipifsilent

[Code]
{ A running copy keeps its .exe locked }
procedure Quit(Name: String);
var
  Code: Integer;
  Exe: String;
begin
  Exe := ExpandConstant('{app}\') + Name;
  if FileExists(Exe) then
    Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

procedure QuitApp();
begin
  Quit('{#AppExe}');
  Quit('{#OldExe}');
end;

{ Whether a registry value points into the folder being removed, and not at
  another copy of the app, such as a portable one }
function PointsHere(Key, Name: String): Boolean;
var
  Value: String;
begin
  Result := RegQueryStringValue(HKCU, Key, Name, Value)
    and (Pos(Lowercase(ExpandConstant('{app}\')), Lowercase(Value)) > 0);
end;

{ The startup entry, Explorer entry and firewall rule an app of this name set
  up from this folder }
procedure RemoveEntries(Name, Exe: String);
var
  Code: Integer;
begin
  if PointsHere('Software\Microsoft\Windows\CurrentVersion\Run', Name) then
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', Name);
  if PointsHere('Software\Classes\*\shell\' + Name + '\command', '') then
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\*\shell\' + Name);
  if PointsHere('Software\Classes\Directory\shell\' + Name + '\command', '') then
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\Classes\Directory\shell\' + Name);
  { Also the rule added by the app's own Allow button }
  if IsAdminInstallMode then
    Exec(ExpandConstant('{sys}\netsh.exe'),
      'advfirewall firewall delete rule name=all dir=in program="' +
      ExpandConstant('{app}\') + Exe + '"',
      '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

var
  HadStartup, HadExplorer: Boolean;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  QuitApp();
  { Whatever was on for the old name is turned on again for the new one }
  HadStartup := PointsHere('Software\Microsoft\Windows\CurrentVersion\Run', 'QuickShare');
  HadExplorer := PointsHere('Software\Classes\*\shell\QuickShare\command', '');
  RemoveEntries('QuickShare', '{#OldExe}');
  Result := '';
end;

procedure Register(Option: String);
var
  Code: Integer;
begin
  ExecAsOriginalUser(ExpandConstant('{app}\{#AppExe}'), Option, '',
    SW_HIDE, ewWaitUntilTerminated, Code);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep <> ssPostInstall then
    exit;
  if HadStartup then
    Register('--register-startup');
  if HadExplorer then
    Register('--register-explorer');
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep <> usUninstall then
    exit;
  QuitApp();
  { The settings in HKCU\Software\Tidedrop stay, for a later install }
  RemoveEntries('Tidedrop', '{#AppExe}');
end;
