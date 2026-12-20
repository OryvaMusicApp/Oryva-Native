Unicode true
Name "Oryva Native Preview"
Icon "oryva.ico"
!ifndef PORTABLE
UninstallIcon "oryva.ico"
!endif
OutFile "${OUTPUT}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\Oryva Native Preview"
!ifdef PORTABLE
SilentInstall silent
!endif

Section
  !ifdef PORTABLE
    InitPluginsDir
    SetOutPath "$PLUGINSDIR"
  !else
    SetOutPath "$INSTDIR"
  !endif
  File /r "Oryva Native\*"
  !ifdef PORTABLE
    ExecWait '"$PLUGINSDIR\oryva-native.exe"' $0
    SetErrorLevel $0
  !else
    WriteUninstaller "$INSTDIR\Uninstall.exe"
    CreateShortcut "$SMPROGRAMS\Oryva Native Preview.lnk" "$INSTDIR\oryva-native.exe"
  !endif
SectionEnd

!ifndef PORTABLE
Section "Uninstall"
  Delete "$SMPROGRAMS\Oryva Native Preview.lnk"
  Delete "$INSTDIR\oryva-native.exe"
  RMDir /r "$INSTDIR\assets"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
SectionEnd
!endif
