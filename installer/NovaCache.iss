; Nova Cache — Zero-Telemetry Windows Installer (Inno Setup 6)
; 100% English, offline-friendly, no analytics or outbound phone-home.

#ifndef MyAppVersion
  #define MyAppVersion "1.2.0"
#endif
#ifndef MySourceDir
  #define MySourceDir "..\temp\release_pkg"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\temp\release_out"
#endif
#ifndef MyOutputBaseFilename
  #define MyOutputBaseFilename "NovaCache-v1.2.0-Setup"
#endif

[Setup]
AppId={{8D6B7E52-5C8C-4B61-A53E-6E4C4F8D10A1}
AppName=Nova Cache
AppVersion={#MyAppVersion}
AppVerName=Nova Cache v{#MyAppVersion}
AppPublisher=confeden
AppPublisherURL=https://github.com/confeden/Nova-Cache
AppSupportURL=https://github.com/confeden/Nova-Cache/issues
AppUpdatesURL=https://github.com/confeden/Nova-Cache/releases
DefaultDirName={autopf}\NovaCache
DefaultGroupName=Nova Cache
AllowNoIcons=yes
LicenseFile=..\LICENSE
OutputDir={#MyOutputDir}
OutputBaseFilename={#MyOutputBaseFilename}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
PrivilegesRequired=admin
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
CloseApplications=force
RestartApplications=no
UninstallDisplayIcon={app}\nova-cache-gui.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Additional shortcuts:"; Flags: unchecked
Name: "startupicon"; Description: "&Launch Nova Cache on Windows startup (Startup folder shortcut)"; GroupDescription: "Startup options:"

[Files]
Source: "{#MySourceDir}\*"; DestDir: "{app}"; Excludes: "config\nova_cache.toml"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#MySourceDir}\config\nova_cache.toml"; DestDir: "{app}\config"; Flags: onlyifdoesntexist uninsneveruninstall

[Icons]
Name: "{group}\Nova Cache"; Filename: "{app}\nova-cache-gui.exe"; WorkingDir: "{app}"
Name: "{group}\Uninstall Nova Cache"; Filename: "{uninstallexe}"
Name: "{autodesktop}\Nova Cache"; Filename: "{app}\nova-cache-gui.exe"; WorkingDir: "{app}"; Tasks: desktopicon
Name: "{userstartup}\Nova Cache"; Filename: "{app}\nova-cache-gui.exe"; WorkingDir: "{app}"; Comment: "Nova Cache"; Tasks: startupicon

[Run]
Filename: "{app}\nova-cache-gui.exe"; Description: "Launch Nova Cache"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "taskkill.exe"; Parameters: "/F /IM nova-cache-gui.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillNovaGui"
Filename: "taskkill.exe"; Parameters: "/F /IM nova-cache-service.exe"; Flags: runhidden waituntilterminated; RunOnceId: "KillNovaSvc"
Filename: "{app}\nova-cache-service.exe"; Parameters: "--uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UninstallNovaDriver"

[UninstallDelete]
Type: files; Name: "{userstartup}\Nova Cache.lnk"
Type: filesandordirs; Name: "{app}\temp"

[Code]
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Result := '';
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM nova-cache-gui.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM nova-cache-service.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(500);
  Exec(ExpandConstant('{sys}\fltmc.exe'), 'unload Novacache', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;
