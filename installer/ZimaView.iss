; ZimaView's setup (Inno Setup 7). release.ps1 compiles it with
;   /DAppVersion=x.y.z /DSourceDir=<release files> /DOutputDir=<where>
; Per user, no admin. Nothing here installs, removes or names anything in data\.

#ifndef AppVersion
  #error AppVersion is not defined
#endif
#ifndef SourceDir
  #error SourceDir is not defined
#endif
#ifndef OutputDir
  #error OutputDir is not defined
#endif

[Setup]
#ifdef Scratch
; a test copy: beside the real one, without shortcuts
AppId=ZimaView-Scratch
#else
AppId={{7F3C1B52-9A4E-4D0B-8C67-2E5A91D4F6B3}
#endif
AppName=ZimaView
AppVersion={#AppVersion}
AppVerName=ZimaView {#AppVersion}
AppPublisher=ZimaView
AppPublisherURL=https://github.com/bilalazeem1047/ZimaView
VersionInfoVersion={#AppVersion}
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\ZimaView
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableWelcomePage=yes
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
; ZimaView is asked to quit instead (see the code below)
CloseApplications=no
WizardStyle=modern
SetupIconFile=..\crates\tv-app\assets\zimaview.ico
UninstallDisplayIcon={app}\ZimaView.exe
Compression=lzma2
SolidCompression=yes
OutputDir={#OutputDir}
OutputBaseFilename=ZimaView-Setup

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"

[InstallDelete]
; an update still waiting could be older than what is installed now
Type: files; Name: "{app}\update\ready"
Type: files; Name: "{app}\update\build"
Type: files; Name: "{app}\update\*.new"
Type: files; Name: "{app}\update\*.part"

[Files]
Source: "{#SourceDir}\ZimaView.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\tv-index.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\tv-map-fetch.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\libmpv-2.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\THIRD-PARTY.txt"; DestDir: "{app}"; Flags: ignoreversion

#ifndef Scratch
[Icons]
Name: "{autoprograms}\ZimaView"; Filename: "{app}\ZimaView.exe"
Name: "{autodesktop}\ZimaView"; Filename: "{app}\ZimaView.exe"; Tasks: desktopicon

#endif

[Run]
Filename: "{app}\ZimaView.exe"; Description: "Open ZimaView"; Flags: postinstall nowait skipifsilent

[UninstallRun]
; start at login, notifications and file types
Filename: "{app}\ZimaView.exe"; Parameters: "--unregister"; Flags: waituntilterminated; RunOnceId: "unregister"

[UninstallDelete]
; what ZimaView itself puts beside the program
Type: filesandordirs; Name: "{app}\update"
Type: filesandordirs; Name: "{app}\previous"
Type: filesandordirs; Name: "{app}\icons"
Type: files; Name: "{app}\update.log"
Type: files; Name: "{app}\onnxruntime.dll"
Type: files; Name: "{app}\DirectML.dll"

[Messages]
UninstalledAll=%1 was removed.%n%nYour library data and settings were kept in:%n%%LOCALAPPDATA%%\Programs\ZimaView\data
UninstalledMost=%1 was removed, apart from a few items you can delete by hand.%n%nYour library data and settings were kept in:%n%%LOCALAPPDATA%%\Programs\ZimaView\data

[Code]
{ asks a running ZimaView to close; False if it is busy and stays }
function QuitZimaView(): Boolean;
var
  Exe: String;
  Code: Integer;
begin
  Result := True;
  Exe := ExpandConstant('{app}\ZimaView.exe');
  if FileExists(Exe) then
    if Exec(Exe, '--quit', '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Result := Code <> 1;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not QuitZimaView() then
    Result := 'Close ZimaView and try again.';
end;

function InitializeUninstall(): Boolean;
begin
  Result := QuitZimaView();
  if not Result then
    SuppressibleMsgBox('Close ZimaView and try again.', mbError, MB_OK, IDOK);
end;
