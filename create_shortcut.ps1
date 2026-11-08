$WshShell = New-Object -ComObject WScript.Shell
$Desktop = [System.Environment]::GetFolderPath("Desktop")
$ShortcutPath = Join-Path $Desktop "WSL Ubuntu Manager.lnk"
$Shortcut = $WshShell.CreateShortcut($ShortcutPath)
$LocalAppData = [System.Environment]::GetFolderPath("LocalApplicationData")
$TargetExe = Join-Path $LocalAppData "Programs\WSLUbuntuManager\WSL Ubuntu Manager.exe"
$Shortcut.TargetPath = $TargetExe
$Shortcut.WorkingDirectory = (Split-Path $TargetExe)
$AppData = [System.Environment]::GetFolderPath("ApplicationData")
$Icon = Join-Path $AppData "WSLUbuntuManager\app.ico"
if (Test-Path $Icon) {
    $Shortcut.IconLocation = $Icon
}
$Shortcut.Save()
Write-Output "Shortcut created at $ShortcutPath"

