; Build: ISCC /DArch=x64 /DAppVersion=26.12.24 /DSourceDir=<folder with the exe> /DOutDir=<out> EntitySQLViewer.iss
; Per-user install, unsigned. Uninstalling keeps %APPDATA%\EntitySQLViewer (connections and history).
#ifndef Arch
  #define Arch "x64"
#endif

[Setup]
AppId={{6B0E3C4E-6E2B-4F0B-9E57-5C1E7C3D8A41}
AppName=Entity SQL Viewer
AppVersion={#AppVersion}
AppPublisher=Entity Corporation
DefaultDirName={localappdata}\Programs\EntitySQLViewer
DefaultGroupName=Entity SQL Viewer
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
LicenseFile=..\LICENSE
SetupIconFile=..\crates\app\resources\app.ico
UninstallDisplayIcon={app}\entity-sql-viewer.exe
OutputDir={#OutDir}
OutputBaseFilename=EntitySQLViewer-{#AppVersion}-{#Arch}-setup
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

[Files]
Source: "{#SourceDir}\entity-sql-viewer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"

[Icons]
Name: "{group}\Entity SQL Viewer"; Filename: "{app}\entity-sql-viewer.exe"
Name: "{userdesktop}\Entity SQL Viewer"; Filename: "{app}\entity-sql-viewer.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\entity-sql-viewer.exe"; Description: "{cm:LaunchProgram,Entity SQL Viewer}"; Flags: nowait postinstall skipifsilent
