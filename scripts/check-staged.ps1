#Requires -Version 7.0

<#
.SYNOPSIS
    Pre-commit policy check: blocks PEM private keys, disallowed build outputs, and oversized binary assets.
.DESCRIPTION
    Checks git-tracked files by default (use -All explicitly, or -Staged in .githooks/pre-commit).
    Blocked categories:
      - Private key / keystore extensions: .key .p12 .pfx .keystore .jks
      - PEM private key headers inside text files (e.g., PKCS#8 / RSA / EC / OpenSSH private keys)
      - Disallowed build output extensions: .exe .dll .pdb .lib .so .dylib .msi .msix .apk .aab .zip .7z .tar .gz .log
      - Disallowed build output directories: target/, rust/target/, dist/, rust/dist/, vendor/
      - Oversized binary assets: binary files larger than 512 KiB
        (existing branding assets in `$allowedOversizedAssets` are exempt)
.PARAMETER All
    Check all git-tracked files.
.PARAMETER Staged
    Check only staged (Added/Copied/Modified/Renamed) files.
.PARAMETER Quiet
    Suppress non-violation informational output.
#>
param(
    [switch]$All,
    [switch]$Staged,
    [switch]$Quiet
)

$ErrorActionPreference = 'Stop'

$maxBinaryBytes = 512 * 1024
# Tracked branding assets that legitimately exceed the binary size cap.
$allowedOversizedAssets = @('rust/app/assets/icon.png')
$secretExt = @('key', 'p12', 'pfx', 'keystore', 'jks')
$buildExt = @('exe', 'dll', 'pdb', 'lib', 'so', 'dylib', 'msi', 'msix', 'apk', 'aab', 'zip', '7z', 'tar', 'gz', 'log')
$binaryAssetExt = @('png', 'jpg', 'jpeg', 'bmp', 'gif', 'webp', 'ico', 'wasm', 'bin', 'dat', 'db', 'sqlite', 'pdf', 'ttf', 'otf', 'woff', 'woff2')
$disallowedPrefixes = @('target/', 'rust/target/', 'dist/', 'rust/dist/', 'vendor/')

# Matches PEM private key headers (PKCS#8, RSA, EC, DSA, OPENSSH, PGP, encrypted, etc.).
$pemPrivateKeyRegex = '-----BEGIN\s+(?:[A-Z0-9]+\s+)*PRIVATE KEY(?:\s+BLOCK)?-----'

$repoRoot = (& git rev-parse --show-toplevel).Trim()
Push-Location -LiteralPath $repoRoot
try {
    if ($Staged) {
        $files = @(& git -c core.quotepath=false diff --cached --name-only --diff-filter=ACMR 2>$null)
    }
    else {
        $files = @(& git -c core.quotepath=false ls-files 2>$null)
    }
}
finally {
    Pop-Location
}

$violations = 0

if (-not $Quiet) {
    Write-Output "Checking $(@($files).Count) file(s) in $repoRoot"
}

foreach ($rel in $files) {
    $rel = $rel.Trim()
    if (-not $rel) { continue }
    $full = Join-Path $repoRoot $rel
    if (-not (Test-Path -LiteralPath $full -PathType Leaf)) { continue }

    $relFwd = $rel -replace '\\', '/'
    $ext = [System.IO.Path]::GetExtension($relFwd).TrimStart('.').ToLowerInvariant()
    $item = Get-Item -LiteralPath $full

    # 1. Disallowed build output paths
    $matchedPrefix = $null
    foreach ($prefix in $disallowedPrefixes) {
        if ($relFwd.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
            $matchedPrefix = $prefix
            break
        }
    }
    if ($matchedPrefix) {
        Write-Output "POLICY: ${rel}: disallowed build/vendor output directory ('$matchedPrefix')"
        $violations++
        continue
    }

    # 2. Disallowed private key / keystore extensions
    if ($ext -in $secretExt) {
        Write-Output "POLICY: ${rel}: disallowed private key / keystore file (.$ext)"
        $violations++
        continue
    }

    # 3. Disallowed build output / archive / log extensions
    if ($ext -in $buildExt) {
        Write-Output "POLICY: ${rel}: disallowed build output or log file (.$ext)"
        $violations++
        continue
    }

    # Detect binary content (NUL byte in first 4 KiB) or known binary asset extension
    $bytes = [System.IO.File]::ReadAllBytes($full)
    $hasNull = $false
    $scanLen = [math]::Min($bytes.Count, 4096)
    for ($i = 0; $i -lt $scanLen; $i++) {
        if ($bytes[$i] -eq 0) { $hasNull = $true; break }
    }
    $isBinary = $hasNull -or ($ext -in $binaryAssetExt)

    # 4. Oversized binary assets (> 512 KiB), except allowlisted branding assets
    $isAllowedOversized = $relFwd -in $allowedOversizedAssets
    if ($isBinary -and $item.Length -gt $maxBinaryBytes -and -not $isAllowedOversized) {
        $sizeKiB = [math]::Round($item.Length / 1024, 1)
        Write-Output "POLICY: ${rel}: oversized binary asset ($sizeKiB KiB exceeds 512 KiB limit)"
        $violations++
        continue
    }

    # 5. PEM private key header scan on text files
    if (-not $hasNull) {
        $text = [System.Text.Encoding]::UTF8.GetString($bytes)
        if ($text -match $pemPrivateKeyRegex) {
            Write-Output "POLICY: ${rel}: contains a PEM private key header; remove credentials before committing"
            $violations++
        }
    }
}

if ($violations -gt 0) {
    Write-Output "Policy check failed: $violations violation(s) found."
    exit 1
}
if (-not $Quiet) {
    Write-Output "Policy check passed: 0 violations."
}
exit 0
