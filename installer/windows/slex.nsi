; Slex Windows Per-User Installer (NSIS Modern UI 2)
; Delegates installation, directory safety validation, graceful process closing,
; UTF-8 atomic install.json receipt, shortcuts, and HKCU Uninstall registration
; (`slex-ui.exe --uninstall`) to rune-update's native `win_install` engine.

Unicode true

!include "MUI2.nsh"
!include "LogicLib.nsh"

!ifndef VERSION
  !define VERSION "0.2.0"
!endif

!ifndef EXE_PATH
  !define EXE_PATH "..\..\target\x86_64-pc-windows-gnu\release\slex-ui.exe"
!endif

!ifndef PAYLOAD_ZIP_PATH
  !define PAYLOAD_ZIP_PATH "..\..\dist\slex-payload.zip"
!endif

!ifndef ICON_PATH
  !define ICON_PATH "..\..\assets\icons\slex.ico"
!endif

!ifndef OUT_FILE
  !define OUT_FILE "..\..\dist\Slex-${VERSION}-windows-x64-setup.exe"
!endif

!define APP_NAME "Slex"
!define APP_EXE "slex-ui.exe"
!define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_NAME}"
InstallDirRegKey HKCU "${UNINSTALL_REG_KEY}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma

Var DesktopShortcutFlag

; Modern UI configuration
!define MUI_ABORTWARNING
!define MUI_ICON "${ICON_PATH}"
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!define MUI_FINISHPAGE_RUN_TEXT "启动 ${APP_NAME}"

; Installer pages
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

; Languages (Simplified Chinese primary, English fallback)
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  InitPluginsDir
  StrCpy $DesktopShortcutFlag ""
FunctionEnd

Section "创建桌面快捷方式" SecDesktop
  StrCpy $DesktopShortcutFlag "--desktop-shortcut"
SectionEnd

Section "${APP_NAME} 主程序 (必选)" SecCore
  SectionIn RO

  SetOutPath "$PLUGINSDIR"
  File "/oname=${APP_EXE}" "${EXE_PATH}"
  File "/oname=slex-payload.zip" "${PAYLOAD_ZIP_PATH}"

  DetailPrint "正在安装 ${APP_NAME} ${VERSION} 到 $INSTDIR ..."
  nsExec::ExecToStack '"$PLUGINSDIR\${APP_EXE}" --install-windows --root "$INSTDIR" --payload "$PLUGINSDIR\slex-payload.zip" $DesktopShortcutFlag --no-launch --quiet'
  Pop $0
  Pop $1

  ${If} $0 != 0
    DetailPrint "安装失败 (退出码 $0): $1"
    IfSilent +2 0
      MessageBox MB_OK|MB_ICONSTOP "安装 ${APP_NAME} 失败：$\r$\n$1$\r$\n$\r$\n请选择空白目录或已有的 ${APP_NAME} 安装目录，并确认程序未处于锁定状态。"
    Abort
  ${EndIf}
SectionEnd
