; Installs for the current user only, so Windows asks for no permission.
; Built by tools/package.sh, which passes SOURCE (the folder with the files),
; VERSION and OUTPUT.
Unicode true
!include "MUI2.nsh"
!include "LogicLib.nsh"

Name "Minzal"
OutFile "${OUTPUT}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\Minzal"
InstallDirRegKey HKCU "Software\Minzal" "Folder"
SetCompressor /SOLID lzma
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Minzal"
VIAddVersionKey "FileDescription" "Minzal Download Manager setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" ""

!define MUI_ICON "..\crates\minzal-app\windows\minzal.ico"
!define MUI_UNICON "..\crates\minzal-app\windows\minzal.ico"
!define MUI_HEADERIMAGE
!define MUI_HEADERIMAGE_BITMAP "header.bmp"
!define MUI_HEADERIMAGE_UNBITMAP "header.bmp"
!define MUI_WELCOMEFINISHPAGE_BITMAP "side.bmp"
!define MUI_FINISHPAGE_RUN "$INSTDIR\minzal.exe"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Arabic"

!define UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\Minzal"

; Up to version 0.5 the app was called Haul. It stays in its folder, because the
; browser keeps loading the extension from there.
!define OLD_UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\Haul"
Function .onInit
  ReadRegStr $0 HKCU "Software\Minzal" "Folder"
  ReadRegStr $1 HKCU "Software\Haul" "Folder"
  ${If} $0 == ""
  ${AndIf} $1 != ""
  ${AndIf} $INSTDIR == "$LOCALAPPDATA\Programs\Minzal"
    StrCpy $INSTDIR $1
  ${EndIf}
FunctionEnd

!macro LeaveHaul
  ${If} ${FileExists} "$INSTDIR\haul-cli.exe"
    nsExec::Exec '"$INSTDIR\haul-cli.exe" quit'
    Pop $0
    Sleep 1500
    Delete "$INSTDIR\haul.exe"
    Delete "$INSTDIR\haul-host.exe"
    Delete "$INSTDIR\haul-cli.exe"
    Delete "$SMPROGRAMS\Haul.lnk"
    DeleteRegKey HKCU "${OLD_UNINSTALL}"
    DeleteRegKey HKCU "Software\Haul"
  ${EndIf}
!macroend

; Downloads that are running are saved, and go on when Minzal starts again.
!macro CloseMinzal
  ${If} ${FileExists} "$INSTDIR\minzal-cli.exe"
    nsExec::Exec '"$INSTDIR\minzal-cli.exe" quit'
    Pop $0
    Sleep 1500
  ${EndIf}
!macroend

Section
  !insertmacro CloseMinzal
  !insertmacro LeaveHaul
  SetOutPath "$INSTDIR"
  File /r "${SOURCE}\*"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\Minzal.lnk" "$INSTDIR\minzal.exe"
  WriteRegStr HKCU "Software\Minzal" "Folder" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayName" "Minzal"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayIcon" "$INSTDIR\minzal.exe"
  WriteRegStr HKCU "${UNINSTALL}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegDWORD HKCU "${UNINSTALL}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL}" "NoRepair" 1
SectionEnd

; The browsers know the link under its old name too, for the older extension.
!macro Unlink BROWSER
  DeleteRegKey HKCU "${BROWSER}\NativeMessagingHosts\app.minzal.link"
  DeleteRegKey HKCU "${BROWSER}\NativeMessagingHosts\app.haul.link"
!macroend

; Leaves the list of downloads and the settings, in %LOCALAPPDATA%\Minzal.
Section "Uninstall"
  !insertmacro CloseMinzal
  Delete "$INSTDIR\minzal.exe"
  Delete "$INSTDIR\minzal-host.exe"
  Delete "$INSTDIR\minzal-cli.exe"
  Delete "$INSTDIR\README.md"
  Delete "$INSTDIR\uninstall.exe"
  RMDir /r "$INSTDIR\extension"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Minzal.lnk"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Minzal"
  !insertmacro Unlink "Software\Google\Chrome"
  !insertmacro Unlink "Software\Microsoft\Edge"
  !insertmacro Unlink "Software\Chromium"
  !insertmacro Unlink "Software\BraveSoftware\Brave-Browser"
  !insertmacro Unlink "Software\Mozilla"
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\Minzal.DownloadManager"
  DeleteRegKey HKCU "Software\Classes\Minzal.Magnet"
  DeleteRegKey HKCU "Software\Classes\Minzal.Torrent"
  DeleteRegKey HKCU "Software\Classes\Haul.Magnet"
  DeleteRegKey HKCU "Software\Classes\Haul.Torrent"
  DeleteRegValue HKCU "Software\Classes\.torrent\OpenWithProgids" "Minzal.Torrent"
  DeleteRegValue HKCU "Software\RegisteredApplications" "Minzal"
  DeleteRegKey HKCU "Software\Minzal"
  DeleteRegKey HKCU "${UNINSTALL}"
SectionEnd
