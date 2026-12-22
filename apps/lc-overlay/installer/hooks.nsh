; Files of the overlay's installer, included by installer.nsi through
; `bundle.windows.nsis.installerHooks` (tauri.conf.json, tauri.beta.conf.json):
; the only path to this folder that Tauri hands to the template.

!include "${__FILEDIR__}\theme.nsh"
!include "${__FILEDIR__}\options.nsh"
!include "${__FILEDIR__}\pages.nsh"

; The soundboard microphone component lives outside the install folder: its
; DLL under Program Files, its COM registration and the change on the
; microphone's endpoint in HKLM. Uninstalling the overlay removes it with the
; bundled helper while the helper is still there. An update (/UPDATE) keeps
; it: the new overlay offers « Réparer » when the component's version changed.
;
; `lc-mic-setup status` runs without elevation and exits 0 only when
; something of ours is on the PC, so a PC that never set the microphone up
; is uninstalled without a UAC prompt. If the user refuses the prompt, the
; component stays: it passes the microphone through untouched while no
; overlay feeds it, and reinstalling LiveChat can remove it.

!macro RemoveMicrophone
  ${If} $UpdateMode <> 1
  ${AndIf} ${FileExists} "$INSTDIR\mic\lc-mic-setup.exe"
    nsExec::Exec '"$INSTDIR\mic\lc-mic-setup.exe" status'
    Pop $0
    ${If} $0 == 0
      ExecShellWait "runas" "$INSTDIR\mic\lc-mic-setup.exe" "uninstall" SW_HIDE
    ${EndIf}
  ${EndIf}
!macroend
