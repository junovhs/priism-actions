; Going online adds this entry, so the worker starts at sign-in.
!define PRIISM_RUN "Software\Microsoft\Windows\CurrentVersion\Run"

; The worker has no window, so Windows cannot ask it to close. Priism Actions can.
!macro PRIISM_STOP_WORKER
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    nsExec::Exec '"$INSTDIR\${MAINBINARYNAME}.exe" --stop-worker'
    Pop $0
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro PRIISM_STOP_WORKER
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ; Bring the worker back after an upgrade if it was online.
  ReadRegStr $0 HKCU "${PRIISM_RUN}" "Priism Actions"
  ${If} $0 != ""
    Delete "$LOCALAPPDATA\${BUNDLEID}\pause"
    Exec '$0'
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro PRIISM_STOP_WORKER
  ${If} $UpdateMode <> 1
    DeleteRegValue HKCU "${PRIISM_RUN}" "Priism Actions"
  ${EndIf}
!macroend
