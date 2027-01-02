; Inno Setup script for Lirel's Windows installer. Installs for the current user, so it asks for no
; administrator rights. Run by scripts/package-windows.sh, which passes Version and Source.

[Setup]
AppId={{B0B6E1A4-6C0C-4C3E-9D0E-6F6C1C1B7A52}
AppName=Lirel
AppVersion={#Version}
AppPublisher=Vekhyat Jain
AppPublisherURL=https://github.com/vekhyat/lirel
DefaultDirName={localappdata}\Programs\Lirel
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
OutputBaseFilename=Lirel-{#Version}-x86_64-setup
SetupIconFile={#Source}\lyra.ico
UninstallDisplayIcon={app}\lyra.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

; The shortcuts of an installation from before Lyra became Lirel, which is updated in its folder.
[InstallDelete]
Type: files; Name: "{autoprograms}\Lyra.lnk"; Check: FileExists(ExpandConstant('{app}\lyra.exe'))
Type: files; Name: "{autodesktop}\Lyra.lnk"; Check: FileExists(ExpandConstant('{app}\lyra.exe'))

[Files]
Source: "{#Source}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{autoprograms}\Lirel"; Filename: "{app}\lyra.exe"; AppUserModelID: "dev.lyra.apple-music"
Name: "{autodesktop}\Lirel"; Filename: "{app}\lyra.exe"; Tasks: desktopicon; AppUserModelID: "dev.lyra.apple-music"

[Registry]
; Lirel's name and icon for notifications, which it writes itself when it starts.
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\dev.lyra.apple-music"; Flags: dontcreatekey uninsdeletekey
; Apple Music link capabilities. Registering a ProgID and its capabilities lets the user
; choose Lirel in Windows Settings; no default handler or generic https scheme is forced.
Root: HKCU; Subkey: "Software\Classes\Lirel.AppleMusic"; ValueType: string; ValueName: ""; ValueData: "Lirel Apple Music Link"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Lirel.AppleMusic"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Classes\Lirel.AppleMusic\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\lyra.exe,0"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Lirel.AppleMusic\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\lyra.exe"" --open ""%1"""; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Lirel\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Lirel"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Lirel\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Native Apple Music client"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Lirel\Capabilities\URLAssociations"; ValueType: string; ValueName: "music"; ValueData: "Lirel.AppleMusic"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Lirel\Capabilities\URLAssociations"; ValueType: string; ValueName: "musics"; ValueData: "Lirel.AppleMusic"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Lirel\Capabilities\URLAssociations"; ValueType: string; ValueName: "itms"; ValueData: "Lirel.AppleMusic"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\Lirel\Capabilities\URLAssociations"; ValueType: string; ValueName: "itmss"; ValueData: "Lirel.AppleMusic"; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "Lirel"; ValueData: "Software\Lirel\Capabilities"; Flags: uninsdeletevalue

[Run]
Filename: "{app}\lyra.exe"; Description: "{cm:LaunchProgram,Lirel}"; Flags: nowait postinstall skipifsilent
