#ifndef MyAppVersion
  #define MyAppVersion "0.1.0-beta.1"
#endif
#ifndef MyOutputBaseFilename
  #define MyOutputBaseFilename "resona-setup"
#endif

[Setup]
AppId={{8E7C5D9B-4A31-4C0E-9C35-3F1D8E7A2001}
AppName=Resona
AppVersion={#MyAppVersion}
AppPublisher=Resona Contributors
AppPublisherURL=https://github.com/juan-martin2005/Resona
AppSupportURL=https://github.com/juan-martin2005/Resona/issues
DefaultDirName={autopf}\Resona
DefaultGroupName=Resona
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename={#MyOutputBaseFilename}
SetupIconFile=..\..\apps\desktop\assets\icons\icon.ico
UninstallDisplayIcon={app}\resona.exe
LicenseFile=..\..\LICENSE
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "spanish"; MessagesFile: "compiler:Languages\Spanish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\..\target\release\resona.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\Resona"; Filename: "{app}\resona.exe"
Name: "{autodesktop}\Resona"; Filename: "{app}\resona.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\resona.exe"; Description: "{cm:LaunchProgram,Resona}"; Flags: nowait postinstall skipifsilent
