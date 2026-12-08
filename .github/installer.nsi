Unicode true
RequestExecutionLevel user
SetCompressor /SOLID lzma

!include MUI2.nsh
!include FileFunc.nsh
!include LogicLib.nsh
!include nsDialogs.nsh

!define PRODUCT "{{product_name}}"
!define MANUFACTURER "{{manufacturer}}"
!define VERSION "{{version}}"
!define MAIN "{{main_binary_name}}.exe"
!define INSTALL_KEY "Software\${MANUFACTURER}\${PRODUCT}"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCT}"

Name "${PRODUCT}"
OutFile "{{out_file}}"
VIProductVersion "{{version_with_build}}"
VIAddVersionKey "ProductName" "${PRODUCT}"
VIAddVersionKey "FileDescription" "{{short_description}}"
VIAddVersionKey "LegalCopyright" "{{copyright}}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!if "{{additional_plugins_path}}" != ""
  !addplugindir "{{additional_plugins_path}}"
!endif
!if "{{uninstaller_sign_cmd}}" != ""
  !uninstfinalize '{{uninstaller_sign_cmd}}'
!endif
!define MUI_ICON "{{installer_icon}}"

Var Machine
Var ExplicitDirectory
Var ScopeMachine
Var Passive
Var StartMenuFolder
Var BackedUp

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipPassive
!insertmacro MUI_PAGE_WELCOME
Page custom ScopePage ChooseScope
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipPassive
!insertmacro MUI_PAGE_DIRECTORY
!define MUI_STARTMENUPAGE_DEFAULTFOLDER "${PRODUCT}"
!define MUI_STARTMENUPAGE_REGISTRY_ROOT SHCTX
!define MUI_STARTMENUPAGE_REGISTRY_KEY "${INSTALL_KEY}"
!define MUI_STARTMENUPAGE_REGISTRY_VALUENAME "Start Menu Folder"
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipPassive
!insertmacro MUI_PAGE_STARTMENU Application $StartMenuFolder
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_NOAUTOCLOSE
!define MUI_FINISHPAGE_RUN "$INSTDIR\${MAIN}"
!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "$(DesktopShortcut)"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION DesktopShortcut
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipPassive
!define MUI_PAGE_CUSTOMFUNCTION_SHOW FinishPage
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

{{#each languages}}
  !insertmacro MUI_LANGUAGE "{{this}}"
{{/each}}

LangString ScopeTitle ${LANG_ENGLISH} "Installation scope"
LangString ScopeDetail ${LANG_ENGLISH} "Choose which Windows users can launch Longa."
LangString CurrentUser ${LANG_ENGLISH} "Current user"
LangString AllUsers ${LANG_ENGLISH} "All users (administrator permission required)"
LangString DesktopShortcut ${LANG_ENGLISH} "Create a desktop shortcut"
LangString CloseLonga ${LANG_ENGLISH} "Close Longa and try again."
LangString ScopeTitle ${LANG_SIMPCHINESE} "安装范围"
LangString ScopeDetail ${LANG_SIMPCHINESE} "选择哪些 Windows 用户可以启动 Longa。"
LangString CurrentUser ${LANG_SIMPCHINESE} "仅当前用户"
LangString AllUsers ${LANG_SIMPCHINESE} "所有用户（需要管理员权限）"
LangString DesktopShortcut ${LANG_SIMPCHINESE} "创建桌面快捷方式"
LangString CloseLonga ${LANG_SIMPCHINESE} "请退出 Longa 后重试。"

Function .onInit
  SetRegView 64
  StrCpy $ExplicitDirectory $INSTDIR
  StrCpy $Machine 0
  StrCpy $Passive 0
  ${GetOptions} $CMDLINE "/P" $0
  IfErrors +2
    StrCpy $Passive 1

  ${GetOptions} $CMDLINE "/AllUsers" $0
  ${IfNot} ${Errors}
    System::Call 'shell32::IsUserAnAdmin() i.r0'
    ${If} $0 == 0
      SetErrorLevel 740
      Quit
    ${EndIf}
    StrCpy $Machine 1
  ${EndIf}
  Call SetInstallScope
FunctionEnd

Function SetInstallScope
  StrCpy $INSTDIR $ExplicitDirectory
  ${If} $Machine == 1
    SetShellVarContext all
    StrCpy $1 "$PROGRAMFILES64\${PRODUCT}"
  ${Else}
    SetShellVarContext current
    StrCpy $1 "$LOCALAPPDATA\${PRODUCT}"
  ${EndIf}
  ${If} $INSTDIR == ""
    ReadRegStr $INSTDIR SHCTX "${INSTALL_KEY}" ""
    ${If} $INSTDIR == ""
      StrCpy $INSTDIR $1
    ${EndIf}
  ${EndIf}
FunctionEnd

Function ScopePage
  ${If} $Passive == 1
  ${OrIf} $Machine == 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "$(ScopeTitle)" "$(ScopeDetail)"
  nsDialogs::Create 1018
  Pop $0
  StrCmp $0 error 0 +2
    Abort
  ${NSD_CreateRadioButton} 0 8u 100% 14u "$(CurrentUser)"
  Pop $0
  ${NSD_Check} $0
  ${NSD_CreateRadioButton} 0 29u 100% 14u "$(AllUsers)"
  Pop $ScopeMachine
  nsDialogs::Show
FunctionEnd

Function ChooseScope
  ${NSD_GetState} $ScopeMachine $0
  ${If} $0 == ${BST_CHECKED}
    System::Call 'shell32::IsUserAnAdmin() i.r0'
    ${If} $0 == 0
      ClearErrors
      ExecShell "runas" "$EXEPATH" '/AllUsers' SW_SHOWNORMAL
      IfErrors 0 +2
        Abort
      Quit
    ${EndIf}
    StrCpy $Machine 1
    Call SetInstallScope
  ${EndIf}
FunctionEnd

Function SkipPassive
  ${If} $Passive == 1
    Abort
  ${EndIf}
FunctionEnd

Function FinishPage
  ${If} $Machine == 1
    ${NSD_Uncheck} $mui.FinishPage.Run
    ShowWindow $mui.FinishPage.Run ${SW_HIDE}
  ${EndIf}
FunctionEnd

Section Install
  SetOutPath "$INSTDIR"
  InitPluginsDir
  IfFileExists "$INSTDIR\${MAIN}" 0 new_install
    ClearErrors
    CopyFiles /SILENT "$INSTDIR\${MAIN}" "$PLUGINSDIR"
    IfErrors install_failed
    StrCpy $BackedUp 1
  new_install:
  SetOverwrite try
  ClearErrors
  File "{{main_binary_path}}"
  {{#each resources}}
    File /a "/oname={{this}}" "{{@key}}"
  {{/each}}
  IfErrors install_failed

  WriteUninstaller "$INSTDIR\uninstall.exe"
  IfErrors install_failed
  WriteRegStr SHCTX "${INSTALL_KEY}" "" "$INSTDIR"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "DisplayName" "${PRODUCT}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${MAIN}"
  WriteRegStr SHCTX "${UNINSTALL_KEY}" "UninstallString" '$\"$INSTDIR\uninstall.exe$\"'
  WriteRegDWORD SHCTX "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD SHCTX "${UNINSTALL_KEY}" "NoRepair" 1
  WriteRegDWORD SHCTX "${UNINSTALL_KEY}" "EstimatedSize" "{{estimated_size}}"

  ${GetOptions} $CMDLINE "/NS" $0
  IfErrors 0 shortcuts_done
  !insertmacro MUI_STARTMENU_WRITE_BEGIN Application
    CreateDirectory "$SMPROGRAMS\$StartMenuFolder"
    CreateShortcut "$SMPROGRAMS\$StartMenuFolder\${PRODUCT}.lnk" "$INSTDIR\${MAIN}"
    ApplicationID::Set "$SMPROGRAMS\$StartMenuFolder\${PRODUCT}.lnk" "{{identifier}}"
  !insertmacro MUI_STARTMENU_WRITE_END
  shortcuts_done:
  ${If} $Passive == 1
    SetAutoClose true
  ${EndIf}
  Goto installed
  install_failed:
    SetErrorLevel 2
    Abort "$(CloseLonga)"
  installed:
SectionEnd

Function .onInstFailed
  ${If} $BackedUp == 1
    CopyFiles /SILENT "$PLUGINSDIR\${MAIN}" "$INSTDIR"
  ${EndIf}
FunctionEnd

Function .onInstSuccess
  IfSilent 0 done
  StrCmp $Machine 1 done
  ${GetOptions} $CMDLINE "/R" $0
  IfErrors done
    Exec '$\"$INSTDIR\${MAIN}$\"'
  done:
FunctionEnd

Function DesktopShortcut
  CreateShortcut "$DESKTOP\${PRODUCT}.lnk" "$INSTDIR\${MAIN}"
  ApplicationID::Set "$DESKTOP\${PRODUCT}.lnk" "{{identifier}}"
FunctionEnd

Function un.onInit
  SetRegView 64
  SetShellVarContext current
  ReadRegStr $0 HKLM "${UNINSTALL_KEY}" "InstallLocation"
  ${If} $0 != ""
  ${AndIf} $0 == $INSTDIR
    System::Call 'shell32::IsUserAnAdmin() i.r0'
    ${If} $0 == 0
      StrCpy $1 ""
      IfSilent 0 +2
        StrCpy $1 "/S"
      ClearErrors
      ExecShell "runas" "$INSTDIR\uninstall.exe" "$1" SW_SHOWNORMAL
      Quit
    ${EndIf}
    SetShellVarContext all
  ${EndIf}
FunctionEnd

Section Uninstall
  ClearErrors
  Delete "$INSTDIR\${MAIN}"
  IfErrors uninstall_running
  {{#each resources}}
    Delete "$INSTDIR\\{{this}}"
  {{/each}}
  ReadRegStr $StartMenuFolder SHCTX "${INSTALL_KEY}" "Start Menu Folder"
  ${If} $StartMenuFolder != ""
    Delete "$SMPROGRAMS\$StartMenuFolder\${PRODUCT}.lnk"
    RMDir "$SMPROGRAMS\$StartMenuFolder"
  ${EndIf}
  Delete "$DESKTOP\${PRODUCT}.lnk"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey SHCTX "${UNINSTALL_KEY}"
  DeleteRegKey SHCTX "${INSTALL_KEY}"
  Goto uninstalled
  uninstall_running:
    SetErrorLevel 2
    Abort "$(CloseLonga)"
  uninstalled:
SectionEnd
