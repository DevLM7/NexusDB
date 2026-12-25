$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath (Join-Path $PSScriptRoot '..')


$exe = (Resolve-Path '.\target\release\nexus.exe').Path
$testDir = ".nexus/check-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $testDir | Out-Null
$db = "$testDir/main.nexus"
$backup = "$testDir/backup.nexus"
$restored = "$testDir/restored.nexus"

$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
$listener.Start()
$port = $listener.LocalEndpoint.Port
$listener.Stop()

$previousBind = $env:NEXUS_BIND
$previousAddress = $env:NEXUS_ADDRESS
$env:NEXUS_BIND = "127.0.0.1:$port"
$env:NEXUS_ADDRESS = $env:NEXUS_BIND
$server = $null

function Invoke-Nexus {
    & $exe @args
    if ($LASTEXITCODE -ne 0) { throw "NexusDB command failed with exit code $LASTEXITCODE" }
}

function Start-NexusTestServer($file) {
    Start-Process -FilePath $exe -ArgumentList 'server','start',$file `
        -WorkingDirectory (Get-Location).Path -WindowStyle Hidden -PassThru `
        -RedirectStandardOutput "$testDir/server.stdout.log" `
        -RedirectStandardError "$testDir/server.stderr.log"
}

function Wait-NexusReady {
    for ($i = 0; $i -lt 30; $i++) {
        if ($server.HasExited) { break }
        $probe = [Net.Sockets.TcpClient]::new()
        try {
            $probe.Connect('127.0.0.1', $port)
            return
        } catch [Net.Sockets.SocketException] {
            Start-Sleep -Milliseconds 200
        } finally {
            $probe.Dispose()
        }
    }
    Get-Content "$testDir/server.stderr.log"
    throw 'The test server did not start'
}

function Stop-NexusTestServer {
    if ($server -and -not $server.HasExited) {
        Stop-Process -InputObject $server
        if (-not $server.WaitForExit(5000)) { throw 'The test server did not stop' }
    }
}

function Assert-NexusBalances {
    $json = (Invoke-Nexus query 'SELECT id, balance FROM nexus_check ORDER BY id' json) -join "`n"
    $result = ConvertFrom-Json -InputObject $json
    if ($result.rows.Count -ne 2 `
        -or $result.rows[0][0].Integer -ne '1' `
        -or $result.rows[0][1].Integer -ne '100' `
        -or $result.rows[1][0].Integer -ne '2' `
        -or $result.rows[1][1].Integer -ne '75') {
        throw "Unexpected rows: $json"
    }
    Invoke-Nexus query 'SELECT * FROM nexus_check ORDER BY id'
}

try {
    $server = Start-NexusTestServer $db
    Wait-NexusReady
    Write-Host "`n1. Connectivity, schema, and inserts"
    Invoke-Nexus query 'SELECT 42 AS answer'
    Invoke-Nexus query 'CREATE TABLE nexus_check (id BIGINT PRIMARY KEY, owner TEXT NOT NULL, balance INTEGER CHECK (balance >= 0))'
    Invoke-Nexus query "INSERT INTO nexus_check VALUES (1, 'Asha', 100), (2, 'Leena', 50)"
    Invoke-Nexus query 'SHOW TABLES'
    Invoke-Nexus query 'DESCRIBE nexus_check'
    Write-Host "`n2. Secondary index and query plan"
    Invoke-Nexus query 'CREATE INDEX nexus_check_owner ON nexus_check(owner)'
    $plan = (Invoke-Nexus query "EXPLAIN ANALYZE SELECT * FROM nexus_check WHERE owner = 'Leena'" json) -join "`n"
    if ($plan -notmatch 'Index Scan using nexus_check_owner' -or $plan -notmatch 'Actual rows 1') {
        throw "Unexpected query plan: $plan"
    }
    $plan
    Write-Host "`n3. Transaction rollback and commit"
    @(
        'BEGIN;'
        'UPDATE nexus_check SET balance = 999 WHERE id = 1;'
        'SELECT balance FROM nexus_check WHERE id = 1;'
        'ROLLBACK;'
        'BEGIN;'
        'UPDATE nexus_check SET balance = balance + 25 WHERE id = 2;'
        'COMMIT;'
        '.quit'
    ) | & $exe connect
    if ($LASTEXITCODE -ne 0) { throw "NexusDB transaction session failed" }
    Assert-NexusBalances
    Write-Host "`n4. Constraint rejection"
    & {
        $ErrorActionPreference = 'Continue'
        $errorOutput = & $exe query "INSERT INTO nexus_check VALUES (3, 'Invalid', -1)" 2>&1
        if ($LASTEXITCODE -eq 0 -or ($errorOutput -join "`n") -notmatch '23000') {
            throw "Expected constraint error 23000. Got: $errorOutput"
        }
        $errorOutput | ForEach-Object { $_.ToString() }
    }
    Write-Host "`n5. Crash recovery"
    # Intentionally stop only the test server before issuing a checkpoint.
    Stop-NexusTestServer
    $server = Start-NexusTestServer $db
    Wait-NexusReady
    Assert-NexusBalances
    Write-Host "`n6. Storage inspection, backup, and restore"
    Invoke-Nexus query 'CHECKPOINT'
    Stop-NexusTestServer
    Invoke-Nexus storage inspect $db
    Invoke-Nexus index validate $db
    Invoke-Nexus backup create $db $backup
    Invoke-Nexus backup verify $backup
    Invoke-Nexus backup restore $backup $restored
    $server = Start-NexusTestServer $restored
    Wait-NexusReady
    Assert-NexusBalances
    Stop-NexusTestServer
    Write-Host "`n7. Benchmark with 2,000 records"
    Invoke-Nexus benchmark run "$testDir/benchmark.nexus" 2000
    Write-Host "`nPASS. Test files and server logs are in $testDir"
} finally {
    Stop-NexusTestServer
    $env:NEXUS_BIND = $previousBind
    $env:NEXUS_ADDRESS = $previousAddress
}
