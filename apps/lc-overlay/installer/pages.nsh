; Pages of the installer and of the uninstaller.
;
;   installer    options → progress → done
;   uninstaller  confirmation → progress → done
;
; A passive run (/P, what the app's updater uses) shows the progress only.

Var Page.Primary
Var Page.StartMenu
Var Page.Desktop
Var Page.Autostart
Var Page.Folder
Var Page.Error
Var Page.DeleteData
Var DeleteData ; 1 to remove the settings with the app

!insertmacro THEME_FUNCTIONS ""

; --- Installer -----------------------------------------------------------------

; Compares this version with the one in place: $R0 is 0 (same), 1 (newer) or
; -1 (older).
!macro _CompareWithPrevious
  nsis_tauri_utils::SemverCompare "${VERSION}" "$Options.Previous"
  Pop $R0
!macroend

Function OptionsPage
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call ThemePage

  StrCpy $R1 "$(versionNew)"
  StrCpy $R2 "$(install)"
  ${If} $Options.Previous != ""
    !insertmacro _CompareWithPrevious
    ${If} $R0 = 1
      StrCpy $R1 "$(versionUpdate)"
      StrCpy $R2 "$(update)"
    ${ElseIf} $R0 = -1
      StrCpy $R1 "$(versionDowngrade)"
      StrCpy $R2 "$(downgrade)"
    ${Else}
      StrCpy $R1 "$(versionSame)"
      StrCpy $R2 "$(reinstall)"
    ${EndIf}
  ${EndIf}
  Push "${PRODUCTNAME}"
  Push $R1
  Call ThemeHeader

  ${ThemeLabel} $0 ${MARGIN} 108 ${CONTENT_W} 20 $Theme.FontSmall ${COLOR_SOFT} "$(folder)"
  ${ThemeButton} $Page.Folder folder ${MARGIN} 130 ${CONTENT_W} 36 "$INSTDIR" OptionsChangeFolder
  ; An install in place is replaced where it is: another folder would leave the
  ; old copy behind, without an uninstaller.
  ${If} $Options.Previous != ""
    EnableWindow $Page.Folder 0
  ${EndIf}
  ${ThemeLabel} $Page.Error ${MARGIN} 170 ${CONTENT_W} 20 $Theme.FontSmall ${COLOR_RED} ""

  ${ThemeLabel} $0 ${MARGIN} 194 180 20 $Theme.FontSmall ${COLOR_SOFT} "$(shortcuts)"
  ${ThemeCheck} $Page.StartMenu ${MARGIN} 216 170 30 "$(startMenu)" $Options.StartMenu
  ${ThemeCheck} $Page.Desktop ${MARGIN} 246 170 30 "$(desktop)" $Options.Desktop
  ${ThemeLabel} $0 230 194 180 20 $Theme.FontSmall ${COLOR_SOFT} "$(startup)"
  ${ThemeCheck} $Page.Autostart 230 216 198 30 "$(autostart)" $Options.Autostart

  ${ThemeButton} $0 secondary 172 ${BUTTON_Y} 100 ${BUTTON_H} "$(cancel)" ThemeOnCancel
  ${ThemeButton} $Page.Primary primary 284 ${BUTTON_Y} 144 ${BUTTON_H} $R2 ThemeOnNext
  ${NSD_SetFocus} $Page.Primary
  nsDialogs::Show
FunctionEnd

; Folder picker of Windows. Like NSIS's own page, the product's name is added
; to the chosen folder unless it already ends with it.
Function OptionsChangeFolder
  Pop $Paint.Control
  System::Store S
  StrCpy $5 ""
  System::Call 'ole32::CoCreateInstance(g "{DC1C5A9C-E88A-4DDE-A5A1-60F82A20AEF7}", p 0, i 1, g "{D57C7288-D4AD-4768-BE02-9D969532D960}", *p.r0) i.r1'
  ${If} $1 = 0
    ; IFileDialog: SetOptions (pick folders, real ones), SetTitle, Show, GetResult.
    System::Call '$0->9(i 0x60)'
    System::Call '$0->17(w "$(folderTitle)")'
    System::Call '$0->3(p $HWNDPARENT) i.r1'
    ${If} $1 = 0
      System::Call '$0->20(*p.r2) i.r1'
      ${If} $1 = 0
        ; IShellItem::GetDisplayName(SIGDN_FILESYSPATH)
        System::Call '$2->5(i 0x80058000, *p.r3) i.r1'
        ${If} $1 = 0
          ; Copies up to the end of the text, and never reads past it.
          System::Call 'kernel32::lstrcpynW(w .r5, p r3, i ${NSIS_MAX_STRLEN})'
          System::Call 'ole32::CoTaskMemFree(p r3)'
        ${EndIf}
        System::Call '$2->2()'
      ${EndIf}
    ${EndIf}
    System::Call '$0->2()'
  ${EndIf}
  Push $5
  System::Store L
  Pop $0
  ${If} $0 != ""
    ${GetFileName} $0 $1
    ${If} $1 != "${PRODUCTNAME}"
      ; "D:\" already ends with the separator.
      StrCpy $1 $0 1 -1
      ${If} $1 != "\"
        StrCpy $0 "$0\"
      ${EndIf}
      StrCpy $0 "$0${PRODUCTNAME}"
    ${EndIf}
    StrCpy $INSTDIR $0
    ${NSD_SetText} $Page.Folder $INSTDIR
    ${NSD_SetText} $Page.Error ""
    System::Call 'user32::InvalidateRect(p $Page.Folder, p 0, i 0)'
  ${EndIf}
FunctionEnd

Function OptionsPageLeave
  ${NSD_GetState} $Page.StartMenu $Options.StartMenu
  ${NSD_GetState} $Page.Desktop $Options.Desktop
  ${NSD_GetState} $Page.Autostart $Options.Autostart

  ; The install runs without administrator rights: say now, on this page, that
  ; the folder cannot be written rather than fail halfway.
  ${If} ${FileExists} "$INSTDIR\*.*"
    StrCpy $R1 0
  ${Else}
    StrCpy $R1 1 ; created here: removed if it turns out useless
  ${EndIf}
  ClearErrors
  CreateDirectory "$INSTDIR"
  GetTempFileName $R0 "$INSTDIR"
  ${If} ${Errors}
    ${If} $R1 = 1
      RMDir "$INSTDIR"
    ${EndIf}
    ${NSD_SetText} $Page.Error "$(folderRefused)"
    Abort
  ${EndIf}
  Delete $R0
FunctionEnd

Function ProgressPage
  Push "${PRODUCTNAME}"
  ${If} $Options.Previous == ""
    Push "$(installing)"
  ${Else}
    Push "$(updating)"
  ${EndIf}
  Call ThemeProgress
FunctionEnd

Function DonePage
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call ThemePage
  StrCpy $R1 "$(doneInstalled)"
  ${If} $Options.Previous != ""
    !insertmacro _CompareWithPrevious
    ${If} $R0 = 1
      StrCpy $R1 "$(doneUpdated)"
    ${EndIf}
  ${EndIf}
  Push $R1
  Push "$(versionNew)"
  Call ThemeHeader
  ${ThemeLabel} $0 ${MARGIN} 128 ${CONTENT_W} 60 $Theme.Font ${COLOR_TEXT} "$(doneHint)"
  ${ThemeButton} $0 secondary 172 ${BUTTON_Y} 100 ${BUTTON_H} "$(close)" ThemeOnNext
  ${ThemeButton} $Page.Primary primary 284 ${BUTTON_Y} 144 ${BUTTON_H} "$(launch)" DoneLaunch
  ${NSD_SetFocus} $Page.Primary
  nsDialogs::Show
FunctionEnd

Function DoneLaunch
  Pop $Paint.Control
  nsis_tauri_utils::RunAsUser "${APP_EXE}" ""
  Call ThemeNext
FunctionEnd

Page custom OptionsPage OptionsPageLeave
Page instfiles "" ProgressPage
Page custom DonePage

; --- Uninstaller ---------------------------------------------------------------

!insertmacro THEME_FUNCTIONS "un."

Function un.ConfirmPage
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call un.ThemePage
  Push "$(uninstallTitle)"
  Push "$(versionNew)"
  Call un.ThemeHeader
  ${ThemeLabel} $0 ${MARGIN} 128 ${CONTENT_W} 40 $Theme.Font ${COLOR_TEXT} "$(uninstallHint)"
  ${ThemeCheck} $Page.DeleteData ${MARGIN} 184 ${CONTENT_W} 30 "$(deleteData)" $DeleteData
  ${ThemeLabel} $0 60 214 368 40 $Theme.FontSmall ${COLOR_FAINT} "$(deleteDataHint)"
  ${ThemeButton} $0 secondary 172 ${BUTTON_Y} 100 ${BUTTON_H} "$(cancel)" un.ThemeOnCancel
  ${ThemeButton} $Page.Primary danger 284 ${BUTTON_Y} 144 ${BUTTON_H} "$(uninstall)" un.ThemeOnNext
  ${NSD_SetFocus} $Page.Primary
  nsDialogs::Show
FunctionEnd

Function un.ConfirmPageLeave
  ${NSD_GetState} $Page.DeleteData $DeleteData
FunctionEnd

Function un.ProgressPage
  Push "${PRODUCTNAME}"
  Push "$(uninstalling)"
  Call un.ThemeProgress
FunctionEnd

Function un.DonePage
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
  Call un.ThemePage
  Push "$(doneUninstalled)"
  ; What is left, not what was asked: the beta may still need the settings.
  ${If} $DeleteData = 1
  ${AndIfNot} ${FileExists} "$APPDATA\${CONFIG_DIR_NAME}\*.*"
    Push "$(doneDataDeleted)"
  ${Else}
    Push "$(doneDataKept)"
  ${EndIf}
  Call un.ThemeHeader
  ${ThemeButton} $Page.Primary primary 284 ${BUTTON_Y} 144 ${BUTTON_H} "$(close)" un.ThemeOnNext
  ${NSD_SetFocus} $Page.Primary
  nsDialogs::Show
FunctionEnd

UninstPage custom un.ConfirmPage un.ConfirmPageLeave
UninstPage instfiles "" un.ProgressPage
UninstPage custom un.DonePage
