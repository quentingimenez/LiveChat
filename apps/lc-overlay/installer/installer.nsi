; Installer of the overlay (`bundle.windows.nsis.template`).
;
; Derived from the template of tauri-cli 2.12.4
; (crates/tauri-bundler/src/bundle/windows/nsis/installer.nsi), which Tauri
; fills with the values between double braces. Compare the two when tauri-cli
; changes: dev/tests/installer.test.mjs fails until the version above is the
; one the CI installs.
;
; What differs from it:
; - pages: options.nsh, pages.nsh and theme.nsh instead of the Modern UI
;   wizard, and no choice between « uninstall first » and « install over »: an
;   install in place is always replaced;
; - shortcuts and start with Windows follow the choices of options.nsh;
; - the uninstaller also removes %APPDATA%\LiveChat when asked to remove the
;   settings: the template only knows the folders named after the identifier;
; - what LiveChat does not use is gone (other install modes, WiX migration,
;   license, languages, associations…). Turning one of these on in the
;   configuration stops the build below instead of being ignored.

; A misspelt constant or text is only a warning by default.
!pragma warning error all

Unicode true
ManifestDPIAware true
ManifestDPIAwareness PerMonitorV2

!if "{{compression}}" == "none"
  SetCompress off
!else
  SetCompressor /SOLID "{{compression}}"
!endif

; Ahead of any plugin command.
{{#if signed_plugins_path}}
!addplugindir "{{signed_plugins_path}}"
{{/if}}
!addplugindir "{{additional_plugins_path}}"

!include LogicLib.nsh
!include nsDialogs.nsh
!include WinMessages.nsh
!include FileFunc.nsh
!include x64.nsh
!include "Win\COM.nsh"
!include "Win\Propkey.nsh"
!include "Win\RestartManager.nsh"
!include "utils.nsh"

!define MANUFACTURER "{{manufacturer}}"
!define PRODUCTNAME "{{product_name}}"
!define VERSION "{{version}}"
!define INSTALLMODE "{{install_mode}}"
!define ARCH "{{arch}}"
!define MAINBINARYNAME "{{main_binary_name}}"
!define BUNDLEID "{{bundle_id}}"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
!define MANUKEY "Software\${MANUFACTURER}"
!define MANUPRODUCTKEY "${MANUKEY}\${PRODUCTNAME}"
!define WEBVIEW2APPGUID "{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
; Folder of config.json in %APPDATA%, shared by the stable app and the beta
; (CONFIG_DIR_NAME in src/config.rs).
!define CONFIG_DIR_NAME "LiveChat"

; Options of the configuration this template does not implement.
!if "${INSTALLMODE}" != "currentUser"
  !error "installer.nsi only installs for the current user"
!endif
!if "{{install_webview2_mode}}" != "downloadBootstrapper"
  !error "installer.nsi only downloads WebView2 (webviewInstallMode)"
!endif
!if "{{license}}{{start_menu_folder}}{{sidebar_image}}{{header_image}}{{uninstaller_header_image}}{{minimum_webview2_version}}" != ""
  !error "installer.nsi has no license, start menu folder, image nor minimum WebView2 version"
!endif
!if "{{allow_downgrades}}" != "true"
  !error "installer.nsi always accepts an older version"
!endif
!if "{{homepage}}" != ""
  !error "installer.nsi writes no home page in the installed applications"
!endif
{{#if file_associations}}
!error "installer.nsi registers no file association"
{{/if}}
{{#if deep_link_protocols}}
!error "installer.nsi registers no deep link"
{{/if}}

Var PassiveMode ; /P: progress only, no question
Var UpdateMode ; /UPDATE: run by the app's updater
Var NoShortcutMode ; /NS

Name "${PRODUCTNAME}"
OutFile "{{out_file}}"
Icon "{{installer_icon}}"
UninstallIcon "{{uninstaller_icon}}"
XPStyle on
ChangeUI all "${NSISDIR}\Contrib\UIs\modern.exe"
InstProgressFlags smooth
; No « : Terminé » in the title bar, also shown when the install failed.
SubCaption 3 " "
SubCaption 4 " "
UninstallSubCaption 1 " "
UninstallSubCaption 2 " "
; The only standard button we show is the way out of a failed install.
MiscButtonText " " " " "$(close)" "$(close)"
ShowInstDetails hide
ShowUninstDetails hide
; The last page follows by itself; a failed install stays on its message.
AutoCloseWindow true
RequestExecutionLevel user

; Never used as is: .onInit replaces it unless /D= gave a folder.
!define PLACEHOLDER_INSTALL_DIR "placeholder\${PRODUCTNAME}"
InstallDir "${PLACEHOLDER_INSTALL_DIR}"

VIProductVersion "{{version_with_build}}"
VIAddVersionKey "ProductName" "${PRODUCTNAME}"
VIAddVersionKey "FileDescription" "${PRODUCTNAME}"
VIAddVersionKey "LegalCopyright" "{{copyright}}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

!if "{{uninstaller_sign_cmd}}" != ""
  !uninstfinalize '{{uninstaller_sign_cmd}}'
!endif

!include "{{installer_hooks}}"

{{#each languages}}
LoadLanguageFile "${NSISDIR}\Contrib\Language files\\{{this}}.nlf"
{{/each}}
{{#each language_files}}
!include "{{this}}"
{{/each}}

!macro _ReadFlag FLAG OUT
  ClearErrors
  ${GetOptions} $CMDLINE "${FLAG}" $R0
  ${IfNot} ${Errors}
    StrCpy ${OUT} 1
  ${EndIf}
!macroend

; Says what is going on, instead of the line NSIS writes for each file.
!macro _Step TEXT
  SetDetailsPrint both
  DetailPrint "${TEXT}"
  SetDetailsPrint listonly
!macroend
!define Step "!insertmacro _Step"

; Stops with a reason, shown on the progress page. UN is "" or "un.".
!macro _Fail UN TITLE REASON
  Push "${TITLE}"
  Call ${UN}ThemeFailure
  SetDetailsPrint both
  Abort "${REASON}"
!macroend
!define Fail '!insertmacro _Fail "" "$(installFailed)"'

; Closes a running LiveChat, asking first unless the run is silent or passive.
; Restart Manager lets it end by itself, and only stops one that has not
; answered after 30 seconds.
!macro _CloseRunningApp UN TITLE
  !insertmacro RestartManager_StartSession $R0
  ${If} $R0 != ""
    StrCpy $R1 0
    !insertmacro RestartManager_RegisterFile $R0 "$INSTDIR\${MAINBINARYNAME}.exe"
    ${If} $0 = 0
      System::Call 'RSTRTMGR::RmGetList(p R0, *i .r1, *i .r2, p 0, *i .r3) i .R1'
    ${EndIf}
    ${If} $R1 = ${ERROR_MORE_DATA} ; at least one process runs it
      StrCpy $R1 1 ; not closed
      ${If} $PassiveMode = 1
      ${OrIf} ${Cmd} `MessageBox MB_OKCANCEL|MB_ICONINFORMATION "$(appRunning)" /SD IDOK IDOK`
        ${Step} "$(appClosing)"
        System::Call 'RSTRTMGR::RmShutdown(p R0, i ${RmForceShutdown}, p 0) i .R1'
      ${EndIf}
    ${Else}
      StrCpy $R1 0
    ${EndIf}
    !insertmacro RestartManager_EndSession $R0
    ${If} $R1 <> 0
      !insertmacro _Fail "${UN}" "${TITLE}" "$(appStillRunning)"
    ${EndIf}
  ${EndIf}
!macroend
!define CloseRunningApp '!insertmacro _CloseRunningApp "" "$(installFailed)"'
!define un.CloseRunningApp '!insertmacro _CloseRunningApp "un." "$(uninstallFailed)"'

; Copies one file. A program that holds it (an antivirus, most of the time) may
; let it go within a few seconds; past that the install stops, since a missing
; file would leave a LiveChat that does not start.
!macro _CopyFile NAME SOURCE
  StrCpy $R9 "${NAME}"
  StrCpy $R8 0
  ${Do}
    ClearErrors
    File /a "/oname=${NAME}" "${SOURCE}"
    ${IfNot} ${Errors}
      ${ExitDo}
    ${EndIf}
    IntOp $R8 $R8 + 1
    ${If} $R8 >= 10
      ${Fail} "$(fileRefused)"
    ${EndIf}
    Sleep 500
  ${Loop}
!macroend
!define CopyFile "!insertmacro _CopyFile"

Function .onInit
  !insertmacro _ReadFlag "/P" $PassiveMode
  !insertmacro _ReadFlag "/NS" $NoShortcutMode
  !insertmacro _ReadFlag "/UPDATE" $UpdateMode
  !insertmacro SetContext

  ${If} $INSTDIR == "${PLACEHOLDER_INSTALL_DIR}"
    ; Where it was installed last, else the default folder.
    StrCpy $INSTDIR "$LOCALAPPDATA\${PRODUCTNAME}"
    ReadRegStr $R0 HKCU "${MANUPRODUCTKEY}" ""
    ${If} $R0 != ""
      StrCpy $INSTDIR $R0
    ${EndIf}
  ${EndIf}
  Call OptionsInit
FunctionEnd

Function .onGUIInit
  Call ThemeInit
FunctionEnd

Section WebView2
  ; An update runs from a LiveChat that already displays its windows.
  ${If} $UpdateMode = 1
    Return
  ${EndIf}
  ${If} ${RunningX64}
    ReadRegStr $4 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\${WEBVIEW2APPGUID}" "pv"
  ${Else}
    ReadRegStr $4 HKLM "SOFTWARE\Microsoft\EdgeUpdate\Clients\${WEBVIEW2APPGUID}" "pv"
  ${EndIf}
  ${If} $4 == ""
    ReadRegStr $4 HKCU "SOFTWARE\Microsoft\EdgeUpdate\Clients\${WEBVIEW2APPGUID}" "pv"
  ${EndIf}
  ${If} $4 != ""
    Return
  ${EndIf}

  InitPluginsDir
  StrCpy $6 "$PLUGINSDIR\MicrosoftEdgeWebview2Setup.exe"
  ${Step} "$(webview2Downloading)"
  NSISdl::download_quiet "https://go.microsoft.com/fwlink/p/?LinkId=2124703" $6
  Pop $0
  ${If} $0 != "success"
    ${Fail} "$(webview2Failed)"
  ${EndIf}
  ${Step} "$(webview2Installing)"
  ClearErrors
  ExecWait '"$6" {{webview2_installer_args}} /install' $0
  ${If} ${Errors} ; not started: blocked, or not a program at all
    StrCpy $0 "$(webview2Blocked)"
    ${Fail} "$(webview2Failed)"
  ${EndIf}
  ${If} $0 <> 0
    ${Fail} "$(webview2Failed)"
  ${EndIf}
SectionEnd

Section Install
  ${CloseRunningApp}
  ${Step} "$(copying)"
  SetOutPath $INSTDIR

  ; A refused file sets the error flag instead of opening a box of NSIS.
  SetOverwrite try
  ${CopyFile} "${MAINBINARYNAME}.exe" "{{main_binary_path}}"
  {{#each resources_dirs}}
    CreateDirectory "$INSTDIR\\{{this}}"
  {{/each}}
  {{#each resources}}
    ${CopyFile} "{{this.[1]}}" "{{no-escape @key}}"
  {{/each}}
  {{#each binaries}}
    ${CopyFile} "{{this}}" "{{no-escape @key}}"
  {{/each}}

  ClearErrors
  WriteUninstaller "$INSTDIR\uninstall.exe"
  ${If} ${Errors}
    StrCpy $R9 "uninstall.exe"
    ${Fail} "$(fileRefused)"
  ${EndIf}
  ; Folder of the next install.
  WriteRegStr HKCU "${MANUPRODUCTKEY}" "" $INSTDIR

  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\""
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "$\"$INSTDIR$\""
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" "1"
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" "1"
  ${GetSize} "$INSTDIR" "/M=uninstall.exe /S=0K /G=0" $0 $1 $2
  IntOp $0 $0 + {{estimated_size}}
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTKEY}" "EstimatedSize" "$0"

  ${If} $UpdateMode <> 1
    Call OptionsApply
  ${EndIf}
SectionEnd

Function .onInstSuccess
  ; /R: start LiveChat again after a silent or passive install, with the
  ; arguments that follow /ARGS. The window has a button for it.
  ${If} $PassiveMode = 1
  ${OrIf} ${Silent}
    ClearErrors
    ${GetOptions} $CMDLINE "/R" $R0
    ${IfNot} ${Errors}
      ${GetOptions} $CMDLINE "/ARGS" $R0
      nsis_tauri_utils::RunAsUser "$INSTDIR\${MAINBINARYNAME}.exe" "$R0"
    ${EndIf}
  ${EndIf}
FunctionEnd

Function un.onInit
  !insertmacro _ReadFlag "/P" $PassiveMode
  !insertmacro _ReadFlag "/UPDATE" $UpdateMode
  !insertmacro SetContext
  StrCpy $DeleteData 0
  !insertmacro _OptionFromCommandLine "DELETEDATA" $DeleteData
FunctionEnd

Function un.onGUIInit
  Call un.ThemeInit
FunctionEnd

; Removes a folder of the user's profile with its content. PARENT comes from
; Windows: when it cannot tell, nothing is removed. WebView2 closes a moment
; after LiveChat and holds its files until then, hence the few tries.
!macro _RemoveDataFolder PARENT NAME
  ${If} "${PARENT}" != ""
    ${For} $R8 1 10
      RMDir /r "${PARENT}\${NAME}"
      ${IfNot} ${FileExists} "${PARENT}\${NAME}\*.*"
        ${Break}
      ${EndIf}
      Sleep 500
    ${Next}
  ${EndIf}
!macroend

Section Uninstall
  ; AutoCloseWindow only counts for the installer.
  SetAutoClose true
  ; First: refusing to close LiveChat leaves everything in place.
  ${un.CloseRunningApp}
  ${Step} "$(removing)"

  ; Then the application itself, with the same patience as _CopyFile: as long
  ; as it is there, LiveChat stays whole and can be uninstalled again.
  ${For} $R8 1 10
    Delete "$INSTDIR\${MAINBINARYNAME}.exe"
    ${IfNot} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
      ${Break}
    ${EndIf}
    Sleep 500
  ${Next}
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    !insertmacro _Fail "un." "$(uninstallFailed)" "$(appKept)"
  ${EndIf}
  !insertmacro RemoveMicrophone

  ${If} $UpdateMode <> 1
    !insertmacro DeleteAppUserModelId
    !insertmacro RemoveShortcut "${STARTMENU_LINK}"
    !insertmacro RemoveShortcut "${DESKTOP_LINK}"
    !insertmacro RemoveAutostart
  ${EndIf}

  ; Only what the installer wrote, file by file: the user may have chosen a
  ; folder that holds something else. RMDir without /r keeps a folder that is
  ; not empty.
  {{#each resources}}
    Delete "$INSTDIR\\{{this.[1]}}"
  {{/each}}
  {{#each binaries}}
    Delete "$INSTDIR\\{{this}}"
  {{/each}}
  Delete "$INSTDIR\uninstall.exe"
  {{#each resources_ancestors}}
  RMDir /REBOOTOK "$INSTDIR\\{{this}}"
  {{/each}}
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNINSTKEY}"

  ${If} $DeleteData = 1
  ${AndIf} $UpdateMode <> 1
    DeleteRegKey HKCU "${MANUPRODUCTKEY}"
    DeleteRegKey /ifempty HKCU "${MANUKEY}"
    !insertmacro _RemoveDataFolder "$APPDATA" "${BUNDLEID}"
    !insertmacro _RemoveDataFolder "$LOCALAPPDATA" "${BUNDLEID}"
    ; The stable app and the beta read the same configuration: it goes with the
    ; last of them.
    ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LiveChat" "UninstallString"
    ReadRegStr $1 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LiveChat Next" "UninstallString"
    ${If} "$0$1" == ""
      !insertmacro _RemoveDataFolder "$APPDATA" "${CONFIG_DIR_NAME}"
    ${EndIf}
  ${EndIf}
SectionEnd
