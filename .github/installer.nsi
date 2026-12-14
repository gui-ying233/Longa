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
BrandingText " "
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
!if "{{header_image}}" != ""
  !define MUI_HEADERIMAGE
  !define MUI_HEADERIMAGE_RIGHT
  !define MUI_HEADERIMAGE_BITMAP "{{header_image}}"
!endif

Var Machine
Var ExplicitDirectory
Var ScopeMachine
Var Location
Var SetupMessage
Var CustomizeMenu
Var Configured
Var Passive
Var StartMenuFolder
Var BackedUp
Var Installed
Var RunLonga
Var MakeShortcut

Page custom SetupPage ApplySetup
!define MUI_STARTMENUPAGE_DEFAULTFOLDER "${PRODUCT}"
!define MUI_STARTMENUPAGE_REGISTRY_ROOT SHCTX
!define MUI_STARTMENUPAGE_REGISTRY_KEY "${INSTALL_KEY}"
!define MUI_STARTMENUPAGE_REGISTRY_VALUENAME "Start Menu Folder"
!define MUI_PAGE_CUSTOMFUNCTION_PRE StartMenuPage
!insertmacro MUI_PAGE_STARTMENU Application $StartMenuFolder
!insertmacro MUI_PAGE_INSTFILES
Page custom CompletePage FinishInstall
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

{{#each languages}}
  !insertmacro MUI_LANGUAGE "{{this}}"
{{/each}}

LangString InstallTitle ${LANG_ENGLISH} "Install Longa"
LangString ScopeTitle ${LANG_ENGLISH} "Install for"
LangString CurrentUser ${LANG_ENGLISH} "Current user"
LangString AllUsers ${LANG_ENGLISH} "All users (administrator permission required)"
LangString InstallLocation ${LANG_ENGLISH} "Install location"
LangString InvalidLocation ${LANG_ENGLISH} "Choose a valid absolute folder path."
LangString PermissionRequired ${LANG_ENGLISH} "Administrator permission is required for all users."
LangString CustomizeStartMenu ${LANG_ENGLISH} "Choose a Start menu folder"
LangString InstallComplete ${LANG_ENGLISH} "Longa is installed"
LangString OpenLonga ${LANG_ENGLISH} "Open Longa"
LangString DoneButton ${LANG_ENGLISH} "Finish"
LangString DesktopShortcut ${LANG_ENGLISH} "Create a desktop shortcut"
LangString CloseLonga ${LANG_ENGLISH} "Close Longa and try again."
LangString InstallTitle ${LANG_SIMPCHINESE} "安装 Longa"
LangString ScopeTitle ${LANG_SIMPCHINESE} "安装范围"
LangString CurrentUser ${LANG_SIMPCHINESE} "仅当前用户"
LangString AllUsers ${LANG_SIMPCHINESE} "所有用户（需要管理员权限）"
LangString InstallLocation ${LANG_SIMPCHINESE} "安装位置"
LangString InvalidLocation ${LANG_SIMPCHINESE} "请选择有效的绝对文件夹路径。"
LangString PermissionRequired ${LANG_SIMPCHINESE} "为所有用户安装需要管理员权限。"
LangString CustomizeStartMenu ${LANG_SIMPCHINESE} "选择开始菜单文件夹"
LangString InstallComplete ${LANG_SIMPCHINESE} "Longa 已安装"
LangString OpenLonga ${LANG_SIMPCHINESE} "打开 Longa"
LangString DoneButton ${LANG_SIMPCHINESE} "完成"
LangString DesktopShortcut ${LANG_SIMPCHINESE} "创建桌面快捷方式"
LangString CloseLonga ${LANG_SIMPCHINESE} "请退出 Longa 后重试。"

Function .onInit
  SetRegView 64
  StrCpy $ExplicitDirectory $INSTDIR
  StrCpy $Machine 0
  StrCpy $Passive 0
  StrCpy $Configured 0
  StrCpy $CustomizeMenu ${BST_UNCHECKED}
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
    ${GetOptions} $CMDLINE "/Configured" $0
    IfErrors +2
      StrCpy $Configured 1
    ${GetOptions} $CMDLINE "/CustomizeMenu" $0
    IfErrors +2
      StrCpy $CustomizeMenu ${BST_CHECKED}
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

Function SetupPage
  ${If} $Passive == 1
  ${OrIf} $Configured == 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "$(InstallTitle)" ""
  nsDialogs::Create 1018
  Pop $0
  StrCmp $0 error 0 +2
    Abort
  ${NSD_CreateLabel} 0 0u 100% 10u "$(ScopeTitle)"
  Pop $0
  ${NSD_CreateRadioButton} 0 13u 100% 14u "$(CurrentUser)"
  Pop $1
  ${NSD_AddStyle} $1 ${WS_GROUP}
  ${NSD_CreateRadioButton} 0 29u 100% 14u "$(AllUsers)"
  Pop $ScopeMachine
  ${If} $Machine == 1
    ${NSD_Check} $ScopeMachine
  ${Else}
    ${NSD_Check} $1
  ${EndIf}
  ${GetOptions} $CMDLINE "/AllUsers" $0
  ${IfNot} ${Errors}
    EnableWindow $1 0
  ${EndIf}
  ${NSD_OnClick} $1 ScopeChanged
  ${NSD_OnClick} $ScopeMachine ScopeChanged

  ${NSD_CreateLabel} 0 54u 100% 10u "$(InstallLocation)"
  Pop $0
  ${NSD_CreateDirRequest} 0 67u 77% 13u "$INSTDIR"
  Pop $Location
  ${NSD_AddStyle} $Location ${WS_GROUP}
  ${NSD_CreateBrowseButton} 79% 66u 21% 15u "$(^BrowseBtn)"
  Pop $0
  ${NSD_OnClick} $0 BrowseLocation

  ${NSD_CreateCheckbox} 0 92u 100% 14u "$(CustomizeStartMenu)"
  Pop $0
  ${NSD_SetState} $0 $CustomizeMenu
  ${NSD_OnClick} $0 CustomizeMenuChanged
  ${NSD_CreateLabel} 0 115u 100% 22u ""
  Pop $SetupMessage
  Call SetSetupButton
  nsDialogs::Show
FunctionEnd

Function ScopeChanged
  Pop $0
  ${NSD_GetState} $ScopeMachine $0
  ${If} $0 != $Machine
    StrCpy $Machine $0
    Call SetInstallScope
    ${NSD_SetText} $Location "$INSTDIR"
    ${NSD_SetText} $SetupMessage ""
  ${EndIf}
FunctionEnd

Function BrowseLocation
  Pop $0
  ${NSD_GetText} $Location $0
  nsDialogs::SelectFolderDialog "$(InstallLocation)" "$0"
  Pop $0
  ${If} $0 != error
    ${NSD_SetText} $Location "$0"
    ${NSD_SetText} $SetupMessage ""
  ${EndIf}
FunctionEnd

Function CustomizeMenuChanged
  Pop $0
  ${NSD_GetState} $0 $CustomizeMenu
  Call SetSetupButton
FunctionEnd

Function SetSetupButton
  GetDlgItem $0 $HWNDPARENT 1
  ${If} $CustomizeMenu == ${BST_CHECKED}
    SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^NextBtn)"
  ${Else}
    SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^InstallBtn)"
  ${EndIf}
FunctionEnd

Function ApplySetup
  ${NSD_GetText} $Location $0
  ${If} $0 == ""
    Goto invalid_location
  ${EndIf}
  System::Call 'shlwapi::PathIsRelativeW(w r0) i.r1'
  ${If} $1 != 0
    Goto invalid_location
  ${EndIf}
  System::Call 'kernel32::GetFullPathNameW(w r0, i ${NSIS_MAX_STRLEN}, w .r2, p 0) i.r1'
  ${If} $1 == 0
  ${OrIf} $1 >= ${NSIS_MAX_STRLEN}
    Goto invalid_location
  ${EndIf}
  IfFileExists "$2\*.*" valid_location
  IfFileExists "$2" invalid_location
  valid_location:
  StrCpy $INSTDIR $2
  ${NSD_SetText} $SetupMessage ""
  ${If} $Machine == 1
    System::Call 'shell32::IsUserAnAdmin() i.r0'
    ${If} $0 == 0
      StrCpy $0 "/AllUsers /Configured"
      ${If} $CustomizeMenu == ${BST_CHECKED}
        StrCpy $0 "$0 /CustomizeMenu"
      ${EndIf}
      ClearErrors
      ; NSIS takes the rest of the command line as the unquoted /D= path.
      ExecShell "runas" "$EXEPATH" '$0 /D=$INSTDIR' SW_SHOWNORMAL
      ${If} ${Errors}
        ${NSD_SetText} $SetupMessage "$(PermissionRequired)"
        Abort
      ${EndIf}
      Quit
    ${EndIf}
  ${EndIf}
  Return

  invalid_location:
  ${NSD_SetText} $SetupMessage "$(InvalidLocation)"
  Abort
FunctionEnd

Function StartMenuPage
  ${If} $Passive == 1
  ${OrIf} $CustomizeMenu != ${BST_CHECKED}
    Abort
  ${EndIf}
FunctionEnd

Function CompletePage
  ${If} $Installed != 1
  ${OrIf} $Passive == 1
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "$(InstallComplete)" ""
  nsDialogs::Create 1018
  Pop $0
  StrCmp $0 error 0 +2
    Abort
  ${If} $Machine == 0
    ${NSD_CreateCheckbox} 0 12u 100% 14u "$(OpenLonga)"
    Pop $RunLonga
    ${NSD_Check} $RunLonga
  ${EndIf}
  ${NSD_CreateCheckbox} 0 35u 100% 14u "$(DesktopShortcut)"
  Pop $MakeShortcut
  ${NSD_Check} $MakeShortcut
  GetDlgItem $0 $HWNDPARENT 1
  SendMessage $0 ${WM_SETTEXT} 0 "STR:$(DoneButton)"
  GetDlgItem $0 $HWNDPARENT 2
  EnableWindow $0 0
  GetDlgItem $0 $HWNDPARENT 3
  EnableWindow $0 0
  nsDialogs::Show
FunctionEnd

Function FinishInstall
  ${NSD_GetState} $MakeShortcut $0
  ${If} $0 == ${BST_CHECKED}
    Call DesktopShortcut
  ${EndIf}
  ${If} $Machine == 0
    ${NSD_GetState} $RunLonga $0
    ${If} $0 == ${BST_CHECKED}
      Exec '$\"$INSTDIR\${MAIN}$\"'
    ${EndIf}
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
  Goto installed
  install_failed:
    SetErrorLevel 2
    Abort "$(CloseLonga)"
  installed:
    StrCpy $Installed 1
    SetAutoClose true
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
