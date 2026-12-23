# Installs the companion from a staging folder holding the built app in
# `app\` (and optionally a `config.json`): copies the app, lets the bridge in
# through the firewall (local network only) and starts it now and at every
# logon, in the logged-on user's desktop session. Run by install.sh (over
# SSH) and install.ps1 (on the PC). It also removes firewall rules that
# block the app. Without admin rights the firewall is left to Windows' own
# prompt (and any block rules are only reported) and a Startup-folder
# shortcut replaces the logon task.
param([Parameter(Mandatory)][string]$Staging)
$ErrorActionPreference = "Stop"

$app = Join-Path $env:LOCALAPPDATA "MwbBridgeCompanion\app"
$configDir = Join-Path $env:APPDATA "MwbBridgeCompanion"
$name = "MWB Bridge Companion"
$exe = Join-Path $app "MwbBridgeCompanion.exe"

Get-Process MwbBridgeCompanion -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

New-Item -ItemType Directory -Force $app, $configDir | Out-Null
Copy-Item (Join-Path $Staging "app\*") $app -Recurse -Force
$config = Join-Path $Staging "config.json"
if (Test-Path $config) {
    Move-Item $config (Join-Path $configDir "config.json") -Force
}

# Windows adds rules that block the app when its "allow access" prompt is
# dismissed, and a block rule beats any allow rule, so those go first.
$blocking = @(Get-NetFirewallApplicationFilter -All -ErrorAction SilentlyContinue |
    Where-Object { $_.Program -and [Environment]::ExpandEnvironmentVariables($_.Program) -ieq $exe } |
    Get-NetFirewallRule -ErrorAction SilentlyContinue |
    Where-Object { $_.Direction -eq "Inbound" -and $_.Action -eq "Block" -and $_.Enabled -eq "True" })
if ($blocking.Count -gt 0) {
    $names = ($blocking | ForEach-Object { "'$($_.DisplayName)'" } | Sort-Object -Unique) -join ", "
    try {
        $blocking | Remove-NetFirewallRule
        "Removed $($blocking.Count) firewall rule(s) that blocked the companion ($names)."
    } catch {
        "The firewall blocks the companion with $($blocking.Count) inbound block rule(s) named $names, so the bridge can't reach it. Re-run this from an admin PowerShell to remove them, or delete them under Windows Defender Firewall > Advanced settings > Inbound Rules."
    }
}
try {
    if (-not (Get-NetFirewallRule -DisplayName $name -ErrorAction SilentlyContinue)) {
        New-NetFirewallRule -DisplayName $name -Direction Inbound -Protocol TCP -LocalPort 15102 `
            -RemoteAddress LocalSubnet -Action Allow -Profile Any | Out-Null
    }
} catch {
    "Couldn't add the firewall rule (needs admin): allow it when Windows asks, or re-run this from an admin PowerShell."
}

$since = Get-Date
$startup = Join-Path ([Environment]::GetFolderPath("Startup")) "$name.lnk"
try {
    $action = New-ScheduledTaskAction -Execute $exe
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
    $principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
    Register-ScheduledTask -TaskName $name -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null
    Remove-Item $startup -ErrorAction SilentlyContinue
    Start-ScheduledTask -TaskName $name
} catch {
    # Without admin: a Startup shortcut, and start it directly (this works
    # when setup itself runs in the user's desktop session).
    $shell = New-Object -ComObject WScript.Shell
    $link = $shell.CreateShortcut($startup)
    $link.TargetPath = $exe
    $link.Save()
    Start-Process $exe
}

Remove-Item $Staging -Recurse -Force
# Running isn't enough: a missing .NET runtime shows its own dialog from a
# process of the same name. The app's "Listening" log line means it's up.
$log = Join-Path $env:LOCALAPPDATA "MwbBridgeCompanion\companion.log"
for ($i = 0; $i -lt 20; $i++) {
    Start-Sleep -Milliseconds 500
    # The latest such line, if it's from this start and not an earlier run.
    $line = if (Test-Path $log) { Select-String -Path $log -Pattern "Listening on port" -SimpleMatch | Select-Object -Last 1 }
    $at = [datetime]::MinValue
    if ($line -and [datetime]::TryParseExact(($line.Line -split " Listening")[0], "yyyy-MM-dd HH:mm:ss.fff", [cultureinfo]::InvariantCulture, "None", [ref]$at) -and $at -ge $since) {
        $running = Get-Process MwbBridgeCompanion -ErrorAction SilentlyContinue
        "Companion running and listening (session $($running.SessionId))."
        exit 0
    }
}
Write-Error "The companion didn't start listening within 10s. If a .NET dialog is showing, its runtime is missing; otherwise see $log."
