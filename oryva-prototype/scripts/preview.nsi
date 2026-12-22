Unicode true
Name "Oryva Native"
BrandingText "Oryva Native 2.0.0.${BUILD_NUMBER}"
OutFile "${OUTPUT}"
ShowInstDetails nevershow

!define MULTIUSER_EXECUTIONLEVEL Highest
!define MULTIUSER_MUI
!define MULTIUSER_INSTALLMODE_DEFAULT_CURRENTUSER
!define MULTIUSER_INSTALLMODE_INSTDIR "Oryva Native Preview"
!define MULTIUSER_USE_PROGRAMFILES64
!define MULTIUSER_INSTALLMODE_COMMANDLINE
!include "MultiUser.nsh"
!include "MUI2.nsh"
!define MUI_ICON "oryva.ico"
!define MUI_UNICON "oryva.ico"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${NSISDIR}\Contrib\Graphics\Wizard\nsis3-metro.bmp"
!define MUI_ABORTWARNING
!define KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\OryvaNativePreview"

!insertmacro MULTIUSER_PAGE_INSTALLMODE
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE CheckDirectory
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\oryva-native.exe"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "Russian"

Function .onInit
  !insertmacro MULTIUSER_INIT
FunctionEnd

Function CheckDirectory
  ${If} ${FileExists} "$INSTDIR\portable.txt"
    MessageBox MB_ICONEXCLAMATION|MB_OK "Здесь находится портативная версия. Выберите другую папку."
    Abort
  ${EndIf}
FunctionEnd

Function un.onInit
  !insertmacro MULTIUSER_UNINIT
  ReadRegStr $0 SHCTX "${KEY}" "InstallLocation"
  ${If} $0 != "$INSTDIR"
    SetShellVarContext all
    ReadRegStr $0 HKLM "${KEY}" "InstallLocation"
    ${If} $0 != "$INSTDIR"
      Abort
    ${EndIf}
  ${EndIf}
FunctionEnd

Section
  SetOutPath "$INSTDIR"
  File /r "Oryva Native\*"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  Delete "$SMPROGRAMS\Oryva Native Preview.lnk"
  CreateShortcut "$SMPROGRAMS\Oryva Native.lnk" "$INSTDIR\oryva-native.exe"
  WriteRegStr SHCTX "${KEY}" "DisplayName" "Oryva Native"
  WriteRegStr SHCTX "${KEY}" "DisplayVersion" "2.0.0.${BUILD_NUMBER}"
  WriteRegStr SHCTX "${KEY}" "DisplayIcon" "$INSTDIR\oryva-native.exe"
  WriteRegStr SHCTX "${KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr SHCTX "${KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe" /$MultiUser.InstallMode'
SectionEnd

Section "Uninstall"
  Delete "$SMPROGRAMS\Oryva Native.lnk"
  Delete "$INSTDIR\oryva-native.exe"
  !include "remove-assets.nsh"
  Delete "$INSTDIR\Uninstall.exe"
  DeleteRegKey SHCTX "${KEY}"
  RMDir "$INSTDIR"
SectionEnd
