; GroveShell's Windows installer (Inno Setup 6).
;
; Built by .github/workflows/release.yml from a release branch, or by hand:
;
;   cargo build --release --workspace
;   powershell -File installer\make-assets.ps1
;   iscc /DAppVersion=1.0.0 installer\groveshell.iss
;
; It installs per machine into Program Files\GroveShell, which is where
; the rest of GroveShell expects to find itself (the file search service
; and the update check both look there), so the folder is not offered as
; a choice. Settings' "Install" button runs this same installer with
; /SILENT /UPDATE=1; that path stops GroveShell, replaces the files and
; starts the new version without asking anything.

#ifndef AppVersion
  #define AppVersion "0.0.0-dev"
#endif
; Windows' file version fields only take numbers: 1.2.0-beta.1 -> 1.2.0.
#ifndef AppVersionNumeric
  #define AppVersionNumeric "0.0.0"
#endif
#ifndef SourceDir
  #define SourceDir "..\target\release"
#endif
#ifndef AssetsDir
  #define AssetsDir "..\target\installer-assets"
#endif
#ifndef OutputDir
  #define OutputDir "..\target\installer"
#endif

#define AppName "GroveShell"
#define AppPublisher "Arjol Panci"
#define AppURL "https://github.com/arjolpanci/GroveShell"

[Setup]
; Never change AppId: it is how a new version finds the old one to replace.
AppId={{F833D8F9-E978-4195-9403-8A2EA76D7782}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
AppCopyright=Copyright (C) 2026 {#AppPublisher}
VersionInfoVersion={#AppVersionNumeric}
VersionInfoProductVersion={#AppVersionNumeric}
VersionInfoDescription={#AppName} Setup

DefaultDirName={autopf}\GroveShell
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=no
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 11: GroveShell relies on its window materials and APIs.
MinVersion=10.0.22000

WizardStyle=modern
WizardImageFile={#AssetsDir}\wizard-100.bmp,{#AssetsDir}\wizard-125.bmp,{#AssetsDir}\wizard-150.bmp,{#AssetsDir}\wizard-175.bmp,{#AssetsDir}\wizard-200.bmp
WizardSmallImageFile={#AssetsDir}\wizard-small-100.bmp,{#AssetsDir}\wizard-small-125.bmp,{#AssetsDir}\wizard-small-150.bmp,{#AssetsDir}\wizard-small-175.bmp,{#AssetsDir}\wizard-small-200.bmp
SetupIconFile={#AssetsDir}\groveshell.ico
UninstallDisplayIcon={app}\groveshell-settings.exe
UninstallDisplayName={#AppName}

OutputDir={#OutputDir}
OutputBaseFilename=GroveShell-Setup-{#AppVersion}
Compression=lzma2/max
SolidCompression=yes
SetupLogging=yes
ShowLanguageDialog=no
; GroveShell is stopped by `groveshell-cli prepare-update` (below), which
; gives the taskbar back first. Restart Manager would kill it instead.
CloseApplications=no
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
WelcomeLabel2=This will install [name/ver] on your computer.%n%nGroveShell replaces the Windows taskbar with a top bar, workspaces and an Activities overview. Quitting it brings the taskbar back, and uninstalling removes it completely.
FinishedLabel=GroveShell is installed. Start it from the Start menu, or now with the box below.%n%nTo quit, right-click the GroveShell icon in the notification area.

[Tasks]
Name: "autostart"; Description: "Start GroveShell when I sign in"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
; An older UI can leave this executable locked during Explorer restart.
; Replace it first so a new lock after the check cannot split the shell.
Source: "{#SourceDir}\groveshell-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\groveshell-settings.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\groveshell-watchdog.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\groveshell-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\groveshell-ui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\groveshell-search.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\groveshell-indexer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; DestName: "LICENSE-MIT.txt"
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; DestName: "LICENSE-APACHE.txt"

[Icons]
Name: "{autoprograms}\GroveShell"; Filename: "{app}\groveshell-settings.exe"; Comment: "Start GroveShell"
Name: "{autoprograms}\GroveShell Settings"; Filename: "{app}\groveshell-settings.exe"; Parameters: "--show"; Comment: "Change how GroveShell looks and behaves"
Name: "{autoprograms}\GroveShell Recovery"; Filename: "{app}\groveshell-cli.exe"; Parameters: "doctor"; Comment: "Check and restore the Windows settings GroveShell changes"
Name: "{autodesktop}\GroveShell"; Filename: "{app}\groveshell-settings.exe"; Tasks: desktopicon

[Run]
; As the signed-in user, not the elevated installer, so the startup entry
; lands in their own registry hive. Not on a silent update, which keeps
; whatever the user chose since.
Filename: "{app}\groveshell-settings.exe"; Parameters: "--enable-autostart"; Tasks: autostart; Flags: runasoriginaluser runhidden waituntilterminated; Check: not IsUpdate
Filename: "{app}\groveshell-cli.exe"; Parameters: "finish-update"; Flags: runhidden waituntilterminated; StatusMsg: "Starting file search..."
Filename: "{app}\groveshell-settings.exe"; Description: "Start GroveShell now"; Flags: postinstall nowait skipifsilent runasoriginaluser
; An update started from Settings: bring GroveShell back on its own.
Filename: "{app}\groveshell-settings.exe"; Flags: nowait runasoriginaluser; Check: IsUpdate

[UninstallRun]
Filename: "{app}\groveshell-cli.exe"; Parameters: "pre-uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "PreUninstall"

[Code]
{ Started by Settings' Install button: /UPDATE=1. }
function IsUpdate: Boolean;
begin
  Result := ExpandConstant('{param:UPDATE|0}') = '1';
end;

{ Before any file is replaced: stop GroveShell gracefully (so it gives the
  taskbar back) and stop the file search service. The new cli is used,
  unpacked to a temp folder, so this works whatever version is installed. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  { Session-local, automatically closed when setup exits. Only silent
    updates immediately start another copy of the shell. }
  if IsUpdate then
    CreateMutex('Local\GroveShell-LiveUpdate');
  ExtractTemporaryFile('groveshell-cli.exe');
  if not Exec(ExpandConstant('{tmp}\groveshell-cli.exe'), 'prepare-update', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Result := Format('Could not start GroveShell update preparation (error %d).', [ResultCode])
  else if ResultCode <> 0 then
    Result := Format('GroveShell could not finish shutting down (exit code %d). Wait for Explorer to return and retry setup.', [ResultCode]);
  if Result <> '' then
    Log(Result);
end;
