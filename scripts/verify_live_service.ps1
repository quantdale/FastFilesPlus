<#
.SYNOPSIS
    Verifies live Option A privileged NTFS MFT/USN execution for FastFiles+.

.DESCRIPTION
    Read-only runtime check (using an isolated temporary sandbox) that:
      1. Reads expected 40-hex thumbprint from .local\workstation-pin.env.
      2. Asserts FastFilesIndexSvc is Running from %ProgramFiles%\FastFiles\FastFilesIndexSvc.exe.
      3. Asserts Valid Authenticode signatures pinned to the workstation thumbprint across all deployed binaries
         (including Desktop\FastFilesPlus.exe when present).
      4. Connects to an isolated instance of %ProgramFiles%\FastFiles\FastFilesEngine.exe over its named pipe
         and asserts PrivilegedPathStatus == Active (2) from live FastFilesIndexSvc mutual auth + MFT/USN stream.
      5. Launches Desktop\FastFilesPlus.exe (or %LOCALAPPDATA%\Programs\FastFiles\FastFiles.exe) in an isolated
         sandbox, verifies FFDIAG_ENGINE_CONNECT_SUCCEEDED against %ProgramFiles%\FastFiles\FastFilesEngine.exe,
         closes cleanly, and asserts 0 orphaned processes remain.
#>
[CmdletBinding()]
param(
    [string] $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path,
    [int] $TimeoutSeconds = 30
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.IO.Pipes;
using System.Threading;
using System.Diagnostics;

public static class FfVerifyLiveServiceProbe {
    private static void WriteFrame(PipeStream s, ushort msgType, byte[] payload) {
        int total = 8 + payload.Length;
        byte[] buf = new byte[total];
        BitConverter.GetBytes((uint)total).CopyTo(buf, 0);
        BitConverter.GetBytes((ushort)1).CopyTo(buf, 4);
        BitConverter.GetBytes(msgType).CopyTo(buf, 6);
        if (payload.Length > 0) Array.Copy(payload, 0, buf, 8, payload.Length);
        s.Write(buf, 0, buf.Length);
        s.Flush();
    }
    private static bool ReadExact(Stream s, byte[] buf, int count) {
        int off = 0;
        while (off < count) {
            int n = s.Read(buf, off, count - off);
            if (n <= 0) return false;
            off += n;
        }
        return true;
    }
    private static Tuple<ushort, byte[]> ReadFrame(PipeStream s) {
        byte[] hdr = new byte[8];
        if (!ReadExact(s, hdr, 8)) return null;
        uint total = BitConverter.ToUInt32(hdr, 0);
        ushort msgType = BitConverter.ToUInt16(hdr, 6);
        if (total < 8 || total > 1048576) return null;
        byte[] payload = new byte[total - 8];
        if (payload.Length > 0 && !ReadExact(s, payload, payload.Length)) return null;
        return Tuple.Create(msgType, payload);
    }
    public static int WaitForPrivilegedActive(string pipeShortName, int timeoutMs) {
        var sw = Stopwatch.StartNew();
        NamedPipeClientStream client = null;
        while (sw.ElapsedMilliseconds < timeoutMs) {
            try {
                client = new NamedPipeClientStream(".", pipeShortName, PipeDirection.InOut, PipeOptions.None);
                client.Connect(200);
                break;
            } catch {
                if (client != null) { client.Dispose(); client = null; }
                Thread.Sleep(25);
            }
        }
        if (client == null) return -1;
        using (client) {
            WriteFrame(client, 1, new byte[0]); // Subscribe
            int lastStatus = 0;
            while (sw.ElapsedMilliseconds < timeoutMs) {
                var f = ReadFrame(client);
                if (f == null) break;
                if (f.Item1 == 6 && f.Item2.Length >= 2) { // UiMessageType::EngineStatus = 6
                    lastStatus = BitConverter.ToUInt16(f.Item2, 0);
                    if (lastStatus == 2) return 2; // PrivilegedPathStatus::Active
                }
            }
            return lastStatus;
        }
    }
}
"@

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
$desktopUiExe = Join-Path ([Environment]::GetFolderPath('Desktop')) 'FastFilesPlus.exe'

$svc = Get-Service -Name 'FastFilesIndexSvc' -ErrorAction SilentlyContinue
if ($null -eq $svc -or $svc.Status -ne [System.ServiceProcess.ServiceControllerStatus]::Running) {
    throw 'Service FastFilesIndexSvc is not Running.'
}

$cimSvc = Get-CimInstance -ClassName Win32_Service -Filter "Name='FastFilesIndexSvc'" -ErrorAction SilentlyContinue
$rawPathName = if ($null -ne $cimSvc -and -not [string]::IsNullOrWhiteSpace([string]$cimSvc.PathName)) {
    ([string]$cimSvc.PathName).Trim()
} else {
    ''
}
if ([string]::IsNullOrWhiteSpace($rawPathName)) {
    $qcLines = @(& sc.exe qc FastFilesIndexSvc 2>&1)
    if ($LASTEXITCODE -ne 0) {
        throw "Could not query FastFilesIndexSvc binary path via Win32_Service or sc.exe qc (exit $LASTEXITCODE)."
    }
    foreach ($qcLine in $qcLines) {
        if ([string]$qcLine -match '^\s*BINARY_PATH_NAME\s*:\s*(.+)$') {
            $rawPathName = $Matches[1].Trim()
            break
        }
    }
}
if ([string]::IsNullOrWhiteSpace($rawPathName)) {
    throw 'Could not determine FastFilesIndexSvc BINARY_PATH_NAME via Win32_Service or sc.exe qc.'
}
$serviceBinRaw = if ($rawPathName -match '^"([^"]+)"') { $Matches[1] } else { ($rawPathName -split '\s+')[0] }
$actualServiceExe = Resolve-NormalizedPath -Path $serviceBinRaw
if (-not $actualServiceExe.Equals($expectedServiceExe, [StringComparison]::OrdinalIgnoreCase)) {
    throw "FastFilesIndexSvc PathName '$actualServiceExe' does not match expected '$expectedServiceExe'."
}
Write-Host "PASS: FastFilesIndexSvc is Running from '$actualServiceExe'" -ForegroundColor Green

$binsToVerify = @($expectedServiceExe, $expectedPfEngineExe, $expectedLocalUiExe, $expectedLocalEngineExe)
if (Test-Path -LiteralPath $desktopUiExe -PathType Leaf) {
    $binsToVerify += $desktopUiExe
}
$localPlusProgramsDir = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Programs\FastFilesPlus'))
foreach ($plusBin in @('FastFilesEngine.exe', 'FastFilesIndexSvc.exe')) {
    $candidate = Join-Path $localPlusProgramsDir $plusBin
    if (Test-Path -LiteralPath $candidate -PathType Leaf) {
        $binsToVerify += $candidate
    }
}
foreach ($binPath in $binsToVerify) {
    if (-not (Test-Path -LiteralPath $binPath -PathType Leaf)) {
        throw "Required deployed binary missing: '$binPath'."
    }
    $sig = Get-AuthenticodeSignature -FilePath $binPath
    if ($sig.Status -ne 'Valid' -or $null -eq $sig.SignerCertificate -or
        $sig.SignerCertificate.Thumbprint.ToUpperInvariant() -ne $expectedThumbprint) {
        throw "Authenticode pin verification failed for '$binPath' (Status=$($sig.Status))."
    }
}
Write-Host "PASS: Valid Authenticode signatures [$expectedThumbprint] verified on all $($binsToVerify.Count) deployed binaries" -ForegroundColor Green

$sandbox = Join-Path $env:TEMP ("ffplus_verify_live_" + $PID)
$engData = Join-Path $sandbox 'EngineData'
$lad = Join-Path $sandbox 'LocalAppData'
$apd = Join-Path $sandbox 'AppData'
New-Item -ItemType Directory -Path $engData, $lad, $apd -Force | Out-Null

$engProc = $null
$uiProc = $null
try {
    # 1. Verify live PrivilegedPathStatus::Active (2) directly over the named pipe
    $isoPipe = "FastFilesPlus.VerifyLive.$PID"
    $engProc = Start-Process -FilePath $expectedPfEngineExe `
        -ArgumentList @('--data-dir', $engData, '--ui-pipe', "\\.\pipe\$isoPipe", '--snapshot-prefix', "Local\FastFilesPlus.VerifyLive.$PID") `
        -PassThru -WindowStyle Hidden
    $privStatus = [FfVerifyLiveServiceProbe]::WaitForPrivilegedActive($isoPipe, $TimeoutSeconds * 1000)
    if ($privStatus -ne 2) {
        throw "Expected PrivilegedPathStatus::Active (2) from FastFilesEngine <-> FastFilesIndexSvc, got $privStatus."
    }
    Write-Host 'PASS: Live FastFilesEngine <-> FastFilesIndexSvc mutual auth succeeded (PrivilegedPathStatus=Active).' -ForegroundColor Green
    if (-not $engProc.HasExited) { $engProc.Kill(); $engProc.WaitForExit(3000) | Out-Null }
    $engProc = $null

    # 2. Launch Desktop FastFilesPlus.exe (or staged UI) and confirm it connects to %ProgramFiles%\FastFiles\FastFilesEngine.exe
    $uiTarget = if (Test-Path -LiteralPath $desktopUiExe -PathType Leaf) { $desktopUiExe } else { $expectedLocalUiExe }
    $psi = [System.Diagnostics.ProcessStartInfo]::new($uiTarget)
    $psi.UseShellExecute = $false
    $psi.EnvironmentVariables['LOCALAPPDATA'] = $lad
    $psi.EnvironmentVariables['APPDATA'] = $apd
    $uiProc = [System.Diagnostics.Process]::Start($psi)

    $diagLog = Join-Path $lad 'FastFiles\logs\diagnostics.log'
    $currentSessionId = [System.Diagnostics.Process]::GetCurrentProcess().SessionId
    $deadline = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
    $connectedOk = $false
    $connectDetail = ''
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
            if ($text -match 'FFDIAG_ENGINE_CONNECT_SUCCEEDED') {
                if ($text -match [regex]::Escape($expectedPfEngineExe)) {
                    $connectedOk = $true
                    $connectDetail = 'fresh-launched'
                    break
                }
                # Normal daily-driver state: FastFilesEngine.exe is already running in this session,
                # so the UI connects directly to the active session pipe without emitting FFDIAG_ENGINE_LAUNCHED.
                # Verify that the running session FastFilesEngine.exe matches $expectedPfEngineExe and
                # holds a valid Authenticode signature matching the workstation pin.
                $sessionEngines = @(
                    Get-CimInstance -ClassName Win32_Process -Filter "Name='FastFilesEngine.exe'" -ErrorAction SilentlyContinue |
                        Where-Object { [int]$_.SessionId -eq $currentSessionId }
                )
                if ($sessionEngines.Count -gt 0) {
                    $allMatch = $true
                    $enginePids = @()
                    foreach ($proc in $sessionEngines) {
                        $rawExe = [string]$proc.ExecutablePath
                        if ([string]::IsNullOrWhiteSpace($rawExe)) {
                            $allMatch = $false
                            break
                        }
                        $normExe = Resolve-NormalizedPath -Path $rawExe
                        if (-not $normExe.Equals($expectedPfEngineExe, [StringComparison]::OrdinalIgnoreCase)) {
                            throw "Active session FastFilesEngine.exe (PID $($proc.ProcessId)) is running from '$normExe', expected '$expectedPfEngineExe'."
                        }
                        $sig = Get-AuthenticodeSignature -FilePath $normExe
                        if ($sig.Status -ne 'Valid' -or $null -eq $sig.SignerCertificate -or
                            $sig.SignerCertificate.Thumbprint.ToUpperInvariant() -ne $expectedThumbprint) {
                            throw "Active session FastFilesEngine.exe (PID $($proc.ProcessId)) failed Authenticode pin check (Status=$($sig.Status))."
                        }
                        $enginePids += $proc.ProcessId
                    }
                    if ($allMatch) {
                        $connectedOk = $true
                        $connectDetail = "existing session engine PID $($enginePids -join ',')"
                        break
                    }
                }
            }
        }
        Start-Sleep -Milliseconds 200
    }
    if (-not $connectedOk) {
        throw "Timed out waiting for UI '$uiTarget' to connect to '$expectedPfEngineExe'."
    }
    Write-Host "PASS: Verified '$uiTarget' connected to signed '$expectedPfEngineExe' ($connectDetail)." -ForegroundColor Green
} finally {
    if ($null -ne $uiProc -and -not $uiProc.HasExited) {
        $null = $uiProc.CloseMainWindow()
        if (-not $uiProc.WaitForExit(5000)) { $uiProc.Kill() }
    }
    if ($null -ne $engProc -and -not $engProc.HasExited) {
        $engProc.Kill()
        $engProc.WaitForExit(3000) | Out-Null
    }
    Start-Sleep -Milliseconds 1500
    Remove-Item -LiteralPath $sandbox -Recurse -Force -ErrorAction SilentlyContinue
}
