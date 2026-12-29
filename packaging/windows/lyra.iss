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

[Run]
Filename: "{app}\lyra.exe"; Description: "{cm:LaunchProgram,Lirel}"; Flags: nowait postinstall skipifsilent
