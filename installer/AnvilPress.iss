; AnvilPress Windows Kurulum Betiği (Inno Setup 6)
; Varsayılan kurulum yeri: C:\Program Files\AnvilPress (kullanıcı değiştirebilir)

#ifndef MyAppVersion
  #define MyAppVersion "1.11.3"
#endif

#define MyAppName "AnvilPress"
#define MyAppPublisher "mertdmrc8"
#define MyAppURL "https://github.com/mertdmrc8/AnvilPress"
#define MyAppExeName "AnvilPress.exe"

[Setup]
AppId={{B7D4F208-6E31-4A9C-8C12-9A45E1F8D304}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\AnvilPress
DisableDirPage=no
UsePreviousAppDir=yes
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
LicenseFile=..\LICENSE
OutputDir=..\dist
OutputBaseFilename=AnvilPress-Setup-v{#MyAppVersion}
SetupIconFile=anvilpress.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
ChangesAssociations=yes
CloseApplications=force
RestartApplications=no

[Languages]
Name: "turkish"; MessagesFile: "compiler:Languages\Turkish.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Masaüstü kısayolu oluştur"; GroupDescription: "Ek Kısayollar:"
Name: "associate_pdf"; Description: ".pdf dosyalarını AnvilPress ile ilişkilendir"; GroupDescription: "Dosya İlişkilendirmeleri:"
Name: "context_menu_convert"; Description: "Masaüstü ve klasör sağ tık menüsüne 'AnvilPress ile Dönüştür' çarkını ekle"; GroupDescription: "Sağ Tık Hızlı Dönüştürücü:"
Name: "win11_primary_menu"; Description: "Windows 11'de 'Daha fazla seçenek göster' olmadan doğrudan ana sağ tık menüsünde göster"; GroupDescription: "Sağ Tık Hızlı Dönüştürücü:"; Flags: unchecked

[InstallDelete]
Type: files; Name: "{app}\icons\*.ico"

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "anvilpress.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "anvilpress.ico"; DestDir: "{app}\icons"; DestName: "anvilpress_v{#MyAppVersion}.ico"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\icons\anvilpress_v{#MyAppVersion}.ico"
Name: "{group}\{#MyAppName} Kaldır"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\icons\anvilpress_v{#MyAppVersion}.ico"; Tasks: desktopicon
Name: "{usersendto}\AnvilPress ile Dönüştür"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--quick-convert"; IconFilename: "{app}\icons\anvilpress_v{#MyAppVersion}.ico"; Tasks: context_menu_convert

[Registry]
Root: HKA; Subkey: "Software\Classes\.pdf\OpenWithProgids"; ValueType: string; ValueName: "AnvilPress.PDF"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_pdf
Root: HKA; Subkey: "Software\Classes\AnvilPress.PDF"; ValueType: string; ValueName: ""; ValueData: "AnvilPress PDF Belgesi"; Flags: uninsdeletekey; Tasks: associate_pdf
Root: HKA; Subkey: "Software\Classes\AnvilPress.PDF\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\anvilpress.ico,0"; Tasks: associate_pdf
Root: HKA; Subkey: "Software\Classes\AnvilPress.PDF\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: associate_pdf
Root: HKCU; Subkey: "Software\Classes\AnvilPress.PDF"; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "Software\Classes\.pdf\OpenWithProgids"; ValueName: "AnvilPress.PDF"; Flags: uninsdeletevalue dontcreatekey
Root: HKCU; Subkey: "Software\AnvilPress"; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "Software\RegisteredApplications"; ValueName: "AnvilPress"; Flags: uninsdeletevalue dontcreatekey
Root: HKA; Subkey: "Software\Classes\*\shell\AnvilPressConvert"; ValueType: string; ValueName: ""; ValueData: "AnvilPress ile Dönüştür"; Flags: uninsdeletekey; Tasks: context_menu_convert
Root: HKA; Subkey: "Software\Classes\*\shell\AnvilPressConvert"; ValueType: string; ValueName: "MUIVerb"; ValueData: "AnvilPress ile Dönüştür"; Tasks: context_menu_convert
Root: HKA; Subkey: "Software\Classes\*\shell\AnvilPressConvert"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\anvilpress.ico,0"; Tasks: context_menu_convert
Root: HKA; Subkey: "Software\Classes\*\shell\AnvilPressConvert\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" --quick-convert ""%1"""; Tasks: context_menu_convert
Root: HKCU; Subkey: "Software\Classes\CLSID\{{86ca1aa0-34aa-4e8b-a509-50c905bae2a2}\InprocServer32"; ValueType: string; ValueName: ""; ValueData: ""; Flags: uninsdeletekey; Tasks: win11_primary_menu

[Run]
Filename: "{sys}\ie4uinit.exe"; Parameters: "-ClearIconCache"; Flags: runhidden nowait
Filename: "{sys}\ie4uinit.exe"; Parameters: "-show"; Flags: runhidden nowait
Filename: "{win}\explorer.exe"; Parameters: """{app}\{#MyAppExeName}"""; Description: "{#MyAppName} uygulamasını başlat"; Flags: nowait postinstall skipifsilent
