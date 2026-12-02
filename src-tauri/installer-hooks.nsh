; Remove the "Start with Windows" entry so an uninstalled app is not launched at sign-in.
!macro NSIS_HOOK_POSTUNINSTALL
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Cliptrace"
!macroend
