; What the user chooses: Start menu shortcut, desktop shortcut, start with
; Windows. The options page and the command line set the same three variables.
;
; Windows itself remembers the choices: the shortcuts that exist and the `Run`
; value of the registry. A reinstall starts from them, so nothing the user
; removed by hand, turned off in LiveChat's settings or in the Task Manager
; comes back. An update (/UPDATE) never reads nor writes them.
;
; Command line, for a silent (/S) or passive (/P) install:
;   /STARTMENU=0|1  /DESKTOP=0|1  /AUTOSTART=0|1   any other value is ignored
;   /NS                                            no shortcut at all

!define STARTMENU_LINK "$SMPROGRAMS\${PRODUCTNAME}.lnk"
!define DESKTOP_LINK "$DESKTOP\${PRODUCTNAME}.lnk"
!define APP_EXE "$INSTDIR\${MAINBINARYNAME}.exe"
!define RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"
; Where the Task Manager records that it turned a `Run` value off.
!define APPROVED_KEY "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"

Var Options.Previous ; version already in $INSTDIR, "" for a first install
Var Options.StartMenu ; 1 or 0, like the next two
Var Options.Desktop
Var Options.Autostart

; Replaces OUT by the value of `/NAME=` when it is 0 or 1.
!macro _OptionFromCommandLine NAME OUT
  ClearErrors
  ${GetOptions} $CMDLINE "/${NAME}=" $R0
  ${IfNot} ${Errors}
    ${If} $R0 S== "0"
    ${OrIf} $R0 S== "1"
      StrCpy ${OUT} $R0
    ${EndIf}
  ${EndIf}
!macroend

; Sets OUT to 1 when LiveChat starts with Windows, as the app itself reads it
; (crate auto-launch): a `Run` value the Task Manager did not turn off, that
; is, whose last eight bytes in StartupApproved are zero (0x80000001 is HKCU).
; Run as administrator, the app writes in HKLM instead: this installer has no
; right to change that value, and leaves it to the app's own setting.
!macro _ReadAutostart OUT
  StrCpy ${OUT} 0
  ReadRegStr $R0 HKCU "${RUN_KEY}" "${PRODUCTNAME}"
  ${If} $R0 != ""
    StrCpy ${OUT} 1
    System::Call '*(i 0, i 0, i 0) p.R1'
    System::Call 'advapi32::RegGetValueW(p 0x80000001, w "${APPROVED_KEY}", w "${PRODUCTNAME}", i 0xFFFF, p 0, p R1, *i 12) i.R2'
    ${If} $R2 = 0
      System::Call '*$R1(i, i.R2, i.R3)'
      ${If} $R2 <> 0
      ${OrIf} $R3 <> 0
        StrCpy ${OUT} 0
      ${EndIf}
    ${EndIf}
    System::Free $R1
  ${EndIf}
!macroend

; Fills the choices: what is in place for a reinstall, else the defaults, then
; the command line. $INSTDIR must be known.
Function OptionsInit
  StrCpy $Options.Previous ""
  ${If} ${FileExists} "${APP_EXE}"
    ReadRegStr $Options.Previous HKCU "${UNINSTKEY}" "DisplayVersion"
  ${EndIf}

  ${If} $Options.Previous == ""
    StrCpy $Options.StartMenu 1
    StrCpy $Options.Desktop 0
    StrCpy $Options.Autostart 0
  ${Else}
    !insertmacro IsShortcutTarget "${STARTMENU_LINK}" "${APP_EXE}"
    Pop $Options.StartMenu
    !insertmacro IsShortcutTarget "${DESKTOP_LINK}" "${APP_EXE}"
    Pop $Options.Desktop
    !insertmacro _ReadAutostart $Options.Autostart
  ${EndIf}

  ${If} $NoShortcutMode = 1
    StrCpy $Options.StartMenu 0
    StrCpy $Options.Desktop 0
  ${EndIf}
  !insertmacro _OptionFromCommandLine "STARTMENU" $Options.StartMenu
  !insertmacro _OptionFromCommandLine "DESKTOP" $Options.Desktop
  !insertmacro _OptionFromCommandLine "AUTOSTART" $Options.Autostart
FunctionEnd

; Removes a shortcut, only when it opens this LiveChat: another program may
; own a file of the same name.
!macro RemoveShortcut LINK
  !insertmacro IsShortcutTarget "${LINK}" "${APP_EXE}"
  Pop $0
  ${If} $0 = 1
    !insertmacro UnpinShortcut "${LINK}"
    Delete "${LINK}"
  ${EndIf}
!macroend

; Creates or removes a shortcut. One that already opens LiveChat is left as
; it is, with the icon or the hotkey the user may have given it.
!macro _ApplyShortcut WANTED LINK
  ${If} ${WANTED} = 1
    !insertmacro IsShortcutTarget "${LINK}" "${APP_EXE}"
    Pop $0
    ${If} $0 = 0
      CreateShortcut "${LINK}" "${APP_EXE}"
      !insertmacro SetLnkAppUserModelId "${LINK}"
    ${EndIf}
  ${Else}
    !insertmacro RemoveShortcut "${LINK}"
  ${EndIf}
!macroend

; Same value name and argument as the app's own setting (lib.rs, plugin
; autostart). No StartupApproved entry means « enabled ».
!macro RemoveAutostart
  DeleteRegValue HKCU "${RUN_KEY}" "${PRODUCTNAME}"
  DeleteRegValue HKCU "${APPROVED_KEY}" "${PRODUCTNAME}"
!macroend

; Applies the choices to the machine.
Function OptionsApply
  !insertmacro _ApplyShortcut $Options.StartMenu "${STARTMENU_LINK}"
  !insertmacro _ApplyShortcut $Options.Desktop "${DESKTOP_LINK}"
  !insertmacro RemoveAutostart
  ${If} $Options.Autostart = 1
    WriteRegStr HKCU "${RUN_KEY}" "${PRODUCTNAME}" '"${APP_EXE}" --from-autostart'
  ${EndIf}
FunctionEnd
