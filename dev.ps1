<#
.SYNOPSIS
    FastFiles+ developer, verification, Option A local privileged service, and Desktop deployment entry point.

.DESCRIPTION
    Supports normal zero-elevation daily-driver workflows (check, test, bench, build, deploy-desktop)
    plus the optional Option A workstation privileged MFT/USN service lifecycle
    (install-local-service -Elevate, verify-live-service, uninstall-local-service -Elevate).
#>
[CmdletBinding()]
param(
    [Parameter(Position = 0)]
    [ValidateSet(
        'help', 'check', 'fmt', 'clippy', 'test', 'bench', 'build',
        'deploy-desktop',
        'install-local-service', 'uninstall-local-service', 'verify-live-service'
    )]
    [string] $Command = 'check',

    [ValidateSet('debug', 'release', 'release-test', 'local-release')]
    [string] $Profile = 'debug',

    [switch] $Fix,
    [switch] $Elevate,
    [switch] $ForceRegenerateCert,
    [switch] $SkipBuild,
    [string] $CallerUser = '',
    [string] $Destination = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = [IO.Path]::GetFullPath($PSScriptRoot)

function Invoke-Step {
    param(
        [Parameter(Mandatory)] [string] $Title,
        [Parameter(Mandatory)] [scriptblock] $Action
    )
    Write-Host "==> $Title" -ForegroundColor Cyan
    # Only a program sets this. Without one it is missing, or left over from an earlier command.
    $global:LASTEXITCODE = 0
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "Step failed ($Title) with exit code $LASTEXITCODE"
    }
}

function Test-IsElevatedAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Test-UiStoreIsolation {
    foreach ($crate in @('ff-ui-core', 'ff-ui-win32', 'ff-ui')) {
        $tree = & cargo tree -p $crate -e normal --prefix none
        if ($LASTEXITCODE -ne 0) {
            throw "cargo tree failed for $crate"
        }
        if ($tree | Select-String -Pattern '(^|\s)ff-indexstore(\s|$)' -Quiet) {
            throw "Architectural violation: $crate must NEVER depend on ff-indexstore"
        }
    }
    Write-Host '    UI/store isolation verified (ff-ui-core, ff-ui-win32, ff-ui never depend on ff-indexstore).' -ForegroundColor Green
}

function Test-ForbidUnsafeMarkers {
    $required = @(
        'crates\ff-ntfs-parser\src\lib.rs',
        'crates\ff-ui-core\src\lib.rs'
    )
    foreach ($relPath in $required) {
        $full = Join-Path $repoRoot $relPath
        $content = Get-Content -Raw -Path $full
        if ($content -notmatch '#!\[forbid\(unsafe_code\)\]') {
            throw "Security invariant violation: $relPath must declare #![forbid(unsafe_code)]"
        }
    }
    Write-Host '    #![forbid(unsafe_code)] verified on ff-ntfs-parser and ff-ui-core.' -ForegroundColor Green
}

function Test-SourceRules {
    $rules = @(
        @{
            Path = 'crates\ff-ui'; Pattern = '\bWM_APP\s*\+'; Allow = @('crates\ff-ui\src\app_messages.rs')
            Fix = 'Declare the message in crates\ff-ui\src\app_messages.rs, which rejects repeated offsets, and import it.'
        }
        @{
            Path = 'crates\ff-ui\src\features'; Pattern = '\b(crate|super)::shell::'; Allow = @()
            Fix = 'features\ reaches the shell through a trait in shell_bridge.rs. Move code both sides need to the crate root, like worker_lane.rs.'
        }
        @{
            Path = 'crates'; Pattern = '\buser_profile::enable\b'
            Allow = @('ff-ui', 'ff-engine', 'ff-indexsvc', 'ff-probe' | ForEach-Object { "crates\$_\src\main.rs" })
            Fix = 'Only main may open the live user profile. In a test, use a temp directory and a unique pipe name.'
        }
    )
    $violations = foreach ($rule in $rules) {
        Get-ChildItem -LiteralPath (Join-Path $repoRoot $rule.Path) -Recurse -File -Filter '*.rs' |
            Select-String -Pattern $rule.Pattern -CaseSensitive |
            ForEach-Object {
                $relPath = [IO.Path]::GetRelativePath($repoRoot, $_.Path)
                if ($relPath -notin $rule.Allow) {
                    "${relPath}:$($_.LineNumber): $($_.Line.Trim())`n    $($rule.Fix)"
                }
            }
    }
    if ($violations) {
        throw "Source rule violation:`n$($violations -join "`n")"
    }
    Write-Host '    Message IDs, features/shell boundary and profile opt-in verified.' -ForegroundColor Green
}

# Builds every test program, then runs them side by side. `cargo test` runs them one after another,
# so the few that mostly wait hold up the rest. No crate has doctests, so nothing else is left to run.
# A test that needs the foreground window loses it when another program opens one, so programs that
# ask for it run first and alone.
function Invoke-WorkspaceTests {
    $messages = & cargo test --workspace --features ff-ipc/ipc-testing --no-run --message-format=json-render-diagnostics
    if ($LASTEXITCODE -ne 0) {
        return
    }
    $programs = @($messages | Where-Object { $_.StartsWith('{') } | ConvertFrom-Json |
            Where-Object { $_.reason -eq 'compiler-artifact' -and $_.profile.test -and $_.executable } |
            ForEach-Object {
                [pscustomobject]@{
                    Exe = $_.executable
                    Dir = Split-Path -Parent $_.manifest_path
                    Name = "$(Split-Path -Leaf (Split-Path -Parent $_.manifest_path)) $($_.target.kind[0]) $($_.target.name)"
                    RunsAlone = Select-String -LiteralPath $_.target.src_path -Pattern '\bSetForegroundWindow\(' -Quiet
                }
            })
    if ($programs.Count -eq 0) {
        throw 'cargo built no test programs'
    }

    $runProgram = {
        Set-Location -LiteralPath $_.Dir
        $output = & $_.Exe 2>&1 | ForEach-Object { "$_" }
        [pscustomobject]@{ Name = $_.Name; ExitCode = $LASTEXITCODE; Output = $output }
    }
    $failed = [Collections.Generic.List[string]]::new()
    & {
        $programs | Where-Object RunsAlone | ForEach-Object -ThrottleLimit 1 -Parallel $runProgram
        $programs | Where-Object -Not RunsAlone | ForEach-Object -ThrottleLimit 4 -Parallel $runProgram
    } | ForEach-Object {
        $summary = $_.Output | Where-Object { $_.StartsWith('test result:') } | Select-Object -Last 1
        # A program that ends without a summary did not run its tests, whatever its exit code.
        if ($_.ExitCode -ne 0 -or -not $summary) {
            $failed.Add($_.Name)
            Write-Host "---- $($_.Name) (exit code $($_.ExitCode))" -ForegroundColor Red
            $_.Output | Out-Host
        } else {
            Write-Host "    $($_.Name): $($summary.Substring('test result: '.Length))"
        }
    }
    if ($failed.Count -gt 0) {
        throw "Tests failed in: $($failed -join ', ')"
    }
    Write-Host "    All $($programs.Count) test programs passed." -ForegroundColor Green
}

function Get-LocalWorkstationPaths {
    $localDir = Join-Path $repoRoot '.local'
    $releaseDir = Join-Path $repoRoot 'target\local-release'
    return [pscustomobject]@{
        LocalDir      = $localDir
        CerPath       = Join-Path $localDir 'workstation.cer'
        PinPath       = Join-Path $localDir 'workstation-pin.env'
        ReleaseDir    = $releaseDir
        UiExe         = Join-Path $releaseDir 'FastFiles.exe'
        EngineExe     = Join-Path $releaseDir 'FastFilesEngine.exe'
        ServiceExe    = Join-Path $releaseDir 'FastFilesIndexSvc.exe'
    }
}

# The service admits members of FastFilesUsers, and Windows notices a new membership only when the
# user signs in.
function Write-SignInHint {
    $group = Get-LocalGroup -Name 'FastFilesUsers' -ErrorAction SilentlyContinue
    $groups = [Security.Principal.WindowsIdentity]::GetCurrent().Groups
    if ($null -ne $group -and $groups -notcontains $group.SID) {
        Write-Host 'Sign out of Windows and in again before you use the service: FastFiles+ cannot reach it, and verify-live-service fails, until then.' -ForegroundColor Yellow
    }
}

function Set-LocalWorkstationBinarySignatures {
    param(
        [Parameter(Mandatory)] [System.Security.Cryptography.X509Certificates.X509Certificate2] $Certificate,
        [Parameter(Mandatory)] [string[]] $Paths
    )
    foreach ($bin in $Paths) {
        if (-not (Test-Path -LiteralPath $bin -PathType Leaf)) {
            throw "Cannot sign missing binary: '$bin'"
        }
        $res = Set-AuthenticodeSignature -FilePath $bin -Certificate $Certificate -HashAlgorithm SHA256
        if ($null -eq $res -or $res.Status -eq 'HashMismatch' -or $res.Status -eq 'NotSigned') {
            throw "Failed to sign '$bin' (Status=$($res.Status))."
        }
    }
}

function Invoke-PrepareLocalServiceBuild {
    $paths = Get-LocalWorkstationPaths
    if (-not (Test-Path -LiteralPath $paths.LocalDir -PathType Container)) {
        New-Item -ItemType Directory -Path $paths.LocalDir -Force | Out-Null
    }

    $certSubject = 'CN=FastFiles Local Workstation'
    $now = Get-Date
    if ($ForceRegenerateCert) {
        $oldCerts = @(Get-ChildItem -LiteralPath 'Cert:\CurrentUser\My' -ErrorAction SilentlyContinue |
            Where-Object { $_.Subject -eq $certSubject })
        foreach ($oldCert in $oldCerts) {
            Remove-Item -LiteralPath $oldCert.PSPath -Force -ErrorAction SilentlyContinue | Out-Null
        }
    }

    $cert = Get-ChildItem -LiteralPath 'Cert:\CurrentUser\My' -CodeSigningCert -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq $certSubject -and $_.HasPrivateKey -and $_.NotAfter -gt $now } |
        Sort-Object -Property NotAfter -Descending |
        Select-Object -First 1

    if ($null -eq $cert) {
        Write-Host "Creating self-signed Code Signing certificate '$certSubject' in Cert:\CurrentUser\My..." -ForegroundColor Yellow
        $cert = New-SelfSignedCertificate `
            -Subject $certSubject `
            -Type CodeSigningCert `
            -CertStoreLocation 'Cert:\CurrentUser\My' `
            -KeyExportPolicy NonExportable `
            -KeyAlgorithm RSA `
            -KeyLength 2048 `
            -HashAlgorithm SHA256 `
            -NotAfter $now.AddYears(3)
    } else {
        Write-Host "Reusing existing Code Signing certificate '$certSubject' [$($cert.Thumbprint)]." -ForegroundColor Cyan
    }

    $thumbprint = $cert.Thumbprint.ToUpperInvariant()
    if ($thumbprint -notmatch '^[0-9A-F]{40}$') {
        throw "Unexpected certificate thumbprint format: '$thumbprint'."
    }

    Export-Certificate -Cert $cert -FilePath $paths.CerPath -Type CERT -Force | Out-Null
    $pinLines = @(
        "FASTFILES_ENGINE_SIGNATURE_THUMBPRINT=$thumbprint"
        "FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT=$thumbprint"
    ) -join "`n"
    [IO.File]::WriteAllText($paths.PinPath, $pinLines + "`n", [Text.UTF8Encoding]::new($false))

    if (-not $SkipBuild) {
        $prevEnginePin = $env:FASTFILES_ENGINE_SIGNATURE_THUMBPRINT
        $prevSvcPin = $env:FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT
        try {
            $env:FASTFILES_ENGINE_SIGNATURE_THUMBPRINT = $thumbprint
            $env:FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT = $thumbprint
            Invoke-Step "cargo build --release (pinned thumbprint $thumbprint)" {
                & cargo build --release --bins -p ff-ui -p ff-engine -p ff-indexsvc
            }
        } finally {
            $env:FASTFILES_ENGINE_SIGNATURE_THUMBPRINT = $prevEnginePin
            $env:FASTFILES_INDEX_SVC_SIGNATURE_THUMBPRINT = $prevSvcPin
        }

        if (-not (Test-Path -LiteralPath $paths.ReleaseDir -PathType Container)) {
            New-Item -ItemType Directory -Path $paths.ReleaseDir -Force | Out-Null
        }
        foreach ($binName in @('FastFiles.exe', 'FastFilesEngine.exe', 'FastFilesIndexSvc.exe')) {
            Copy-Item -LiteralPath (Join-Path $repoRoot "target\release\$binName") `
                      -Destination (Join-Path $paths.ReleaseDir $binName) -Force
        }
    }

    Set-LocalWorkstationBinarySignatures -Certificate $cert -Paths @($paths.UiExe, $paths.EngineExe, $paths.ServiceExe)
    return [pscustomobject]@{
        Paths      = $paths
        Thumbprint = $thumbprint
    }
}

function Invoke-ElevatedLocalServiceInstall {
    param([Parameter(Mandatory)] [string] $TargetUser)
    if (-not (Test-IsElevatedAdministrator)) {
        throw 'Administrator elevation is required for elevated service installation.'
    }
    $paths = Get-LocalWorkstationPaths
    foreach ($required in @($paths.CerPath, $paths.PinPath, $paths.UiExe, $paths.EngineExe, $paths.ServiceExe)) {
        if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
            throw "Required local-release artifact missing: '$required'. Run .\dev.ps1 install-local-service first."
        }
    }

    $cerObj = [System.Security.Cryptography.X509Certificates.X509Certificate2]::new($paths.CerPath)
    $thumbprint = $cerObj.Thumbprint.ToUpperInvariant()
    $pinText = Get-Content -LiteralPath $paths.PinPath -Raw
    if ($pinText -notmatch [regex]::Escape($thumbprint)) {
        throw "Workstation pin file '$($paths.PinPath)' does not match certificate thumbprint '$thumbprint'."
    }

    $installDir = Join-Path $env:ProgramFiles 'FastFiles'
    $localAppPrograms = Join-Path $env:LOCALAPPDATA 'Programs\FastFiles'

    $svc = Get-Service -Name 'FastFilesIndexSvc' -ErrorAction SilentlyContinue
    if ($null -ne $svc -and $svc.Status -ne [System.ServiceProcess.ServiceControllerStatus]::Stopped) {
        Write-Host 'Stopping existing FastFilesIndexSvc service...' -ForegroundColor Yellow
        Stop-Service -Name 'FastFilesIndexSvc' -Force -ErrorAction SilentlyContinue | Out-Null
        try { $svc.WaitForStatus([System.ServiceProcess.ServiceControllerStatus]::Stopped, [TimeSpan]::FromSeconds(30)) } catch { }
    }

    foreach ($procName in @('FastFiles', 'FastFilesPlus', 'FastFilesEngine', 'FastFilesIndexSvc')) {
        Get-CimInstance Win32_Process -Filter "Name='$procName.exe'" -ErrorAction SilentlyContinue |
            Where-Object {
                $_.ExecutablePath -and (
                    $_.ExecutablePath.StartsWith($installDir, [StringComparison]::OrdinalIgnoreCase) -or
                    $_.ExecutablePath.StartsWith($localAppPrograms, [StringComparison]::OrdinalIgnoreCase)
                )
            } |
            ForEach-Object {
                Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
                Wait-Process -Id $_.ProcessId -Timeout 5 -ErrorAction SilentlyContinue | Out-Null
            }
    }

    if ($null -eq (Get-ChildItem -LiteralPath "Cert:\LocalMachine\Root\$thumbprint" -ErrorAction SilentlyContinue)) {
        Import-Certificate -FilePath $paths.CerPath -CertStoreLocation 'Cert:\LocalMachine\Root' | Out-Null
    }
    if ($null -eq (Get-ChildItem -LiteralPath "Cert:\LocalMachine\TrustedPublisher\$thumbprint" -ErrorAction SilentlyContinue)) {
        Import-Certificate -FilePath $paths.CerPath -CertStoreLocation 'Cert:\LocalMachine\TrustedPublisher' | Out-Null
    }

    foreach ($exePath in @($paths.UiExe, $paths.EngineExe, $paths.ServiceExe)) {
        $sig = Get-AuthenticodeSignature -FilePath $exePath
        if ($sig.Status -ne 'Valid' -or $null -eq $sig.SignerCertificate -or
            $sig.SignerCertificate.Thumbprint -ine $thumbprint) {
            throw "Signed binary '$exePath' failed Authenticode trust validation (Status=$($sig.Status))."
        }
    }

    if ($null -eq (Get-LocalGroup -Name 'FastFilesUsers' -ErrorAction SilentlyContinue)) {
        New-LocalGroup -Name 'FastFilesUsers' `
            -Description "FastFiles+: authorized to reach FastFilesIndexSvc's privileged pipes." | Out-Null
    }
    $targetSid = ([System.Security.Principal.NTAccount]$TargetUser).Translate([System.Security.Principal.SecurityIdentifier]).Value
    $existingMembers = @(Get-LocalGroupMember -Group 'FastFilesUsers' -ErrorAction SilentlyContinue)
    if (-not ($existingMembers | Where-Object { $_.SID -and $_.SID.Value -eq $targetSid })) {
        Add-LocalGroupMember -Group 'FastFilesUsers' -Member $TargetUser | Out-Null
    }

    if (Test-Path -LiteralPath $installDir) {
        $dirItem = Get-Item -LiteralPath $installDir -Force
        if (($dirItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing to stage into reparse-point directory '$installDir'."
        }
    } else {
        New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    }

    $stagedSvcExe = Join-Path $installDir 'FastFilesIndexSvc.exe'
    $stagedEngineExe = Join-Path $installDir 'FastFilesEngine.exe'
    Copy-Item -LiteralPath $paths.ServiceExe -Destination $stagedSvcExe -Force | Out-Null
    Copy-Item -LiteralPath $paths.EngineExe -Destination $stagedEngineExe -Force | Out-Null
    foreach ($obsoleteName in @('FastFiles.exe', 'FastFilesSetup.exe')) {
        $obsoletePath = Join-Path $installDir $obsoleteName
        if (Test-Path -LiteralPath $obsoletePath -PathType Leaf) {
            Remove-Item -LiteralPath $obsoletePath -Force -ErrorAction SilentlyContinue
        }
    }

    # Protected ACLs: SYSTEM:F, Administrators:F, FastFilesUsers:RX, Users:RX
    $acl = [System.Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    $inherit = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor
               [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
    $prop = [System.Security.AccessControl.PropagationFlags]::None
    $allow = [System.Security.AccessControl.AccessControlType]::Allow
    $systemSid = [System.Security.Principal.SecurityIdentifier]::new([System.Security.Principal.WellKnownSidType]::LocalSystemSid, $null)
    $adminSid = [System.Security.Principal.SecurityIdentifier]::new([System.Security.Principal.WellKnownSidType]::BuiltinAdministratorsSid, $null)
    $usersSid = [System.Security.Principal.SecurityIdentifier]::new([System.Security.Principal.WellKnownSidType]::BuiltinUsersSid, $null)
    $groupSidObj = ([System.Security.Principal.NTAccount]'FastFilesUsers').Translate([System.Security.Principal.SecurityIdentifier])
    $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new($systemSid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inherit, $prop, $allow))
    $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new($adminSid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inherit, $prop, $allow))
    $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new($groupSidObj, [System.Security.AccessControl.FileSystemRights]::ReadAndExecute, $inherit, $prop, $allow))
    $acl.AddAccessRule([System.Security.AccessControl.FileSystemAccessRule]::new($usersSid, [System.Security.AccessControl.FileSystemRights]::ReadAndExecute, $inherit, $prop, $allow))
    Set-Acl -LiteralPath $installDir -AclObject $acl | Out-Null

    if ($null -ne (Get-Service -Name 'FastFilesIndexSvc' -ErrorAction SilentlyContinue)) {
        & sc.exe delete FastFilesIndexSvc | Out-Null
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while ($null -ne (Get-Service -Name 'FastFilesIndexSvc' -ErrorAction SilentlyContinue) -and [DateTime]::UtcNow -lt $deadline) {
            Start-Sleep -Milliseconds 250
        }
    }

    Invoke-Step 'sc.exe create FastFilesIndexSvc' {
        & sc.exe create FastFilesIndexSvc binPath= "`"$stagedSvcExe`"" start= auto obj= LocalSystem DisplayName= 'FastFiles Index Service'
    }
    Invoke-Step 'sc.exe failure FastFilesIndexSvc' {
        & sc.exe failure FastFilesIndexSvc reset= 86400 actions= restart/5000/restart/30000
    }
    Invoke-Step 'sc.exe failureflag FastFilesIndexSvc' {
        & sc.exe failureflag FastFilesIndexSvc 1
    }
    $sddl = "D:(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)(A;;CCLC;;;$($groupSidObj.Value))"
    Invoke-Step 'sc.exe sdset FastFilesIndexSvc (query-only FastFilesUsers)' {
        & sc.exe sdset FastFilesIndexSvc $sddl
    }
    Invoke-Step 'Start-Service FastFilesIndexSvc' {
        Start-Service -Name 'FastFilesIndexSvc'
        $global:LASTEXITCODE = 0
    }

    if (-not (Test-Path -LiteralPath $localAppPrograms -PathType Container)) {
        New-Item -ItemType Directory -Path $localAppPrograms -Force | Out-Null
    }
    Copy-Item -LiteralPath $paths.UiExe -Destination (Join-Path $localAppPrograms 'FastFiles.exe') -Force
    Copy-Item -LiteralPath $paths.EngineExe -Destination (Join-Path $localAppPrograms 'FastFilesEngine.exe') -Force
    Write-Host "PASS: FastFilesIndexSvc installed and running from '$stagedSvcExe' (pinned [$thumbprint])." -ForegroundColor Green
}

function Invoke-UninstallLocalService {
    if (-not (Test-IsElevatedAdministrator)) {
        if ($Elevate) {
            $pwshExe = (Get-Process -Id $PID).Path
            $proc = Start-Process -FilePath $pwshExe -Verb RunAs -Wait -PassThru -ArgumentList @(
                # Start-Process joins these with spaces and adds no quotes.
                '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"", 'uninstall-local-service'
            )
            if ($proc.ExitCode -ne 0) {
                throw "Elevated uninstall-local-service failed with exit code $($proc.ExitCode). Run it from an elevated PowerShell to see why."
            }
            return
        }
        throw 'Elevation is required for uninstall-local-service. Re-run with: .\dev.ps1 uninstall-local-service -Elevate'
    }

    $svc = Get-Service -Name 'FastFilesIndexSvc' -ErrorAction SilentlyContinue
    if ($null -ne $svc) {
        if ($svc.Status -ne [System.ServiceProcess.ServiceControllerStatus]::Stopped) {
            Stop-Service -Name 'FastFilesIndexSvc' -Force -ErrorAction SilentlyContinue | Out-Null
            try { $svc.WaitForStatus([System.ServiceProcess.ServiceControllerStatus]::Stopped, [TimeSpan]::FromSeconds(30)) } catch { }
        }
        & sc.exe delete FastFilesIndexSvc | Out-Null
        # 1072: already deleted, and gone as soon as the last program lets go of it.
        if ($LASTEXITCODE -notin 0, 1072) {
            throw "FastFilesIndexSvc could not be removed (sc.exe delete: exit code $LASTEXITCODE)."
        }
    }
    $installDir = Join-Path $env:ProgramFiles 'FastFiles'
    if (Test-Path -LiteralPath $installDir) {
        # The service program can hold its file for a moment after it reports that it has stopped.
        $deadline = [DateTime]::UtcNow.AddSeconds(5)
        do {
            Remove-Item -LiteralPath $installDir -Recurse -Force -ErrorAction SilentlyContinue
            $left = Test-Path -LiteralPath $installDir
            if ($left) { Start-Sleep -Milliseconds 250 }
        } while ($left -and [DateTime]::UtcNow -lt $deadline)
        if ($left) {
            throw "The service is removed, but not all of '$installDir'. Close FastFiles+ and run uninstall-local-service again."
        }
    }
    Write-Host 'PASS: FastFilesIndexSvc uninstalled.' -ForegroundColor Green
}

$callerDir = (Get-Location -PSProvider FileSystem).ProviderPath
Push-Location $repoRoot
try {
    switch ($Command) {
        'help' {
            Write-Host 'FastFiles+ developer & daily-driver CLI'
            Write-Host '  .\dev.ps1 check                       Run policy, isolation, forbid(unsafe), fmt, clippy gates'
            Write-Host '  .\dev.ps1 fmt [-Fix]                  Check or apply rustfmt'
            Write-Host '  .\dev.ps1 clippy                      Run clippy --workspace --all-targets -D warnings'
            Write-Host '  .\dev.ps1 test                        Run full workspace test suite (incl. IPC tests)'
            Write-Host '  .\dev.ps1 bench                       Run release-test performance benchmark suites'
            Write-Host '  .\dev.ps1 build [-Profile debug|release|release-test|local-release]'
            Write-Host '  .\dev.ps1 deploy-desktop [-Destination <path>] [-SkipBuild]'
            Write-Host '  .\dev.ps1 install-local-service [-Elevate] [-ForceRegenerateCert]'
            Write-Host '  .\dev.ps1 verify-live-service         Verify live Option A MFT/USN service'
            Write-Host '  .\dev.ps1 uninstall-local-service [-Elevate]'
        }
        'fmt' {
            if ($Fix) {
                Invoke-Step 'cargo fmt --all' { & cargo fmt --all }
            } else {
                Invoke-Step 'cargo fmt --all -- --check' { & cargo fmt --all -- --check }
            }
        }
        'clippy' {
            Invoke-Step 'cargo clippy --workspace --all-targets -- -D warnings' {
                & cargo clippy --workspace --all-targets -- -D warnings
            }
        }
        'test' {
            Invoke-Step 'Workspace tests with ff-ipc/ipc-testing' { Invoke-WorkspaceTests }
        }
        'bench' {
            Invoke-Step 'perf_ntfs_bench (release-test)' {
                & cargo test --profile release-test -p ff-ntfs-parser --test perf_ntfs_bench -- --ignored --nocapture --test-threads=1
            }
            Invoke-Step 'perf_ipc_bench (release-test)' {
                & cargo test --profile release-test -p ff-ipc --features ipc-testing --test perf_ipc_bench -- --ignored --nocapture --test-threads=1
            }
            Invoke-Step 'perf_ui_core_bench (release-test)' {
                & cargo test --profile release-test -p ff-ui-core --test perf_ui_core_bench -- --ignored --nocapture --test-threads=1
            }
            Invoke-Step 'perf_ui_bench (release-test)' {
                & cargo test --profile release-test --features ff-setup/release-test -p ff-ui --test perf_ui_bench -- --ignored --nocapture --test-threads=1
            }
            Invoke-Step 'perf_campaign_bench (release-test)' {
                & cargo test --profile release-test --features ff-setup/release-test,ff-ipc/ipc-testing -p ff-engine --test perf_campaign_bench -- --ignored --nocapture --test-threads=1
            }
        }
        'build' {
            switch ($Profile) {
                'debug' {
                    Invoke-Step 'cargo build --workspace' { & cargo build --workspace }
                }
                'release' {
                    Invoke-Step 'cargo build --workspace --release' { & cargo build --workspace --release }
                }
                'release-test' {
                    Invoke-Step 'cargo build --workspace --profile release-test --features ff-setup/release-test' {
                        & cargo build --workspace --profile release-test --features ff-setup/release-test
                    }
                }
                'local-release' {
                    $null = Invoke-PrepareLocalServiceBuild
                }
            }
        }
        'check' {
            Invoke-Step 'Verify UI/store isolation via cargo tree' { Test-UiStoreIsolation; $global:LASTEXITCODE = 0 }
            Invoke-Step 'Verify #![forbid(unsafe_code)] crate markers' { Test-ForbidUnsafeMarkers; $global:LASTEXITCODE = 0 }
            Invoke-Step 'Verify source rules' { Test-SourceRules; $global:LASTEXITCODE = 0 }
            Invoke-Step 'cargo fmt --all -- --check' { & cargo fmt --all -- --check }
            Invoke-Step 'cargo clippy --workspace --all-targets -- -D warnings' {
                & cargo clippy --workspace --all-targets -- -D warnings
            }
            Invoke-Step 'git diff --check' { & git diff --check }
        }
        'deploy-desktop' {
            $destDir = if ([string]::IsNullOrWhiteSpace($Destination)) {
                Join-Path ([Environment]::GetFolderPath('Desktop')) 'FastFilesPlus'
            } else {
                [IO.Path]::GetFullPath($Destination, $callerDir)
            }
            if (-not $SkipBuild) {
                Invoke-Step 'cargo build --bins --profile release-test --features ff-setup/release-test' {
                    & cargo build --bins --profile release-test --features ff-setup/release-test
                }
            }
            if (-not (Test-Path -LiteralPath $destDir -PathType Container)) {
                New-Item -ItemType Directory -Path $destDir -Force | Out-Null
            }
            $srcBinDir = Join-Path $repoRoot 'target\release-test'
            foreach ($bin in @('FastFiles.exe', 'FastFilesEngine.exe', 'FastFilesIndexSvc.exe', 'FastFilesSetup.exe', 'fftest.exe')) {
                $srcPath = Join-Path $srcBinDir $bin
                if (-not (Test-Path -LiteralPath $srcPath -PathType Leaf)) {
                    throw "Expected built binary missing: '$srcPath'"
                }
                Copy-Item -LiteralPath $srcPath -Destination (Join-Path $destDir $bin) -Force
            }
            $helperScript = @"
# Optional: Enable Option A Privileged MFT/USN Indexing for FastFiles+
# Run from an elevated PowerShell or pass -Elevate:
& "$repoRoot\dev.ps1" install-local-service -Elevate
# After a first installation, sign out of Windows and in again. Then check the service with:
#   & "$repoRoot\dev.ps1" verify-live-service
"@
            [IO.File]::WriteAllText((Join-Path $destDir 'Enable-NtfsService.ps1'), $helperScript, [Text.UTF8Encoding]::new($false))
            $quickStart = @'
# FastFiles+

1. Start `FastFiles.exe`. No administrator rights or certificates are needed.
   Keep `FastFiles.exe` and `FastFilesEngine.exe` together in this folder.
2. Search accepts words plus the filters `ext:`, `kind:`, `size:`, `ondisk:`, `dm:`, `created:`,
   `is:`, `regex:` and `fuzzy:`. Put `-` before a term to exclude it.
3. Optional: `Enable-NtfsService.ps1` builds and installs the indexing service for whole NTFS
   drives. It needs the source folder this copy was built from, and asks for administrator rights.

These are unsigned builds for your own computer. Do not pass them on to other people.
'@
            [IO.File]::WriteAllText((Join-Path $destDir 'QUICKSTART.md'), $quickStart, [Text.UTF8Encoding]::new($false))
            Write-Host "PASS: Staged FastFiles+ daily-driver bundle to '$destDir'." -ForegroundColor Green
        }
        'install-local-service' {
            $targetUser = if (-not [string]::IsNullOrWhiteSpace($CallerUser)) {
                $CallerUser
            } else {
                [Security.Principal.WindowsIdentity]::GetCurrent().Name
            }
            if (Test-IsElevatedAdministrator) {
                # -CallerUser means that the unelevated script below built everything and started this one.
                if ([string]::IsNullOrWhiteSpace($CallerUser)) {
                    $null = Invoke-PrepareLocalServiceBuild
                }
                Invoke-ElevatedLocalServiceInstall -TargetUser $targetUser
                if ([string]::IsNullOrWhiteSpace($CallerUser)) {
                    Write-SignInHint
                }
            } else {
                $prep = Invoke-PrepareLocalServiceBuild
                if ($Elevate) {
                    $pwshExe = (Get-Process -Id $PID).Path
                    $proc = Start-Process -FilePath $pwshExe -Verb RunAs -Wait -PassThru -ArgumentList @(
                        # Start-Process joins these with spaces and adds no quotes.
                        '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
                        'install-local-service', '-CallerUser', "`"$targetUser`""
                    )
                    if ($proc.ExitCode -ne 0) {
                        throw "Elevated install-local-service failed with exit code $($proc.ExitCode)."
                    }
                    # Stage the signed, pinned --release executable directly onto Desktop + user companion dir
                    $desktopExe = Join-Path ([Environment]::GetFolderPath('Desktop')) 'FastFilesPlus.exe'
                    Copy-Item -LiteralPath $prep.Paths.UiExe -Destination $desktopExe -Force
                    $plusPrograms = Join-Path $env:LOCALAPPDATA 'Programs\FastFilesPlus'
                    if (-not (Test-Path -LiteralPath $plusPrograms -PathType Container)) {
                        New-Item -ItemType Directory -Path $plusPrograms -Force | Out-Null
                    }
                    Copy-Item -LiteralPath $prep.Paths.EngineExe -Destination (Join-Path $plusPrograms 'FastFilesEngine.exe') -Force
                    Copy-Item -LiteralPath $prep.Paths.ServiceExe -Destination (Join-Path $plusPrograms 'FastFilesIndexSvc.exe') -Force
                    Write-Host "PASS: Updated signed pinned FastFilesPlus.exe at '$desktopExe'." -ForegroundColor Green
                    Write-SignInHint
                } else {
                    Write-Host 'Prepared signed local-release binaries in target\local-release\ and .local\workstation-pin.env.' -ForegroundColor Green
                    Write-Host 'To finish installing FastFilesIndexSvc, re-run with -Elevate:' -ForegroundColor Yellow
                    Write-Host '  .\dev.ps1 install-local-service -Elevate'
                }
            }
        }
        'uninstall-local-service' {
            Invoke-UninstallLocalService
        }
        'verify-live-service' {
            $verifyScript = Join-Path $repoRoot 'scripts\verify_live_service.ps1'
            Invoke-Step 'scripts\verify_live_service.ps1' {
                & $verifyScript -RepoRoot $repoRoot
            }
        }
    }
} finally {
    Pop-Location
}
