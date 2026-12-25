param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [string]$TaskName = 'PyClipboardHistory'
)

$ErrorActionPreference = 'Stop'

$exePath = (Resolve-Path -LiteralPath $Exe).Path
$workDir = Split-Path -Parent $exePath

# Remove the legacy manually-created autostart task for this app so the
# installer-registered task is the only one launching it at sign-in.
# The legacy task name is built from code points to keep this script pure ASCII.
$legacyName = "13-$([char]0x526A)$([char]0x8D34)$([char]0x677F)"
$legacy = Get-ScheduledTask -TaskName $legacyName -ErrorAction SilentlyContinue
if ($null -ne $legacy) {
    $legacyAction = $legacy.Actions | Where-Object { $_.Execute } | Select-Object -First 1
    if ($null -ne $legacyAction) {
        $legacyLeaf = [IO.Path]::GetFileName($legacyAction.Execute.Trim('"'))
        if ($legacyLeaf -ieq 'PyClipboardHistory.exe' -or $legacyLeaf -ieq 'pyclip-app.exe') {
            Unregister-ScheduledTask -TaskName $legacyName -Confirm:$false
        }
    }
}

$action = New-ScheduledTaskAction -Execute $exePath -WorkingDirectory $workDir
$trigger = New-ScheduledTaskTrigger -AtLogOn
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -MultipleInstances IgnoreNew
Register-ScheduledTask -TaskName $TaskName -Description 'Start PyClipboardHistory when signing in' -Action $action -Trigger $trigger -Settings $settings -RunLevel Highest -Force | Out-Null