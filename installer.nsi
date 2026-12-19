; ==========================================
; NSIS Script for resting-chair (with PATH support)
; ==========================================

!define APP_NAME "kaja-ci"
!define EXE_NAME "kaja-ci.exe"
!define VERSION "1.0.0"

Name "${APP_NAME}"
OutFile "Setup_${APP_NAME}_${VERSION}.exe"
InstallDir "$PROGRAMFILES64\${APP_NAME}"
RequestExecutionLevel admin

; Include Windows Messages and String Functions headers
!include "WinMessages.nsh"
!include "StrFunc.nsh"

; Declare the StrRep functions provided by NSIS
${StrRep}
${UnStrRep}

; Modern UI / Standard Pages
Page directory
Page instfiles

UninstPage uninstConfirm
UninstPage instfiles

; ------------------------------------------
; Installation Section
; ------------------------------------------
Section "Install"
    SetOutPath "$INSTDIR"

    ; Pull the built release exe from your target directory
    File "C:\Users\johan\kaja-ci\src-tauri\target\release\${EXE_NAME}"

    ; Create the uninstaller
    WriteUninstaller "$INSTDIR\uninstall.exe"

    ; Create Shortcuts
    CreateShortcut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${EXE_NAME}"
    CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${EXE_NAME}"

    ; Register for Windows "Add or Remove Programs"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayName" "${APP_NAME}"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "UninstallString" "$INSTDIR\uninstall.exe"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "DisplayVersion" "${VERSION}"
    WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}" "Publisher" "Johan Mattsson"
SectionEnd

; ------------------------------------------
; Uninstallation Section
; ------------------------------------------
Section "Uninstall"
    ; Remove files
    Delete "$INSTDIR\${EXE_NAME}"
    Delete "$INSTDIR\uninstall.exe"

    ; Remove shortcuts
    Delete "$SMPROGRAMS\${APP_NAME}.lnk"
    Delete "$DESKTOP\${APP_NAME}.lnk"

    ; Remove registry keys
    DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"

    ; ------------------------------------------
    ; Remove from System PATH Variable safely
    ; ------------------------------------------
    ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Control\Session Manager\Environment" "PATH"

    ; Use the official built-in Uninstaller StrRep macro to clean up the path entry
    ${UnStrRep} $0 "$0" ";$INSTDIR" ""

    WriteRegStr HKLM "SYSTEM\CurrentControlSet\Control\Session Manager\Environment" "PATH" "$0"

    ; Broadcast change to Windows
    SendMessage ${HWND_BROADCAST} ${WM_SETTINGCHANGE} 0 "STR:Environment" /TIMEOUT=5000

    ; Remove installation directory
    RMDir "$INSTDIR"
SectionEnd
