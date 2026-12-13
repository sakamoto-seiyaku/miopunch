Unicode true
RequestExecutionLevel admin
ManifestDPIAware true
ManifestDPIAwareness PerMonitorV2,PerMonitor
SetCompressor /SOLID lzma
Name "MioCube"
OutFile "${OUTPUT}"
InstallDir "$PROGRAMFILES64\MioCube"
ShowInstDetails show
ShowUninstDetails show

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"
!include "nsDialogs.nsh"
!include "FileFunc.nsh"

Var Purge
Var PurgeBox
Var ResultCode
Var Quiet

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_NOTCHECKED
!define MUI_FINISHPAGE_RUN_TEXT "以当前交互用户启动 MioCube"
!define MUI_FINISHPAGE_RUN_FUNCTION LaunchCompanion
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
UninstPage custom un.IdentityPage un.IdentityLeave
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH
!insertmacro MUI_LANGUAGE "SimpChinese"

!macro InitMachine
  ${IfNot} ${IsNativeAMD64}
    MessageBox MB_ICONSTOP "MioCube 需要 x64 Windows。" /SD IDOK
    SetErrorLevel 2
    Abort
  ${EndIf}
  SetRegView 64
  SetShellVarContext all
  InitPluginsDir
!macroend

Function .onInit
  !insertmacro InitMachine
  StrCpy $Quiet ""
  ${If} ${Silent}
    StrCpy $Quiet "--quiet"
  ${EndIf}
FunctionEnd

Function un.onInit
  !insertmacro InitMachine
  StrCpy $Purge ""
  ${If} ${Silent}
    ; Only an exact, explicit switch can remove machine identity.
    ${un.GetParameters} $0
    ${If} $0 == "/S /PURGE_IDENTITY"
    ${OrIf} $0 == "/PURGE_IDENTITY /S"
    ${OrIf} $0 == "/PURGE_IDENTITY"
      StrCpy $Purge "--purge-identity"
    ${ElseIf} $0 != "/S"
      ${If} $0 != ""
        SetErrorLevel 2
        Abort
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.IdentityPage
  !insertmacro MUI_HEADER_TEXT "本机数据" "默认保留身份，重新安装后可继续使用原节点。"
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  ${NSD_CreateCheckbox} 0 8u 100% 14u "同时删除本机身份和配置"
  Pop $PurgeBox
  ${NSD_Uncheck} $PurgeBox
  ${NSD_CreateLabel} 0 32u 100% 40u "删除后无法通过重新安装恢复本机身份。已接收的文件不会被删除。"
  Pop $0
  nsDialogs::Show
FunctionEnd

Function un.IdentityLeave
  StrCpy $Purge ""
  ${NSD_GetState} $PurgeBox $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $Purge "--purge-identity"
  ${EndIf}
FunctionEnd

!macro FinishTransaction
  Pop $ResultCode
  ${If} $ResultCode == "error"
  ${OrIf} $ResultCode == "timeout"
    StrCpy $ResultCode 2
  ${EndIf}
  SetErrorLevel $ResultCode
  ${If} $ResultCode == 3010
    SetRebootFlag true
  ${ElseIf} $ResultCode != 0
    MessageBox MB_ICONSTOP "MioCube 操作失败，代码 $ResultCode。代码 4 表示需要恢复，请保留安装备份。" /SD IDOK
    Abort
  ${EndIf}
!macroend

Section "MioCube ${VERSION}"
  SetOutPath "$PLUGINSDIR"
  File "/oname=miocube.exe" "${PAYLOAD}/miocube.exe"
  SetOutPath "$PLUGINSDIR\payload"
  File /r "${PAYLOAD}/*.*"
  WriteUninstaller "$PLUGINSDIR\Uninstall.exe"
  SetOutPath "$PLUGINSDIR"
  nsExec::ExecToLog '"$PLUGINSDIR\miocube.exe" internal-installer apply --payload-dir "$PLUGINSDIR\payload" --install-dir "$INSTDIR" --data-dir "$APPDATA\MioCube" $Quiet'
  !insertmacro FinishTransaction
SectionEnd

Function LaunchCompanion
  nsExec::ExecToLog '"$PLUGINSDIR\miocube.exe" internal-installer verify-manifest --payload-dir "$INSTDIR" --launch-as-user'
  Pop $0
  ${If} $0 != 0
    MessageBox MB_ICONEXCLAMATION "请从开始菜单以普通用户身份启动 MioCube。"
  ${EndIf}
FunctionEnd

Section "Uninstall"
  SetOutPath "$PLUGINSDIR"
  File "/oname=miocube.exe" "${PAYLOAD}/miocube.exe"
  nsExec::ExecToLog '"$PLUGINSDIR\miocube.exe" internal-installer uninstall --install-dir "$INSTDIR" --data-dir "$APPDATA\MioCube" $Purge'
  !insertmacro FinishTransaction
SectionEnd
