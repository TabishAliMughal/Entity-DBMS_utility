; Build: ISCC /DArch=x64 /DAppVersion=26.12.24 /DSourceDir=<folder with the exe> /DOutDir=<out> EntityDBMS.iss
; Per-user install, unsigned. Uninstalling keeps %APPDATA%\EntityDBMS (connections and history).
#ifndef Arch
  #define Arch "x64"
#endif

[Setup]
AppId={{6B0E3C4E-6E2B-4F0B-9E57-5C1E7C3D8A41}
AppName=Entity DBMS
AppVersion={#AppVersion}
AppPublisher=Entity Corporation
DefaultDirName={localappdata}\Programs\EntityDBMS
DefaultGroupName=Entity DBMS
DisableProgramGroupPage=yes
; An upgrade of "Entity SQL Viewer" (same AppId) gets the new Start menu folder.
UsePreviousGroup=no
PrivilegesRequired=lowest
LicenseFile=..\LICENSE
SetupIconFile=..\crates\app\resources\app.ico
UninstallDisplayIcon={app}\entity-dbms.exe
OutputDir={#OutDir}
OutputBaseFilename=EntityDBMS-{#AppVersion}-{#Arch}-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
#if Arch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[InstallDelete]
Type: files; Name: "{app}\entity-sql-viewer.exe"
Type: filesandordirs; Name: "{userprograms}\Entity SQL Viewer"
Type: files; Name: "{userdesktop}\Entity SQL Viewer.lnk"

[Files]
Source: "{#SourceDir}\entity-dbms.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"

[Icons]
Name: "{group}\Entity DBMS"; Filename: "{app}\entity-dbms.exe"
Name: "{userdesktop}\Entity DBMS"; Filename: "{app}\entity-dbms.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\entity-dbms.exe"; Description: "{cm:LaunchProgram,Entity DBMS}"; Flags: nowait postinstall skipifsilent
