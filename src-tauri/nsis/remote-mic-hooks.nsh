; Standalone NSIS installer hooks for Remote Phone Mic (never edits upstream installer.nsi).
; Automatically stops any legacy ADB daemon locking `$INSTDIR\resources\adb\adb.exe`
; before overwriting or removing files during reinstalls, updates, and uninstalls.

!macro _REMOTE_MIC_UNLOCK_BUNDLED_ADB
  ${If} ${FileExists} "$INSTDIR\resources\adb\adb.exe"
    ; Politely ask the ADB server to exit (no console window, 3 s timeout).
    nsExec::ExecToStack /TIMEOUT=3000 '"$INSTDIR\resources\adb\adb.exe" kill-server'
    Pop $0
    Pop $1
    Sleep 250

    ; Verify `$INSTDIR\resources\adb\adb.exe` is unlocked. Only force-stop
    ; `adb.exe` if Windows still refuses to delete the file inside `$INSTDIR`.
    ClearErrors
    Delete "$INSTDIR\resources\adb\adb.exe"
    ${If} ${Errors}
      nsExec::ExecToStack /TIMEOUT=3000 'taskkill /F /IM adb.exe'
      Pop $0
      Pop $1
      Sleep 300
      Delete "$INSTDIR\resources\adb\adb.exe"
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro _REMOTE_MIC_UNLOCK_BUNDLED_ADB
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  !insertmacro _REMOTE_MIC_UNLOCK_BUNDLED_ADB
  ; On full uninstall (not an in-place update), also cleanly stop the shadow-staged
  ; ADB runtime daemon so no stray adb.exe remains running after uninstall.
  ${If} $UpdateMode <> 1
    ${If} ${FileExists} "$LOCALAPPDATA\${BUNDLEID}\adb-runtime\adb.exe"
      nsExec::ExecToStack /TIMEOUT=3000 '"$LOCALAPPDATA\${BUNDLEID}\adb-runtime\adb.exe" kill-server'
      Pop $0
      Pop $1
      Sleep 200
    ${EndIf}
  ${EndIf}
!macroend
