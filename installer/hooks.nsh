; Pinterest Wallpaper RS - NSIS installer hooks (Step 9).
;
; Wired via bundle.windows.nsis.installerHooks in
; src-tauri/tauri.conf.json. Per-user install (currentUser), silent
; /S supported, WebView2 download bootstrapper (tauri.conf.json).
;
; Rules (plan section 4, regression-tested in
; crates/core/tests/installer_hooks.rs):
; - No prompt of our own, ever: no message boxes, no keypress waits.
;   The ONLY possible prompt is one Windows UAC prompt from
;   --register-tasks / --unregister-tasks for the SYSTEM pre-logon
;   task; declining degrades gracefully (pre-logon OFF on install,
;   clear warning on uninstall).
; - config.json / data\ / Favorites\ are NEVER deleted or
;   overwritten, on install, update or uninstall.
; - -RS isolation: only PinterestWallpaper-RS-* tasks and the
;   "Pinterest Wallpaper Tray-RS" shortcut are touched (the exe's
;   --register-tasks/--unregister-tasks enforce the names).
; - Every stage logs to data\install.log + DetailPrint, ending in
;   an explicit SUCCESS / FAILURE line (never a silent "Done").
;
; Honest label: untested-needs-Windows. Macro names and $UpdateMode
; follow Tauri v2's NSIS template; CI (windows-latest) and the
; user's PC verify the real installer. Note PREUNINSTALL also runs
; during update/reinstall, so unregister is gated to a true
; uninstall ($UpdateMode <> 1 and not the in-place uninstaller run
; an installer performs before reinstalling, $EXEDIR = $INSTDIR).

!macro PW_LOG _TEXT
  DetailPrint "${_TEXT}"
  CreateDirectory "$INSTDIR\data"
  ClearErrors
  FileOpen $9 "$INSTDIR\data\install.log" a
  ${IfNot} ${Errors}
    FileSeek $9 0 END
    FileWrite $9 "${_TEXT}$\r$\n"
    FileClose $9
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  !insertmacro PW_LOG "Pinterest Wallpaper RS install starting (per-user, -RS names)."
  ${If} ${FileExists} "$INSTDIR\config.json"
    !insertmacro PW_LOG "Existing config.json found; it will be preserved."
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\Favorites\*.*"
    !insertmacro PW_LOG "Existing Favorites folder found; it will be preserved."
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  CreateDirectory "$INSTDIR\data"
  CreateDirectory "$INSTDIR\Favorites"
  ; First install only: seed a blank bring-your-own-feed config.
  ; An existing config.json is never overwritten (update-safe).
  ${IfNot} ${FileExists} "$INSTDIR\config.json"
    ${If} ${FileExists} "$INSTDIR\config.example.json"
      CopyFiles "$INSTDIR\config.example.json" "$INSTDIR\config.json"
      !insertmacro PW_LOG "Created config.json from config.example.json (blank feed; bring your own feed)."
    ${EndIf}
  ${EndIf}
  ; No desktop shortcuts ever (plan 1.6 item 45): remove the one
  ; Tauri's template may have created. Start Menu + Startup tray
  ; shortcut (-RS) are the entry points.
  Delete "$DESKTOP\Pinterest Wallpaper RS.lnk"

  ; Register -RS Apply/Refill tasks + Startup tray shortcut, plus
  ; the SYSTEM pre-logon task (one UAC prompt; declining leaves
  ; pre-logon OFF and changes the wallpaper just after logon).
  !insertmacro PW_LOG "Registering scheduled tasks and tray shortcut (--register-tasks). One Windows permission prompt may appear for the pre-logon task; declining is OK."
  ExecWait '"$INSTDIR\pinterest-wallpaper-rs.exe" --register-tasks' $0
  !insertmacro PW_LOG "--register-tasks exit code: $0"

  ExecWait '"$INSTDIR\pinterest-wallpaper-rs.exe" --self-check' $1
  !insertmacro PW_LOG "--self-check exit code: $1"

  ${If} $UpdateMode = 1
    ; Quiet update (/S /UPDATE /R from the updater plugin): the
    ; template relaunches the tray; startup verification of the
    ; pending update runs in the relaunched app. No preload refill
    ; (queue/data preserved), no second launch from here.
    ${If} $0 = 0
    ${AndIf} $1 = 0
      !insertmacro PW_LOG "SUCCESS: update installed; tasks re-registered, self-check OK, tray relaunches."
    ${Else}
      !insertmacro PW_LOG "FAILURE: update installed but verification failed (register=$0 self-check=$1). See data\install.log, data\wallpaper.log and data\update.log."
    ${EndIf}
  ${Else}
    ; Fresh install: preload the queue (blank feed = safe no-op),
    ; launch the tray, then verify it is actually running.
    !insertmacro PW_LOG "Preloading wallpaper queue (--refill --limit 15; blank feed is a safe no-op)."
    ExecWait '"$INSTDIR\pinterest-wallpaper-rs.exe" --refill --limit 15' $2
    !insertmacro PW_LOG "--refill exit code: $2"
    Exec '"$INSTDIR\pinterest-wallpaper-rs.exe"'
    Sleep 3000
    nsExec::ExecToStack 'cmd /C tasklist /FI "IMAGENAME eq pinterest-wallpaper-rs.exe" /NH | findstr /I "pinterest-wallpaper-rs.exe"'
    Pop $3
    Pop $4
    ${If} $0 = 0
    ${AndIf} $1 = 0
    ${AndIf} $3 = 0
      !insertmacro PW_LOG "SUCCESS: Pinterest Wallpaper RS is installed and the tray is running."
    ${Else}
      !insertmacro PW_LOG "FAILURE: install did not verify (register=$0 self-check=$1 tray-check=$3). See data\install.log and data\wallpaper.log, then re-run the installer (safe to re-run)."
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREFINISHPAGE
  ; The hook already launched + verified the tray; a finish-page
  ; "Run" checkbox would only open a second instance's window.
  !ifdef MUI_FINISHPAGE_RUN
    !undef MUI_FINISHPAGE_RUN
  !endif
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode = 1
  ${OrIf} $EXEDIR = $INSTDIR
    ; Update / reinstall: tasks, shortcut, config, data and
    ; Favorites all stay exactly as they are.
    !insertmacro PW_LOG "Update/reinstall uninstall phase: keeping -RS tasks, shortcut, config.json, data and Favorites."
  ${Else}
    ; True uninstall: remove only -RS tasks + Startup shortcut.
    ; One UAC prompt may appear for the SYSTEM task.
    !insertmacro PW_LOG "Removing -RS scheduled tasks and tray shortcut (--unregister-tasks). One Windows permission prompt may appear; config.json, data and Favorites are kept."
    ExecWait '"$INSTDIR\pinterest-wallpaper-rs.exe" --unregister-tasks' $0
    !insertmacro PW_LOG "--unregister-tasks exit code: $0"
    ${If} $0 <> 0
      !insertmacro PW_LOG "WARNING: some -RS entries could not be removed (admin approval declined?). The pre-logon boot task may still pre-set a wallpaper at boot. Re-run --unregister-tasks and approve the Windows prompt, or delete PinterestWallpaper-RS-PreApply in Task Scheduler as administrator."
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; Deliberately no Delete/RMDir of config.json, data\ or
  ; Favorites\: uninstall keeps them (plan 1.7 item 51).
  !insertmacro PW_LOG "Uninstall finished. Kept: config.json, data (queue/history/feedback) and Favorites in $INSTDIR - delete that folder by hand if you want them gone."
!macroend
