; LetterDance Windows 标准安装包脚本 (NSIS 3.x + Unicode)
; 免管理员权限直接安装到当前用户目录 (%LOCALAPPDATA%\Programs\LetterDance)
; 零外部依赖，安装完成后自动启动 --welcome 试打体验窗，支持通过 Windows「应用和功能」一键卸载

Unicode true
ManifestDPIAware true

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!ifndef VERSION
  !define VERSION "0.1.1"
!endif
!ifndef VI_VER
  !define VI_VER "0.1.1.0"
!endif
!ifndef EXE_FILE
  !define EXE_FILE "..\target\x86_64-pc-windows-msvc\release\letter_dance.exe"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "..\LetterDance-v${VERSION}-windows-x64-Setup.exe"
!endif
!ifndef ICON_FILE
  !define ICON_FILE "..\assets\letter_dance.ico"
!endif

Name "LetterDance"
OutFile "${OUT_FILE}"
; NSIS 会在链接后追加压缩数据，安装器与卸载器各自在最终写入后计算 PE 校验和。
!uninstfinalize 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "..\scripts\set-pe-checksum.ps1" "%1"' = 0
!finalize 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "..\scripts\set-pe-checksum.ps1" "%1"' = 0
InstallDir "$LOCALAPPDATA\Programs\LetterDance"
InstallDirRegKey HKCU "Software\LetterDance" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "${ICON_FILE}"
!define MUI_UNICON "${ICON_FILE}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_NOREBOOTSUPPORT
!define MUI_FINISHPAGE_RUN "$INSTDIR\letter_dance.exe"
!define MUI_FINISHPAGE_RUN_PARAMETERS "--welcome"
!define MUI_FINISHPAGE_RUN_TEXT "$(STR_RUN_AFTER_INSTALL)"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

VIProductVersion "${VI_VER}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductName" "LetterDance"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "CompanyName" "LetterDance"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileDescription" "LetterDance 安装程序 (零外部依赖，安装即用)"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "FileVersion" "${VI_VER}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_SIMPCHINESE} "LegalCopyright" "MIT License"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "LetterDance"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "LetterDance"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "LetterDance Setup (Zero Dependencies)"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${VI_VER}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "MIT License"

LangString STR_SEC_CORE ${LANG_SIMPCHINESE} "LetterDance 主程序 (必选，零环境依赖)"
LangString STR_SEC_CORE ${LANG_ENGLISH} "LetterDance Core Program (Required)"
LangString STR_SEC_DESKTOP ${LANG_SIMPCHINESE} "创建桌面快捷方式"
LangString STR_SEC_DESKTOP ${LANG_ENGLISH} "Create Desktop Shortcut"
LangString STR_SEC_AUTOSTART ${LANG_SIMPCHINESE} "开机自动启动 (推荐)"
LangString STR_SEC_AUTOSTART ${LANG_ENGLISH} "Launch Automatically at Windows Startup"

LangString STR_DESC_CORE ${LANG_SIMPCHINESE} "安装零外部依赖的 LetterDance 主程序、开始菜单快捷方式与标准卸载程序。"
LangString STR_DESC_CORE ${LANG_ENGLISH} "Install zero-dependency LetterDance executable, Start Menu shortcuts, and uninstaller."
LangString STR_DESC_DESKTOP ${LANG_SIMPCHINESE} "在桌面创建 LetterDance 快捷方式，随时双击打开试打与参数调节窗。"
LangString STR_DESC_DESKTOP ${LANG_ENGLISH} "Create a Desktop shortcut to launch LetterDance or reopen settings."
LangString STR_DESC_AUTOSTART ${LANG_SIMPCHINESE} "登录 Windows 时自动在后台启动 LetterDance 打字动效。"
LangString STR_DESC_AUTOSTART ${LANG_ENGLISH} "Automatically start LetterDance when you sign in to Windows."

LangString STR_RUN_AFTER_INSTALL ${LANG_SIMPCHINESE} "立即启动 LetterDance 并打开试打体验窗"
LangString STR_RUN_AFTER_INSTALL ${LANG_ENGLISH} "Launch LetterDance and open the typing playground now"
LangString STR_SM_UNINSTALL ${LANG_SIMPCHINESE} "卸载 LetterDance"
LangString STR_SM_UNINSTALL ${LANG_ENGLISH} "Uninstall LetterDance"
LangString STR_ERR_NOT_X64 ${LANG_SIMPCHINESE} "LetterDance 仅支持 64 位 (x64) Windows 10/11 系统，当前系统为 32 位，无法安装。"
LangString STR_ERR_NOT_X64 ${LANG_ENGLISH} "LetterDance requires 64-bit (x64) Windows 10 or Windows 11. 32-bit Windows is not supported."
LangString STR_ERR_OS_TOO_OLD ${LANG_SIMPCHINESE} "系统版本过低：LetterDance 需要 Windows 10 (1703 / Build 15063) 及以上或 Windows 11 64 位系统。"
LangString STR_ERR_OS_TOO_OLD ${LANG_ENGLISH} "Unsupported Windows version: LetterDance requires 64-bit Windows 10 (1703 / Build 15063+) or Windows 11."
LangString STR_ERR_MISSING_DLLS ${LANG_SIMPCHINESE} "检测到 Windows 系统内置组件缺失，无法正常渲染或定位光标：$\r$\n$\r$\n请以管理员身份打开终端执行 sfc /scannow 修复系统后重新安装。缺失组件："
LangString STR_ERR_MISSING_DLLS ${LANG_ENGLISH} "Required Windows built-in components are missing from System32.$\r$\n$\r$\nPlease run 'sfc /scannow' in an Administrator terminal and try again. Missing:"
LangString STR_ERR_FILE_LOCKED ${LANG_SIMPCHINESE} "检测到 LetterDance 正在运行（例如以管理员身份运行）或程序文件被占用，无法自动覆盖或删除 letter_dance.exe。$\r$\n$\r$\n请先在右下角系统托盘右键退出 LetterDance，然后点击「重试」继续；或点击「取消」中止操作。"
LangString STR_ERR_FILE_LOCKED ${LANG_ENGLISH} "LetterDance is still running (possibly as Administrator) or letter_dance.exe is locked.$\r$\n$\r$\nPlease exit LetterDance from the system tray and click Retry, or click Cancel to abort."
LangString STR_ERR_FILE_LOCKED_ABORT ${LANG_SIMPCHINESE} "letter_dance.exe 仍被占用，操作已中止。"
LangString STR_ERR_FILE_LOCKED_ABORT ${LANG_ENGLISH} "Operation aborted because letter_dance.exe is still in use."
LangString STR_UNINST_REMOVE_CONFIG ${LANG_SIMPCHINESE} "是否同时删除用户配置文件 (%APPDATA%\LetterDance\config.toml)？"
LangString STR_UNINST_REMOVE_CONFIG ${LANG_ENGLISH} "Do you also want to remove your LetterDance configuration (%APPDATA%\LetterDance\config.toml)?"

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "$(STR_ERR_NOT_X64)" /SD IDOK
    SetErrorLevel 10
    Abort
  ${EndIf}

  SetRegView 64
  StrCpy $0 0
  StrCpy $1 0
  ReadRegDWORD $0 HKLM "SOFTWARE\Microsoft\Windows NT\CurrentVersion" "CurrentMajorVersionNumber"
  ReadRegStr $1 HKLM "SOFTWARE\Microsoft\Windows NT\CurrentVersion" "CurrentBuildNumber"
  SetRegView 32

  IntCmp $0 10 os_check_build os_too_old os_ok
os_check_build:
  IntCmp $1 15063 os_ok os_too_old os_ok
os_too_old:
  MessageBox MB_OK|MB_ICONSTOP "$(STR_ERR_OS_TOO_OLD)" /SD IDOK
  SetErrorLevel 11
  Abort
os_ok:

  ${DisableX64FSRedirection}
  StrCpy $2 ""
  ${IfNot} ${FileExists} "$SYSDIR\d2d1.dll"
    StrCpy $2 "$2 d2d1.dll"
  ${EndIf}
  ${IfNot} ${FileExists} "$SYSDIR\dwrite.dll"
    StrCpy $2 "$2 dwrite.dll"
  ${EndIf}
  ${IfNot} ${FileExists} "$SYSDIR\UIAutomationCore.dll"
    StrCpy $2 "$2 UIAutomationCore.dll"
  ${EndIf}
  ${IfNot} ${FileExists} "$SYSDIR\oleacc.dll"
    StrCpy $2 "$2 oleacc.dll"
  ${EndIf}
  ${IfNot} ${FileExists} "$SYSDIR\imm32.dll"
    StrCpy $2 "$2 imm32.dll"
  ${EndIf}
  ${IfNot} ${FileExists} "$SYSDIR\shcore.dll"
    StrCpy $2 "$2 shcore.dll"
  ${EndIf}
  ${EnableX64FSRedirection}

  ${If} $2 != ""
    MessageBox MB_OK|MB_ICONSTOP "$(STR_ERR_MISSING_DLLS)$2" /SD IDOK
    SetErrorLevel 12
    Abort
  ${EndIf}
FunctionEnd

!macro CloseRunningLetterDance
  Push $0
  Push $1
  Push $2
  Push $3
  StrCpy $1 0
  StrCpy $2 0
  ${Do}
    FindWindow $0 "LetterDanceControlClass" ""
    ${If} $0 == 0
      ${Break}
    ${EndIf}
    StrCpy $2 1
    ; 优先发送允许穿透 UIPI 的专用优雅退出消息 (WM_APP + 4 = 0x8004, magic = 0x4C444558)
    SendMessage $0 0x8004 0x4C444558 0 /TIMEOUT=1500
    ; 兼容旧版未支持 WM_APP_REQUEST_EXIT 的非提权实例 (WM_COMMAND = 0x0111, CMD_EXIT = 2099)
    SendMessage $0 0x0111 2099 0 /TIMEOUT=1500
    Sleep 250
    IntOp $1 $1 + 1
  ${LoopUntil} $1 >= 12
  ${If} $2 == 1
    Sleep 450
  ${EndIf}
  FindWindow $0 "LetterDanceControlClass" ""
  ${If} $0 != 0
    StrCpy $3 0
    System::Call 'user32::GetWindowThreadProcessId(p r0, *i .r3)'
    ${If} $3 != 0
      nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /F /PID $3'
      Pop $0
      Pop $0
    ${EndIf}
    nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /F /IM letter_dance.exe'
    Pop $0
    Pop $0
    Sleep 450
  ${EndIf}
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

Section "$(STR_SEC_CORE)" SecCore
  SectionIn RO
inst_retry_close:
  !insertmacro CloseRunningLetterDance

  SetOutPath "$INSTDIR"
  ; 若为覆盖升级安装，先确认旧版 letter_dance.exe 已完全释放文件锁，防止静默安装假成功或半覆盖损坏
  StrCpy $1 0
  ${Do}
    ${IfNot} ${FileExists} "$INSTDIR\letter_dance.exe"
      ${Break}
    ${EndIf}
    Delete "$INSTDIR\letter_dance.exe"
    ${IfNot} ${FileExists} "$INSTDIR\letter_dance.exe"
      ${Break}
    ${EndIf}
    ${If} $1 == 2
      nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /F /IM letter_dance.exe'
      Pop $0
      Pop $0
    ${EndIf}
    Sleep 300
    IntOp $1 $1 + 1
  ${LoopUntil} $1 >= 8

  ${If} ${FileExists} "$INSTDIR\letter_dance.exe"
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(STR_ERR_FILE_LOCKED)" /SD IDCANCEL IDRETRY inst_retry_close
    SetErrorLevel 5
    Abort "$(STR_ERR_FILE_LOCKED_ABORT)"
  ${EndIf}

  File /oname=letter_dance.exe "${EXE_FILE}"
  File "..\README.md"
  File "..\LICENSE"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\LetterDance"
  CreateShortcut "$SMPROGRAMS\LetterDance\LetterDance.lnk" "$INSTDIR\letter_dance.exe" "" "$INSTDIR\letter_dance.exe" 0
  CreateShortcut "$SMPROGRAMS\LetterDance\$(STR_SM_UNINSTALL).lnk" "$INSTDIR\Uninstall.exe"

  WriteRegStr HKCU "Software\LetterDance" "InstallDir" "$INSTDIR"
  ; 若用户此前用旧版下载目录 exe 开启过开机自启，自动迁移为新安装路径并静默托盘启动
  ReadRegStr $2 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LetterDance"
  ${If} $2 != ""
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LetterDance" '"$INSTDIR\letter_dance.exe" --autostart'
  ${EndIf}
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "DisplayName" "LetterDance"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "DisplayVersion" "${VI_VER}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "Publisher" "LetterDance"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "DisplayIcon" "$INSTDIR\letter_dance.exe,0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  SectionGetSize ${SecCore} $0
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "EstimatedSize" $0
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "NoRepair" 1
SectionEnd

Section "$(STR_SEC_DESKTOP)" SecDesktop
  SetOutPath "$INSTDIR"
  CreateShortcut "$DESKTOP\LetterDance.lnk" "$INSTDIR\letter_dance.exe" "" "$INSTDIR\letter_dance.exe" 0
SectionEnd

Section /o "$(STR_SEC_AUTOSTART)" SecAutostart
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LetterDance" '"$INSTDIR\letter_dance.exe" --autostart'
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} $(STR_DESC_CORE)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} $(STR_DESC_DESKTOP)
  !insertmacro MUI_DESCRIPTION_TEXT ${SecAutostart} $(STR_DESC_AUTOSTART)
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
uninst_retry_close:
  !insertmacro CloseRunningLetterDance

  StrCpy $1 0
  ${Do}
    ${IfNot} ${FileExists} "$INSTDIR\letter_dance.exe"
      ${Break}
    ${EndIf}
    Delete "$INSTDIR\letter_dance.exe"
    ${IfNot} ${FileExists} "$INSTDIR\letter_dance.exe"
      ${Break}
    ${EndIf}
    ${If} $1 == 2
      nsExec::ExecToStack '"$SYSDIR\taskkill.exe" /F /IM letter_dance.exe'
      Pop $0
      Pop $0
    ${EndIf}
    Sleep 300
    IntOp $1 $1 + 1
  ${LoopUntil} $1 >= 8

  ; 若主程序仍被锁定（如旧版管理员实例未退出），绝不删除 Uninstall.exe 和注册表卸载项，防止留下孤立残留进程
  ${If} ${FileExists} "$INSTDIR\letter_dance.exe"
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(STR_ERR_FILE_LOCKED)" /SD IDCANCEL IDRETRY uninst_retry_close
    SetErrorLevel 5
    Abort "$(STR_ERR_FILE_LOCKED_ABORT)"
  ${EndIf}

  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  Delete "$DESKTOP\LetterDance.lnk"
  Delete "$SMPROGRAMS\LetterDance\LetterDance.lnk"
  Delete "$SMPROGRAMS\LetterDance\卸载 LetterDance.lnk"
  Delete "$SMPROGRAMS\LetterDance\Uninstall LetterDance.lnk"
  Delete "$SMPROGRAMS\LetterDance\$(STR_SM_UNINSTALL).lnk"
  RMDir "$SMPROGRAMS\LetterDance"

  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LetterDance"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance"
  DeleteRegKey HKCU "Software\LetterDance"

  ; 清理导出的临时诊断报告
  Delete "$TEMP\LetterDance_EnvReport.txt"

  ; 如存在用户配置文件，交互卸载时询问是否一并清理（静默卸载 /S 默认清理）
  ${If} ${FileExists} "$APPDATA\LetterDance\config.toml"
    MessageBox MB_YESNO|MB_ICONQUESTION "$(STR_UNINST_REMOVE_CONFIG)" /SD IDYES IDNO uninst_keep_cfg
    Delete "$APPDATA\LetterDance\config.toml"
    RMDir "$APPDATA\LetterDance"
  uninst_keep_cfg:
  ${ElseIf} ${FileExists} "$APPDATA\LetterDance\*.*"
    RMDir "$APPDATA\LetterDance"
  ${EndIf}
SectionEnd
