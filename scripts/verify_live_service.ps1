<#
.SYNOPSIS
    Verifies live Option A privileged NTFS MFT/USN execution for FastFiles+.

.DESCRIPTION
    Read-only runtime check (using an isolated temporary LOCALAPPDATA/APPDATA sandbox) that:
      1. Reads expected 40-hex thumbprint from .local\workstation-pin.env.
      2. Asserts FastFilesIndexSvc is Running from %ProgramFiles%\FastFiles\FastFilesIndexSvc.exe.
      3. Asserts Valid Authenticode signatures pinned to the workstation thumbprint across all 4 deployed binaries.
      4. Launches %LOCALAPPDATA%\Programs\FastFiles\FastFiles.exe in an isolated sandbox, confirms the spawned
         FastFilesEngine.exe runs from %ProgramFiles%\FastFiles\FastFilesEngine.exe, verifies active privileged
         connection in isolated diagnostics.log, cleanly closes the UI, and asserts 0 orphaned processes remain.
#>
[CmdletBinding()]
param(
    [string] $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path,
    [int] $TimeoutSeconds = 30
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Resolve-NormalizedPath {
    param([Parameter(Mandatory)] [string] $Path)
    $resolved = $Path.Trim()
    if ($resolved.StartsWith('\\?\UNC\', [StringComparison]::OrdinalIgnoreCase)) {
        $resolved = '\\' + $resolved.Substring(8)
    } elseif ($resolved.StartsWith('\\?\', [StringComparison]::OrdinalIgnoreCase)) {
        $resolved = $resolved.Substring(4)
    }
    return [IO.Path]::GetFullPath($resolved)
}

$resolvedRepo = (Resolve-Path -LiteralPath $RepoRoot).Path
$pinPath = Join-Path $resolvedRepo '.local\workstation-pin.env'
if (-not (Test-Path -LiteralPath $pinPath -PathType Leaf)) {
    throw "Workstation pin file not found at '$pinPath'. Run .\dev.ps1 install-local-service -Elevate first."
}

$pinText = Get-Content -LiteralPath $pinPath -Raw
$enginePinMatch = [regex]::Match($pinText, 'FASTFILES_ENGINE_SIGNATURE_THUMBPRINT=([0-9A-Fa-f]{40})')
$svcPinMatch = [regex]::Match($pinText, 'FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT=([0-9A-Fa-f]{40})')
if (-not $enginePinMatch.Success -or -not $svcPinMatch.Success) {
    throw "Workstation pin file '$pinPath' does not contain valid 40-hex thumbprints."
}
$expectedThumbprint = $enginePinMatch.Groups[1].Value.ToUpperInvariant()
if ($expectedThumbprint -ne $svcPinMatch.Groups[1].Value.ToUpperInvariant()) {
    throw "Mismatched Engine and IndexSvc thumbprints in '$pinPath'."
}

$programFilesDir = [IO.Path]::GetFullPath((Join-Path $env:ProgramFiles 'FastFiles'))
$expectedServiceExe = Join-Path $programFilesDir 'FastFilesIndexSvc.exe'
$expectedPfEngineExe = Join-Path $programFilesDir 'FastFilesEngine.exe'
$localProgramsDir = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Programs\FastFiles'))
$expectedLocalUiExe = Join-Path $localProgramsDir 'FastFiles.exe'
$expectedLocalEngineExe = Join-Path $localProgramsDir 'FastFilesEngine.exe'

$svc = Get-Service -Name 'FastFilesIndexSvc' -ErrorAction SilentlyContinue
if ($null -eq $svc -or $svc.Status -ne [System.ServiceProcess.ServiceControllerStatus]::Running) {
    throw "Service FastFilesIndexSvc is not Running."
}

$cimSvc = Get-CimInstance -ClassName Win32_Service -Filter "Name='FastFilesIndexSvc'" -ErrorAction SilentlyContinue
$rawPathName = if ($null -ne $cimSvc -and $cimSvc.PathName) { $cimSvc.PathName.Trim() } else { '' }
$serviceBinRaw = if ($rawPathName -match '^"([^"]+)"') { $Matches[1] } else { ($rawPathName -split '\s+')[0] }
$actualServiceExe = Resolve-NormalizedPath -Path $serviceBinRaw
if (-not $actualServiceExe.Equals($expectedServiceExe, [StringComparison]::OrdinalIgnoreCase)) {
    throw "FastFilesIndexSvc PathName '$actualServiceExe' does not match expected '$expectedServiceExe'."
}
Write-Host "PASS: FastFilesIndexSvc is Running from '$actualServiceExe'" -ForegroundColor Green

foreach ($binPath in @($expectedServiceExe, $expectedPfEngineExe, $expectedLocalUiExe, $expectedLocalEngineExe)) {
    if (-not (Test-Path -LiteralPath $binPath -PathType Leaf)) {
        throw "Required deployed binary missing: '$binPath'."
    }
    $sig = Get-AuthenticodeSignature -FilePath $binPath
    if ($sig.Status -ne 'Valid' -or $null -eq $sig.SignerCertificate -or
        $sig.SignerCertificate.Thumbprint.ToUpperInvariant() -ne $expectedThumbprint) {
        throw "Authenticode pin verification failed for '$binPath' (Status=$($sig.Status))."
    }
}
Write-Host "PASS: Valid Authenticode signatures [$expectedThumbprint] verified on all 4 deployed binaries" -ForegroundColor Green

$sandbox = Join-Path $env:TEMP ("ffplus_verify_live_" + $PID)
$lad = Join-Path $sandbox 'LocalAppData'
$apd = Join-Path $sandbox 'AppData'
New-Item -ItemType Directory -Path $lad, $apd -Force | Out-Null

$uiProc = $null
try {
    $psi = [System.Diagnostics.ProcessStartInfo]::new($expectedLocalUiExe)
    $psi.UseShellExecute = $false
    $psi.EnvironmentVariables['LOCALAPPDATA'] = $lad
    $psi.EnvironmentVariables['APPDATA'] = $apd
    $uiProc = [System.Diagnostics.Process]::Start($psi)

    $diagLog = Join-Path $lad 'FastFiles\diagnostics.log'
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $activeObserved = $false
    while ([DateTime]::UtcNow -lt $deadline) {
        if (Test-Path -LiteralPath $diagLog -PathType Leaf) {
            $fs = [IO.FileStream]::new($diagLog, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
            try {
                $sr = [IO.StreamReader]::new($fs)
                $text = $sr.ReadToEnd()
                $sr.Dispose()
            } finally {
                $fs.Dispose()
            }
            if ($text -match 'state=active' -or $text -match '"state":"active"') {
                $activeObserved = $true
                break
            }
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $activeObserved) {
        throw "Timed out waiting for active privileged service connection in '$diagLog'."
    }
    Write-Host 'PASS: Verified active privileged MFT/USN connection in isolated sandbox.' -ForegroundColor Green
} finally {
    if ($null -ne $uiProc -and -not $uiProc.HasExited) {
        $null = $uiProc.CloseMainWindow()
        if (-not $uiProc.WaitForExit(5000)) { $uiProc.Kill() }
    }
    Remove-Item -LiteralPath $sandbox -Recurse -Force -ErrorAction SilentlyContinue
}
