Unicode true
RequestExecutionLevel admin
ManifestDPIAware true
ManifestDPIAwareness PerMonitorV2,PerMonitor
SetCompressor /SOLID lzma
SetCompressorDictSize 32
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

!if ! /FileExists "${ICON}"
  !error "Missing installer icon: ${ICON}"
!endif
!define MUI_ICON "${ICON}"
!define MUI_UNICON "${ICON}"

; Same-version required files. Read these declarations from the checked-in
; script, never from the incoming manifest.
!macro RequirePayload Role Path
  !if ! /FileExists "${PAYLOAD}/${Path}"
    !error "Missing ${Role} payload: ${Path}"
  !endif
!macroend
!insertmacro RequirePayload Root "MioCube-Onboarding.exe"
!insertmacro RequirePayload Root "miocube.exe"
!insertmacro RequirePayload Root "wintun.dll"
!insertmacro RequirePayload Root "WINTUN-LICENSE.txt"
!insertmacro RequirePayload Bridge "media-runtime/miocube_ffmpeg_bridge.dll"
!insertmacro RequirePayload FFmpeg "media-runtime/avcodec-62.dll"
!insertmacro RequirePayload FFmpeg "media-runtime/avutil-60.dll"
!insertmacro RequirePayload FFmpeg "media-runtime/swscale-9.dll"
!insertmacro RequirePayload FFmpeg "media-runtime/swresample-6.dll"

Var Purge
Var PurgeBox
Var ResultCode
Var HelperCommand
Var HelperOutput
Var FailureLog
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

; The helper owns the machine lock, command deadlines, recovery and run intent.
; Do not put an nsExec /TIMEOUT on a transaction: it could interrupt settlement.
!macro FinishTransaction Step
  ; ExecToStack returns the exit code first, then combined stdout/stderr.
  Pop $ResultCode
  Pop $HelperOutput
  ${If} $ResultCode == "error"
    StrCpy $HelperOutput "nsExec: $ResultCode $HelperOutput"
    StrCpy $ResultCode 2
  ${ElseIf} $ResultCode == "timeout"
    StrCpy $HelperOutput "nsExec: $ResultCode; transaction outcome unknown. $HelperOutput"
    StrCpy $ResultCode 4
  ${EndIf}
  SetErrorLevel $ResultCode
  ${If} $ResultCode == 3010
    SetRebootFlag true
  ${ElseIf} $ResultCode != 0
    DetailPrint "miocube.exe internal-installer ${Step} (exit=$ResultCode): $HelperOutput"
    ; Use a new file per attempt, outside the self-cleaning plugin directory.
    ClearErrors
    GetTempFileName $FailureLog "$TEMP"
    ${IfNot} ${Errors}
      FileOpen $0 "$FailureLog" w
      ${IfNot} ${Errors}
        FileWriteUTF16LE /BOM $0 "step=${Step} exit=$ResultCode$\r$\n"
        FileWriteUTF16LE $0 "$HelperCommand$\r$\n"
        FileWriteUTF16LE $0 "$HelperOutput"
        FileClose $0
        Rename "$FailureLog" "$FailureLog.MioCube-${Step}.log"
        ${IfNot} ${Errors}
          StrCpy $FailureLog "$FailureLog.MioCube-${Step}.log"
        ${EndIf}
      ${EndIf}
    ${EndIf}
    MessageBox MB_ICONSTOP "MioCube ${Step} 失败，代码 $ResultCode。代码 4 表示需要恢复，请保留安装备份。$\r$\n$FailureLog$\r$\n$HelperOutput" /SD IDOK
    Quit
  ${Else}
    DetailPrint "$HelperOutput"
  ${EndIf}
!macroend

Section "MioCube ${VERSION}"
  SetOutPath "$PLUGINSDIR\payload"
  File /r "${PAYLOAD}/*.*"
  WriteUninstaller "$PLUGINSDIR\Uninstall.exe"
  SetOutPath "$PLUGINSDIR"
  StrCpy $HelperCommand '"$PLUGINSDIR\payload\miocube.exe" internal-installer apply --payload-dir "$PLUGINSDIR\payload" --install-dir "$INSTDIR" --data-dir "$APPDATA\MioCube" $Quiet'
  nsExec::ExecToStack $HelperCommand
  !insertmacro FinishTransaction apply
  ; SHCNE_UPDATEDIR / SHCNF_PATHW: refresh the shell's shortcut metadata
  ; only after the transactional property and COM registration readback.
  System::Call 'shell32::SHChangeNotify(i 0x1000, i 0x5, w "$SMPROGRAMS", p 0)'
SectionEnd

Function LaunchCompanion
  nsExec::ExecToLog '"$PLUGINSDIR\payload\miocube.exe" internal-installer verify-manifest --payload-dir "$INSTDIR" --launch-as-user'
  Pop $0
  ${If} $0 != 0
    MessageBox MB_ICONEXCLAMATION "请从开始菜单以普通用户身份启动 MioCube。"
  ${EndIf}
FunctionEnd

Section "Uninstall"
  SetOutPath "$PLUGINSDIR"
  File "/oname=miocube.exe" "${PAYLOAD}/miocube.exe"
  StrCpy $HelperCommand '"$PLUGINSDIR\miocube.exe" internal-installer uninstall --install-dir "$INSTDIR" --data-dir "$APPDATA\MioCube" $Purge'
  nsExec::ExecToStack $HelperCommand
  !insertmacro FinishTransaction uninstall
  System::Call 'shell32::SHChangeNotify(i 0x1000, i 0x5, w "$SMPROGRAMS", p 0)'
SectionEnd
