<#
  Windows service integration check (docs/architecture.md 8.4), run from an
  elevated PowerShell on a machine without a Goatgan service:

      powershell -ExecutionPolicy Bypass -File packaging\windows\service-check.ps1

  Steps: service install --start -> Running -> /health -> event log (start) ->
  %ProgramData%\Goatgan Repo ACL -> recovery settings -> stop while an upload is in
  flight (the upload completes) -> event log (stop) -> recovery after a crash
  -> recovery after a failed start (port in use, event log error) ->
  uninstall (configuration and data kept, event source removed) -> cleanup.

  The binary is copied to %ProgramFiles%\Goatgan Repo Check so the service
  account can run it. Results go to the console and to -Report.
#>
param(
    [string]$Exe = '',
    [string]$Report = '',
    [switch]$KeepData
)

$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 may not set $PSScriptRoot while binding parameter defaults.
$root = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $Exe) { $Exe = Join-Path $root '..\..\target\release\goatgan.exe' }
if (-not $Report) { $Report = Join-Path $root '..\..\target\windows-check\service-check.txt' }
$script:failures = 0
New-Item -ItemType Directory -Force (Split-Path $Report) | Out-Null
Set-Content -Path $Report -Value "service-check $(Get-Date -Format o)" -Encoding utf8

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

function Service-Pid {
    return (Get-CimInstance Win32_Service -Filter "Name='Goatgan'").ProcessId
}

function Health([int]$port = 8081) {
    try {
        $r = Invoke-WebRequest -UseBasicParsing -TimeoutSec 3 "http://127.0.0.1:$port/health"
        return $r.Content.Trim()
    } catch { return "error: $($_.Exception.Message)" }
}

function Goatgan-Events([datetime]$since) {
    $events = Get-WinEvent -FilterHashtable @{ LogName = 'Application'; ProviderName = 'Goatgan'; StartTime = $since } -ErrorAction SilentlyContinue
    return @($events | Sort-Object RecordId)
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run this from an elevated (Run as administrator) PowerShell.'
}
if (Get-Service -Name Goatgan -ErrorAction SilentlyContinue) { throw 'A Goatgan service already exists; remove it first.' }
$base = Join-Path $env:ProgramData 'Goatgan Repo'
if (Test-Path $base) { throw "$base already exists; move it away first." }
$Exe = (Resolve-Path $Exe).Path

$installDir = Join-Path $env:ProgramFiles 'Goatgan Repo Check'
New-Item -ItemType Directory -Force $installDir | Out-Null
$bin = Join-Path $installDir 'goatgan.exe'
Copy-Item $Exe $bin -Force
Log "binary: $bin ($((Get-Item $bin).Length) bytes)"
$since = (Get-Date).AddSeconds(-2)

# ---- install and start ----
$out = & $bin service install --start 2>&1 | Out-String
Log $out.TrimEnd()
Check 'install exit code' ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"
Check 'sc query RUNNING' (Wait-Until { (sc.exe query Goatgan | Out-String) -match 'RUNNING' } 60) (Service-State)
Check '/health' (Wait-Until { (Health) -eq 'ok' } 30) (Health)

$qc = sc.exe qc Goatgan | Out-String
Log $qc.TrimEnd()
Check 'start type delayed auto' ($qc -match 'AUTO_START\s+\(DELAYED\)')
Check 'service account' ($qc -match 'NT SERVICE\\Goatgan')
Check 'quoted binary path' ($qc -match ('"' + [regex]::Escape($bin) + '"'))

$started = @(Goatgan-Events $since | Where-Object Id -eq 1)
Check 'event log: started' ($started.Count -ge 1 -and $started[0].Message -match '^Goatgan Repo started, listening on .*:8081 \(configuration ') "$($started[0].Message)"

# ---- folder permissions ----
$pwFile = Join-Path $base 'data\setup.code'
Wait-Until { Test-Path $pwFile } 10 | Out-Null
Check "ACL protected (no inherited Users access): $base" (Get-Acl $base).AreAccessRulesProtected
# The folder's entries must reach what is inside, files included.
foreach ($dir in @($base, (Join-Path $base 'goatgan.yaml'), (Join-Path $base 'data'), $pwFile)) {
    $acl = Get-Acl $dir
    $ids = @($acl.Access | ForEach-Object { $_.IdentityReference.Value } | Sort-Object -Unique)
    Log ("icacls " + (icacls $dir | Out-String).TrimEnd())
    $sids = @($acl.Access | ForEach-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value } | Sort-Object -Unique)
    $allowed = @('S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-2895655817-2569637246-3997756895-2969527587-1852112680')
    $extra = @($sids | Where-Object { $allowed -notcontains $_ })
    Check "ACL only SYSTEM, Administrators, NT SERVICE\Goatgan: $dir" ($extra.Count -eq 0 -and $sids.Count -eq 3) ($ids -join ', ')
    $svc = $acl.Access | Where-Object { $_.IdentityReference.Value -eq 'NT SERVICE\Goatgan' }
    Check "service account can modify: $dir" ($null -ne $svc -and ($svc.FileSystemRights -band [Security.AccessControl.FileSystemRights]::Modify) -eq [Security.AccessControl.FileSystemRights]::Modify) "$($svc.FileSystemRights)"
}
Check 'setup.code written' (Test-Path $pwFile)
Check 'log file written' (@(Get-ChildItem (Join-Path $base 'logs') -Filter 'goatgan.log*').Count -ge 1)

# ---- recovery settings ----
$qf = sc.exe qfailure Goatgan | Out-String
Log $qf.TrimEnd()
# SERVICE_FAILURE_ACTIONS as stored by the SCM: reset period at 0, action count
# at 12, then (type, delay) pairs from 20; type 1 is restart. sc.exe output is localized.
$fa = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Goatgan').FailureActions
$acts = @(for ($i = 0; $i -lt [BitConverter]::ToUInt32($fa, 12); $i++) { '{0}:{1}' -f [BitConverter]::ToUInt32($fa, 20 + 8 * $i), [BitConverter]::ToUInt32($fa, 24 + 8 * $i) })
Check 'recovery: reset 86400, restart 5000/5000/60000' (([BitConverter]::ToUInt32($fa, 0) -eq 86400) -and (($acts -join ',') -eq '1:5000,1:5000,1:60000')) ("reset=" + [BitConverter]::ToUInt32($fa, 0) + " actions=" + ($acts -join ','))
$qff = sc.exe qfailureflag Goatgan | Out-String
Check 'recovery on non-crash failures' ($qff -match 'TRUE')
$pre = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Goatgan' -ErrorAction SilentlyContinue).PreshutdownTimeout
Check 'preshutdown timeout 45000 ms' ($pre -eq 45000) "$pre"

# ---- stop while an upload is in flight ----
# The first administrator, made the way the console makes it: with the one-time setup code.
$password = 'check-' + [guid]::NewGuid().ToString('N')
$setupBody = @{ setupCode = (Get-Content $pwFile -Raw).Trim(); username = 'admin'; password = $password } | ConvertTo-Json
$setup = Invoke-WebRequest -UseBasicParsing -Method Post -Uri 'http://127.0.0.1:8081/api/setup' -ContentType 'application/json' -Headers @{ 'X-Requested-With' = 'goatgan' } -Body $setupBody
Check 'first administrator created with setup.code' ($setup.StatusCode -eq 201) "$($setup.StatusCode)"
Check 'setup.code removed once used' (-not (Test-Path $pwFile))
$work = Join-Path $env:TEMP "goatgan-check-$PID"
New-Item -ItemType Directory -Force $work | Out-Null
$payload = Join-Path $work 'payload.bin'
$bytes = New-Object byte[] (6MB)
(New-Object Random 42).NextBytes($bytes)
[IO.File]::WriteAllBytes($payload, $bytes)
$netrc = Join-Path $work 'netrc'
Set-Content -Path $netrc -Value "machine 127.0.0.1 login admin password $password" -Encoding ascii
$url = 'http://127.0.0.1:8081/repository/maven-releases/com/example/check/1.0/check-1.0.jar'
$curlOut = Join-Path $work 'curl.txt'
# About 20 seconds at 300 KB/s, well inside shutdownTimeout (30 s).
$curl = Start-Process -FilePath curl.exe -PassThru -NoNewWindow -RedirectStandardOutput $curlOut `
    -ArgumentList @('-s', '-o', 'NUL', '-w', '%{http_code}', '--netrc-file', "`"$netrc`"", '--limit-rate', '300k', '-T', "`"$payload`"", $url)
Start-Sleep -Seconds 4
Check 'upload still running when stop is requested' (-not $curl.HasExited)
$stopWatch = [Diagnostics.Stopwatch]::StartNew()
$stopJob = Start-Job { & $using:bin service stop 2>&1 | Out-String }
Start-Sleep -Seconds 2
Check 'stop pending while draining' ((sc.exe query Goatgan | Out-String) -match 'STOP_PENDING')
Check 'new requests refused while draining' ((Health) -like 'error*')
$curl.WaitForExit()
$code = (Get-Content $curlOut -Raw).Trim()
Check 'in-flight upload completed' ($code -in @('200', '201', '204')) "http=$code after $([int]$stopWatch.Elapsed.TotalSeconds)s"
$stopOut = Receive-Job $stopJob -Wait
Remove-Job $stopJob
Log $stopOut.TrimEnd()
Check 'service stopped' (Wait-Until { (Service-State) -eq 'Stopped' } 60) (Service-State)
$stopped = @(Goatgan-Events $since | Where-Object Id -eq 2)
Check 'event log: stopped' ($stopped.Count -ge 1 -and $stopped[-1].Message -eq 'Goatgan Repo stopped') "$($stopped[-1].Message)"

sc.exe start Goatgan | Out-Null
Check 'restarted' (Wait-Until { (Health) -eq 'ok' } 60) (Health)
$got = Join-Path $work 'got.bin'
curl.exe -s -o "$got" --netrc-file "$netrc" $url
$same = (Test-Path $got) -and ((Get-FileHash $got).Hash -eq (Get-FileHash $payload).Hash)
Check 'uploaded file intact after restart' $same

# ---- recovery after a crash ----
$pid1 = Service-Pid
Stop-Process -Id $pid1 -Force
Check 'restarted after crash (recovery)' (Wait-Until { (Service-Pid) -ne 0 -and (Service-Pid) -ne $pid1 -and (Health) -eq 'ok' } 45) "pid $pid1 -> $(Service-Pid)"

# ---- failed start: port in use ----
sc.exe stop Goatgan | Out-Null
Wait-Until { (Service-State) -eq 'Stopped' } 60 | Out-Null
$failSince = Get-Date
$blocker = New-Object Net.Sockets.TcpListener([Net.IPAddress]::Any, 8081)
$blocker.Start()
sc.exe start Goatgan | Out-Null
$sawError = Wait-Until { @(Goatgan-Events $failSince | Where-Object Id -eq 3).Count -ge 1 } 30
$blocker.Stop()
$failed = @(Goatgan-Events $failSince | Where-Object Id -eq 3)
Check 'event log: fatal error' ($sawError -and $failed[0].Level -eq 2 -and $failed[0].Message -match 'cannot listen on') "$($failed[0].Message)"
Check 'restarted after failed start (recovery)' (Wait-Until { (Health) -eq 'ok' } 90) (Health)

Log 'events written during the check (read before uninstall removes the source):'
foreach ($e in Goatgan-Events $since) { Log ("  {0} id={1} {2}: {3}" -f $e.TimeCreated.ToString('HH:mm:ss'), $e.Id, $e.LevelDisplayName, $e.Message) }

# ---- uninstall keeps configuration and data ----
$out = & $bin service uninstall 2>&1 | Out-String
Log $out.TrimEnd()
Check 'uninstall exit code' ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE"
Check 'service removed' ((Service-State) -eq 'Missing')
Check 'sc query reports 1060' ((sc.exe query Goatgan | Out-String) -match '1060')
Check 'event source removed' (-not (Test-Path 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\Goatgan'))
Check 'configuration kept' (Test-Path (Join-Path $base 'goatgan.yaml'))
Check 'data kept' ((Test-Path (Join-Path $base 'data\goatgan.db')) -or @(Get-ChildItem (Join-Path $base 'data')).Count -gt 0)

# ---- cleanup ----
Remove-Item -Recurse -Force $work
# The service process can hold the exe for a moment after it reports Stopped.
Wait-Until { try { Remove-Item -Recurse -Force $installDir; $true } catch { $false } } 30 | Out-Null
if (-not $KeepData) { Remove-Item -Recurse -Force $base; Log "removed $base" }
Log "failures: $script:failures"
exit $script:failures
