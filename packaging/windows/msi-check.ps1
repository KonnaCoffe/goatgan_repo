<#
  MSI install / upgrade / uninstall check (docs/architecture.md 8.5), run
  from an elevated PowerShell on a machine without Goatgan Repo installed:

      powershell -ExecutionPolicy Bypass -File packaging\windows\msi-check.ps1 -Old <old.msi> -New <new.msi>

  Build the two packages first (two versions, so the second is a major upgrade):

      cargo wix -p goatgan-server --no-build --nocapture -o target\wix\goatgan-old.msi
      cargo wix -p goatgan-server --no-build --nocapture -i 0.1.1 -o target\wix\goatgan-new.msi

  Steps: install old -> service Running, /health, PATH, ACL, event source ->
  change goatgan.yaml (listen :8082) -> install new (upgrade) -> goatgan.yaml kept,
  service Running on :8082, one product entry -> uninstall -> program, service
  and event source removed, goatgan.yaml, data\ and logs\ kept -> install with
  GOATGAN_* properties -> reinstall with GOATGAN_REPLACE=1 -> cleanup.
#>
param(
    [Parameter(Mandatory = $true)][string]$Old,
    [Parameter(Mandatory = $true)][string]$New,
    [string]$Report = '',
    [switch]$KeepData
)

$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 may not set $PSScriptRoot while binding parameter defaults.
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $Report) { $Report = Join-Path $root '..\..\target\windows-check\msi-check.txt' }
$script:failures = 0
New-Item -ItemType Directory -Force (Split-Path $Report) | Out-Null
Set-Content -Path $Report -Value "msi-check $(Get-Date -Format o)" -Encoding utf8
$logDir = Split-Path $Report

function Log([string]$line) {
    Write-Host $line
    Add-Content -Path $Report -Value $line -Encoding utf8
}

function Check([string]$name, [bool]$ok, [string]$detail = '') {
    if ($ok) { Log "PASS  $name  $detail" } else { $script:failures++; Log "FAIL  $name  $detail" }
}

function Wait-Until([scriptblock]$cond, [int]$seconds) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $deadline) {
        if (& $cond) { return $true }
        Start-Sleep -Milliseconds 500
    }
    return [bool](& $cond)
}

function Service-State {
    $s = Get-Service -Name Goatgan -ErrorAction SilentlyContinue
    if ($s) { return [string]$s.Status } else { return 'Missing' }
}

function Health([int]$port) {
    try {
        $r = Invoke-WebRequest -UseBasicParsing -TimeoutSec 3 "http://127.0.0.1:$port/health"
        return $r.Content.Trim()
    } catch { return "error: $($_.Exception.Message)" }
}

function Msiexec([string]$verb, [string]$msi, [string]$log, [string[]]$props = @()) {
    $p = Start-Process msiexec.exe -Wait -PassThru -ArgumentList (@($verb, "`"$msi`"", '/qn', '/norestart', '/l*v', "`"$log`"") + $props)
    return $p.ExitCode
}

function Products {
    $keys = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
    return @(Get-ItemProperty $keys -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -eq 'Goatgan Repo' })
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this from an elevated (Run as administrator) PowerShell.'
}
if (Get-Service -Name Goatgan -ErrorAction SilentlyContinue) { throw 'A Goatgan service already exists; remove it first.' }
if ((Products).Count -gt 0) { throw 'Goatgan Repo is already installed; uninstall it first.' }
$base = Join-Path $env:ProgramData 'Goatgan Repo'
if (Test-Path $base) { throw "$base already exists; move it away first." }
$Old = (Resolve-Path $Old).Path
$New = (Resolve-Path $New).Path
$exe = Join-Path $env:ProgramFiles 'Goatgan Repo\bin\goatgan.exe'
$yaml = Join-Path $base 'goatgan.yaml'
$sourceKey = 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\Goatgan'
$since = (Get-Date).AddSeconds(-2)

# ---- fresh install ----
$code = Msiexec '/i' $Old (Join-Path $logDir 'msi-install.log')
Check 'install exit code' ($code -eq 0) "exit=$code"
$v1 = (Products | Select-Object -First 1).DisplayVersion
Log "installed version $v1"
Check 'binary installed' (Test-Path $exe) $exe
$machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
Check 'bin folder on system PATH' ($machinePath -like '*Goatgan Repo\bin*')
Check 'service Running' (Wait-Until { (Service-State) -eq 'Running' } 60) (Service-State)
Check '/health on :8081' (Wait-Until { (Health 8081) -eq 'ok' } 30) (Health 8081)
$qc = sc.exe qc Goatgan | Out-String
Log $qc.TrimEnd()
Check 'start type delayed auto' ($qc -match 'AUTO_START\s+\(DELAYED\)')
Check 'service account LocalSystem' ($qc -match 'SERVICE_START_NAME\s*:\s*LocalSystem')
$qf = sc.exe qfailure Goatgan | Out-String
Log $qf.TrimEnd()
# SERVICE_FAILURE_ACTIONS as stored by the SCM: reset period at 0, action count
# at 12, then (type, delay) pairs from 20; type 1 is restart. sc.exe output is localized.
$fa = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Goatgan').FailureActions
$acts = @(for ($i = 0; $i -lt [BitConverter]::ToUInt32($fa, 12); $i++) { '{0}:{1}' -f [BitConverter]::ToUInt32($fa, 20 + 8 * $i), [BitConverter]::ToUInt32($fa, 24 + 8 * $i) })
Check 'recovery: reset 86400, restart 5000/5000/60000' (([BitConverter]::ToUInt32($fa, 0) -eq 86400) -and (($acts -join ',') -eq '1:5000,1:5000,1:60000')) ("reset=" + [BitConverter]::ToUInt32($fa, 0) + " actions=" + ($acts -join ','))
Check 'recovery on non-crash failures' ((sc.exe qfailureflag Goatgan | Out-String) -match 'TRUE')
$pre = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Goatgan' -ErrorAction SilentlyContinue).PreshutdownTimeout
Check 'preshutdown timeout 45000 ms' ($pre -eq 45000) "$pre"
$acl = Get-Acl $base
Log ("icacls " + (icacls $base | Out-String).TrimEnd())
$sids = @($acl.Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } | Sort-Object -Unique)
$allowed = @('S-1-5-18', 'S-1-5-32-544')
Check 'ACL protected' $acl.AreAccessRulesProtected
Check 'ACL only SYSTEM, Administrators' ((@($sids | Where-Object { $allowed -notcontains $_ }).Count -eq 0) -and $sids.Count -eq 2) ($sids -join ', ')
foreach ($p in @($yaml, (Join-Path $base 'data'))) {
    Wait-Until { Test-Path $p } 10 | Out-Null
    $s = @((Get-Acl $p).Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } | Sort-Object -Unique)
    Check "inherited ACL only SYSTEM, Administrators: $p" ((@($s | Where-Object { $allowed -notcontains $_ }).Count -eq 0) -and $s.Count -eq 2) ($s -join ', ')
}
$src = Get-ItemProperty $sourceKey -ErrorAction SilentlyContinue
Check 'event source registered' ($null -ne $src -and $src.EventMessageFile -eq $exe -and $src.TypesSupported -eq 7) "$($src.EventMessageFile)"
$started = @(Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'Goatgan'; StartTime = $since; Id = 1 } -ErrorAction SilentlyContinue)
Check 'event log: started' ($started.Count -ge 1 -and $started[0].Message -match '^Goatgan Repo started, listening on ') "$($started[0].Message)"
Check 'setup.code written' (Wait-Until { Test-Path (Join-Path $base 'data\setup.code') } 10)

# ---- change the configuration, then upgrade ----
$text = [IO.File]::ReadAllText($yaml)
[IO.File]::WriteAllText($yaml, $text.Replace('listen: ":8081"', 'listen: ":8082"') + "# changed by msi-check`n")
$code = Msiexec '/i' $New (Join-Path $logDir 'msi-upgrade.log')
Check 'upgrade exit code' ($code -eq 0) "exit=$code"
$entries = @(Products)
Check 'one product entry after upgrade' ($entries.Count -eq 1) (($entries | ForEach-Object { $_.DisplayVersion }) -join ', ')
Check 'version changed' ($entries.Count -ge 1 -and $entries[0].DisplayVersion -ne $v1) "$v1 -> $($entries[0].DisplayVersion)"
$after = [IO.File]::ReadAllText($yaml)
Check 'goatgan.yaml kept on upgrade' (($after -match 'listen: ":8082"') -and ($after -match 'changed by msi-check'))
Check 'service Running after upgrade' (Wait-Until { (Service-State) -eq 'Running' } 60) (Service-State)
Check '/health on :8082 (changed config in use)' (Wait-Until { (Health 8082) -eq 'ok' } 30) (Health 8082)
Check 'setup.code kept' (Test-Path (Join-Path $base 'data\setup.code'))

# ---- uninstall ----
$code = Msiexec '/x' $New (Join-Path $logDir 'msi-uninstall.log')
Check 'uninstall exit code' ($code -eq 0) "exit=$code"
Check 'service removed' ((Service-State) -eq 'Missing')
Check 'binary removed' (-not (Test-Path $exe))
Check 'bin folder off system PATH' (-not ([Environment]::GetEnvironmentVariable('Path', 'Machine') -like '*Goatgan Repo\bin*'))
Check 'event source removed' (-not (Test-Path $sourceKey))
Check 'no product entry' ((Products).Count -eq 0)
Check 'goatgan.yaml kept' ((Test-Path $yaml) -and ([IO.File]::ReadAllText($yaml) -match 'changed by msi-check'))
Check 'data\ kept' (Test-Path (Join-Path $base 'data\goatgan.db'))
Check 'logs\ kept' (@(Get-ChildItem (Join-Path $base 'logs') -ErrorAction SilentlyContinue).Count -ge 1)

# ---- install with chosen settings (needs an empty folder) ----
Remove-Item -Recurse -Force $base
# A non-ASCII folder name, written without non-ASCII in this script.
$data = Join-Path $env:SystemDrive ('goatgan-msi-check ' + [char]0xB370 + [char]0xC774 + [char]0xD130 + '\')
$code = Msiexec '/i' $New (Join-Path $logDir 'msi-settings.log') @('GOATGAN_LISTEN=8090', 'GOATGAN_MODE=offline', 'GOATGAN_REMOTE=1', "GOATGAN_DATA=`"$data`"")
Check 'install with settings exit code' ($code -eq 0) "exit=$code"
$chosen = [IO.File]::ReadAllText($yaml)
Check 'settings written' (($chosen -match "listen: ':8090'") -and ($chosen -match 'mode: offline') -and ($chosen -match 'remote: true') -and $chosen.Contains($data)) $chosen
Check '/health on :8090' (Wait-Until { (Health 8090) -eq 'ok' } 60) (Health 8090)
Check 'chosen data folder in use' (Test-Path (Join-Path $data 'setup.code')) $data
Check 'chosen data folder is private' (Get-Acl $data).AreAccessRulesProtected
$code = Msiexec '/i' $New (Join-Path $logDir 'msi-replace.log') @('REINSTALL=ALL', 'REINSTALLMODE=vomus', 'GOATGAN_LISTEN=8091', 'GOATGAN_REPLACE=1')
Check 'reinstall exit code' ($code -eq 0) "exit=$code"
$changed = [IO.File]::ReadAllText($yaml)
Check 'replace changes only what was given' (($changed -match "listen: ':8091'") -and ($changed -match 'mode: offline'))
Check 'backup kept' ([IO.File]::ReadAllText("$yaml.bak") -eq $chosen)
$code = Msiexec '/x' $New (Join-Path $logDir 'msi-uninstall2.log')
Check 'second uninstall exit code' ($code -eq 0) "exit=$code"
Remove-Item -Recurse -Force $data

if (-not $KeepData) { Remove-Item -Recurse -Force $base; Log "removed $base" }
Log "failures: $script:failures"
exit $script:failures
