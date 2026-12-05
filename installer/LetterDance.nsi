; LetterDance Windows 标准安装包脚本 (NSIS 3.x + Unicode)
; 免管理员权限直接安装到当前用户目录 (%LOCALAPPDATA%\Programs\LetterDance)
; 零外部依赖，安装完成后自动启动 --welcome 试打体验窗，支持通过 Windows「应用和功能」一键卸载

Unicode true

!include "MUI2.nsh"
!include "LogicLib.nsh"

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

Name "LetterDance"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\LetterDance"
InstallDirRegKey HKCU "Software\LetterDance" "InstallDir"
RequestExecutionLevel user
SetCompressor /SOLID lzma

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

!macro CloseRunningLetterDance
  Push $0
  Push $1
  StrCpy $1 0
  ${Do}
    FindWindow $0 "LetterDanceControlClass" ""
    ${If} $0 == 0
      ${Break}
    ${EndIf}
    SendMessage $0 0x0111 2099 0 /TIMEOUT=1500
    Sleep 250
    IntOp $1 $1 + 1
  ${LoopUntil} $1 >= 8
  Pop $1
  Pop $0
!macroend

Section "$(STR_SEC_CORE)" SecCore
  SectionIn RO
  !insertmacro CloseRunningLetterDance

  SetOutPath "$INSTDIR"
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
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "Publisher" "LetterDance"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "DisplayIcon" "$INSTDIR\letter_dance.exe"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LetterDance" "NoRepair" 1
SectionEnd

Section "$(STR_SEC_DESKTOP)" SecDesktop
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
  !insertmacro CloseRunningLetterDance

  Delete "$INSTDIR\letter_dance.exe"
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
SectionEnd
