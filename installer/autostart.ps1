param(
    [string]$Exe,
    [string]$ValueName = 'PyClipboardHistory',
    [switch]$Remove
)

$ErrorActionPreference = 'Stop'

$runKeyPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

if ($Remove) {
    if (Test-Path -LiteralPath $runKeyPath) {
        Remove-ItemProperty -LiteralPath $runKeyPath -Name $ValueName -ErrorAction SilentlyContinue
    }
    return
}

if ([string]::IsNullOrWhiteSpace($Exe)) {
    throw 'Parameter -Exe is required unless -Remove is specified.'
}

$exePath = (Resolve-Path -LiteralPath $Exe).Path
if (-not (Test-Path -LiteralPath $runKeyPath)) {
    New-Item -Path $runKeyPath -Force | Out-Null
}
Set-ItemProperty -LiteralPath $runKeyPath -Name $ValueName -Value "`"$exePath`"" -Type String