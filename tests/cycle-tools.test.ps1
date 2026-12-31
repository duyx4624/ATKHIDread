#Requires -Version 7.0
$ErrorActionPreference = 'Stop'
$tool = Join-Path $PSScriptRoot '../tools/migrations/migrate-cycles.ps1'
$backfill = Join-Path $PSScriptRoot '../tools/migrations/backfill-charges.ps1'
$dir = Join-Path ([IO.Path]::GetTempPath()) ("hidread-tools-" + [guid]::NewGuid())
$csv = Join-Path $dir 'cycles.csv'
$json = Join-Path $dir 'cycle-state.json'
function Assert-Result($ok, $message) { if (!$ok) { throw $message } }
function Assert-Rejected([scriptblock]$action) {
    try { & $action } catch { return }
    throw 'Expected rejection'
}
[void][IO.Directory]::CreateDirectory($dir)
try {
    $old = '{"charge_started_unix":100,"last_seen_unix":101}'
    [IO.File]::WriteAllText($json, $old)
    & $tool -DataDir $dir -Mode state -DryRun
    Assert-Result ([IO.File]::ReadAllText($json) -ceq $old) 'state preview'
    & $tool -DataDir $dir -Mode state -Force
    $state = Get-Content $json -Raw | ConvertFrom-Json
    Assert-Result ($state.charge_id -eq 1 -and $state.last_wired -and $state.charge_start_unix -eq 100 -and
        !$state.PSObject.Properties['charge_started_unix'] -and $state.charge_quality -eq 'estimated' -and
        $null -eq $state.charge_start_level) 'state migration'
    $stamp = [IO.File]::GetLastWriteTimeUtc($json)
    & $tool -DataDir $dir -Mode state -Force
    Assert-Result ([IO.File]::GetLastWriteTimeUtc($json) -eq $stamp) 'state rewritten'
    $row = '2,x,100,80,y,500,50,400,0,0,partial,plugged_in'
    $header = 'cycle_id,start_at,start_unix,start_level,end_at,end_unix,end_level,duration_s,offline_s,charge_min,quality,note'
    $charge = '4,x,800,60,y,900,90,100,0,0,full,unplugged,100,charge'
    $second = $row.Replace('2,x','3,x') + ',301'
    $raw = "$header`r`n$row`r`n$second`n$charge"
    [IO.File]::WriteAllText($csv,$raw)
    Assert-Rejected { & $tool -DataDir $dir -Force }
    [IO.File]::WriteAllText("$dir/sessions.csv",'1,x,200,y,600,400,no_reply')
    & $tool -DataDir $dir -DryRun
    Assert-Result ([IO.File]::ReadAllText($csv) -ceq $raw) 'preview'
    & $tool -DataDir $dir -Force
    $expected = "$header,online_s,kind`r`n$row,300,discharge`r`n$second,discharge`n$charge"
    Assert-Result ([IO.File]::ReadAllText($csv) -ceq $expected) 'mixed rows'
    & $tool -DataDir $dir -Force
    Assert-Result (@(Get-ChildItem $dir -Directory).Count -eq 1) 'repeat backup'
    [IO.File]::WriteAllText($json,'{"charge_start_unix":901,"id":7,"start_unix":850}')
    & $tool -DataDir $dir -Mode state -Force
    $state = Get-Content $json -Raw | ConvertFrom-Json
    Assert-Result ($state.id -eq 7 -and $state.charge_id -eq 8) 'ID collision'
    [IO.File]::WriteAllText($json,'{"charge_started_unix":90,"charge_id":8}')
    Assert-Rejected { & $tool -DataDir $dir -Mode state -Force }
    foreach ($bad in $row.Replace('plugged_in','plug'), "$row,2,disch", "$row,2,discharge,x", $charge.Replace(',charge','')) {
        [IO.File]::WriteAllText($csv,$bad)
        Assert-Rejected { & $tool -DataDir $dir -Force }
        Assert-Result ([IO.File]::ReadAllText($csv) -ceq $bad) 'invalid input changed'
    }
    [IO.File]::WriteAllText($csv,$second)
    $active = '{"id":3,"start_unix":100,"charge_started_unix":null}'
    [IO.File]::WriteAllText($json,$active)
    Assert-Rejected { & $tool -DataDir $dir -Force }
    Assert-Result ([IO.File]::ReadAllText($csv) -ceq $second -and [IO.File]::ReadAllText($json) -ceq $active) 'ambiguous snapshot'
    [IO.File]::WriteAllText($csv,$charge)
    & $tool -DataDir $dir -Mode state -Force
    $state = Get-Content $json -Raw | ConvertFrom-Json
    Assert-Result ($state.id -eq 3 -and !$state.PSObject.Properties['charge_started_unix'] -and !$state.charge_id) 'discharge only'
    [IO.File]::WriteAllText($json,'{"id":8,"start_unix":900,"last_wired":false}')
    [void][IO.Directory]::CreateDirectory("$dir/records/2026/12")
    [IO.File]::WriteAllText("$dir/records/2026/12/history-2026-12-01.csv","x,100,80,0`nx,200,90,1`nx,700,100,0")
    [IO.File]::WriteAllText($csv,$second)
    Assert-Rejected { & $backfill -DataDir $dir -Force }
    & $tool -DataDir $dir -Force
    & $backfill -DataDir $dir -Force
    $rows = [IO.File]::ReadAllLines($csv)
    Assert-Result ($rows.Count -eq 2 -and ($rows -match ',charge$').Count -eq 1) 'charge backfill'
    foreach ($line in $rows) { Assert-Result (($line -split ',').Count -eq 14) 'column count' }
    & $tool -DataDir $dir -Mode adopt -ReplaceCurrent -Force
    Assert-Result ((Get-Content $json -Raw | ConvertFrom-Json).online_s -eq 301) 'adopt online'
    # PowerShell 的当前位置和进程工作目录各有一份同名账本。
    $saved = [Environment]::CurrentDirectory
    foreach ($root in "$dir/shell", "$dir/process") {
        [void][IO.Directory]::CreateDirectory("$root/data")
        [IO.File]::WriteAllText("$root/data/cycles.csv", $second)
    }
    Push-Location -LiteralPath "$dir/shell"
    try {
        [Environment]::CurrentDirectory = "$dir/process"
        & $tool -DataDir .\data -Mode fill -Force
        Assert-Result ([IO.File]::ReadAllText("$dir/shell/data/cycles.csv") -ceq "$second,discharge") 'relative directory'
        Assert-Result ([IO.File]::ReadAllText("$dir/process/data/cycles.csv") -ceq $second) 'wrong ledger changed'
        Assert-Rejected { & $backfill -DataDir .\data -Force }
        Assert-Result ([IO.File]::ReadAllText("$dir/shell/data/cycles.csv") -ceq "$second,discharge") 'missing records changed ledger'
        Copy-Item -LiteralPath "$dir/records" -Destination "$dir/shell/data" -Recurse
        & $backfill -DataDir .\data -DryRun
        Assert-Rejected { & $tool -DryRun }
    } finally {
        [Environment]::CurrentDirectory = $saved
        Pop-Location
    }
    Write-Host 'cycle tools passed'
} finally {
    if ((Resolve-Path -LiteralPath $dir).Path -eq $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
}
