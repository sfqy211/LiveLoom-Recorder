; LiveLoom Recorder Windows 原生安装包脚本（Inno Setup 6）
; 纯 Rust 后台服务 + 内嵌静态 Web 控制台 + 轻量原生系统托盘，不依赖任何 WebView2 / Tauri 壳。

#define MyAppName "LiveLoom Recorder"
#define MyAppVersion GetEnv("LIVELOOM_VERSION")
#if MyAppVersion == ""
  #define MyAppVersion "0.1.0"
#endif
#define MyAppPublisher "LiveLoom"
#define MyAppURL "https://github.com/sfqy211/LiveLoom-Recorder"
#define MyAppExeName "liveloom-recorder.exe"
#define MyLanguageFile AddBackslash(SourcePath) + "ChineseSimplified.isl"

[Setup]
AppId={{8D5C2B41-7F0E-4A6B-9E2F-3B14C7A9D102}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
; 安装到当前用户目录，无需管理员权限
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
OutputDir=..\..\dist\windows
OutputBaseFilename=LiveLoom-Recorder-{#MyAppVersion}-windows-x64-setup
Compression=lzma2/normal
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#MyAppExeName}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible

[Languages]
Name: "chinesesimplified"; MessagesFile: "{#MyLanguageFile}"

[Tasks]
Name: "autostart"; Description: "开机自动后台启动（静默常驻托盘，浏览器访问控制台）"; GroupDescription: "启动选项:"
Name: "launchbrowser"; Description: "安装完成后立即启动并打开浏览器控制台"; GroupDescription: "启动选项:"

[Files]
#define AudioRoot "..\..\target\bundled-audio"
Source: "{#AudioRoot}\models\zh\*"; DestDir: "{app}\models\zh"; Flags: ignoreversion
Source: "{#AudioRoot}\models\ced\*"; DestDir: "{app}\models\ced"; Flags: ignoreversion
Source: "{#AudioRoot}\models\zip\*"; DestDir: "{app}\models\zip"; Flags: ignoreversion
Source: "{#AudioRoot}\ffmpeg\*"; DestDir: "{app}\ffmpeg"; Flags: ignoreversion recursesubdirs
Source: "{#AudioRoot}\Audio-Notice.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#AudioRoot}\Apache-2.0.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Dirs]
Name: "{app}\data"; Permissions: users-modify

[Icons]
Name: "{autoprograms}\{#MyAppName} 控制台"; Filename: "{app}\{#MyAppExeName}"; Parameters: "--state ""{app}\data"" serve --open"; Comment: "启动 LiveLoom Recorder 并打开浏览器控制台"
Name: "{autoprograms}\卸载 {#MyAppName}"; Filename: "{uninstallexe}"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "LiveLoomRecorder"; ValueData: """{app}\{#MyAppExeName}"" --state ""{app}\data"" serve"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\{#MyAppExeName}"; Parameters: "--state ""{app}\data"" serve --open"; Description: "启动 {#MyAppName} 并在默认浏览器打开控制台"; Flags: nowait postinstall skipifsilent; Tasks: launchbrowser

[UninstallRun]
Filename: "taskkill"; Parameters: "/F /IM {#MyAppExeName}"; Flags: runhidden; RunOnceId: "StopLiveLoomRecorder"
