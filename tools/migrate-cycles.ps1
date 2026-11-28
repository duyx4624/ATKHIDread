#Requires -Version 5.1
<#
  把旧版 cycles.csv 迁移到新格式，或把某条已归档周期接成"进行中"。

  用法（先跑 -DryRun 看要改什么）：
    pwsh tools\migrate-cycles.ps1 -DryRun
    pwsh tools\migrate-cycles.ps1 -Mode fill      # 给旧行补第 13 列 online_s（安全，可重复跑）
    pwsh tools\migrate-cycles.ps1 -Mode adopt     # 把最后一条周期接成当前周期（会改 cycle-state.json）

  参数：
    -DataDir <路径>  数据目录，默认自动找 ./data 或 C:\Apps\myapp\hidread\data
    -CycleId <n>     adopt 时指定 cycle_id，缺省取最大 id
    -DryRun          只打印，不写文件
    -Force           服务在跑时也强行执行（不推荐）

  注意：adopt 会把那条记录从 cycles.csv 移进 cycle-state.json，
        它的 end_level 被丢弃（等下次插线才重新记终点），
        所以历史统计里会少一条、当前周期多一条。
#>
[CmdletBinding()]
param(
    [string]$DataDir = '',
    [ValidateSet('fill', 'adopt')]
    [string]$Mode = 'fill',
    [int]$CycleId = 0,
    [switch]$DryRun,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

function Resolve-DataDir {
    param([string]$Hint)
    $cands = @()
    if ($Hint) { $cands += $Hint }
    $cands += (Join-Path $PSScriptRoot '..\data')
    $cands += (Join-Path $PSScriptRoot 'data')
    $cands += 'C:\Apps\myapp\hidread\data'
    foreach ($c in $cands) {
        $p = [IO.Path]::GetFullPath($c)
        if (Test-Path (Join-Path $p 'cycles.csv')) { return $p }
    }
    throw '找不到 cycles.csv，请用 -DataDir 指定数据目录'
}

function Get-OnlineSeconds {
    param([int64]$Start, [int64]$End, $Spans)
    if ($End -le $Start) { return 0 }
    $sum = 0
    foreach ($sp in $Spans) {
        $a = [Math]::Max([int64]$sp[0], $Start)
        $b = [Math]::Min([int64]$sp[1], $End)
        if ($b -gt $a) { $sum += ($b - $a) }
    }
    return [int64]$sum
}

function Format-Dur {
    param([int64]$Seconds)
    $s = [Math]::Max([int64]0, $Seconds)
    if ($s -ge 86400) { return ('{0}d{1:00}h' -f [int]($s / 86400), [int](($s % 86400) / 3600)) }
    if ($s -ge 3600) { return ('{0}h{1:00}m' -f [int]($s / 3600), [int](($s % 3600) / 60)) }
    if ($s -ge 60) { return ('{0}m' -f [int]($s / 60)) }
    return ('{0}s' -f $s)
}

# ---------- 前置检查 ----------
$dir = Resolve-DataDir $DataDir
$cyclesPath = Join-Path $dir 'cycles.csv'
$sessionsPath = Join-Path $dir 'sessions.csv'
$statePath = Join-Path $dir 'cycle-state.json'

Write-Host "数据目录：$dir" -ForegroundColor Cyan
Write-Host "模式：$Mode$(if ($DryRun) { '（DryRun，不写文件）' } else { '' })" -ForegroundColor Cyan
Write-Host ''

$running = Get-Process hidread -ErrorAction SilentlyContinue
if ($running -and -not $Force -and -not $DryRun) {
    throw "hidread 正在运行（PID $($running.Id -join ',')），请先从托盘退出再迁移，否则状态会被覆盖。加 -Force 可跳过此检查。"
}

# ---------- 读 CSV ----------
$lines = @(Get-Content -Path $cyclesPath -Encoding UTF8 | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
if ($lines.Count -lt 1) { throw 'cycles.csv 是空的' }
# cycles.csv 由程序追加写入，通常**没有表头**；测试或手工建的文件才可能带一行。
# 判据是首字段能否当数字，而不是看第一行长什么样。
$hasHeader = (($lines[0] -split ',')[0].Trim()) -notmatch '^\d+$'
$header = if ($hasHeader) { $lines[0] } else { $null }
$rows = New-Object System.Collections.ArrayList
$startIdx = if ($hasHeader) { 1 } else { 0 }
for ($i = $startIdx; $i -lt $lines.Count; $i++) {
    [void]$rows.Add(@($lines[$i] -split ','))
}
Write-Host ("cycles.csv：{0} 条记录{1}" -f $rows.Count, $(if ($hasHeader) { '（含表头）' } else { '（无表头）' }))

$spans = New-Object System.Collections.ArrayList
if (Test-Path $sessionsPath) {
    foreach ($line in (Get-Content -Path $sessionsPath -Encoding UTF8 | Select-Object -Skip 1)) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        $c = $line -split ','
        if ($c.Count -lt 5) { continue }
        $s = [int64]0; $e = [int64]0
        if ([int64]::TryParse($c[2], [ref]$s) -and [int64]::TryParse($c[4], [ref]$e) -and $e -gt $s) {
            [void]$spans.Add(@($s, $e))
        }
    }
}
Write-Host ("sessions.csv：{0} 个在线区间（用于补算 online_s）" -f $spans.Count)
Write-Host ''

# ---------- 计算每条记录的 online_s ----------
$plan = New-Object System.Collections.ArrayList
for ($i = 0; $i -lt $rows.Count; $i++) {
    $r = $rows[$i]
    $colCount = $r.Count
    $startUnix = [int64]0; $endUnix = [int64]0
    $ok = ([int64]::TryParse($r[2], [ref]$startUnix) -and [int64]::TryParse($r[5], [ref]$endUnix))
    $online = if ($ok) { Get-OnlineSeconds $startUnix $endUnix $spans } else { [int64]0 }
    [void]$plan.Add([pscustomobject]@{
            Index     = $i
            Row       = $r
            Id        = $r[0]
            Cols      = $colCount
            Online    = $online
            Duration  = if ($r.Count -gt 7) { [int64]$r[7] } else { [int64]0 }
            Quality   = if ($r.Count -gt 10) { $r[10] } else { '?' }
            NeedsFill = ($colCount -lt 13)
        })
}

Write-Host '记录一览：'
$plan | ForEach-Object {
    $flag = if ($_.NeedsFill) { '待补 online_s' } else { '已是新格式' }
    Write-Host ('  #{0}  {1}  {2}  {3}' -f $_.Id, (Format-Dur $_.Duration), $_.Quality, $flag)
}
Write-Host ''

# ---------- 执行 ----------
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$backupDir = Join-Path $dir ("backup-$stamp")

if (-not $DryRun) {
    New-Item -ItemType Directory -Path $backupDir -Force | Out-Null
    Copy-Item $cyclesPath (Join-Path $backupDir 'cycles.csv') -Force
    if (Test-Path $statePath) { Copy-Item $statePath (Join-Path $backupDir 'cycle-state.json') -Force }
    Write-Host "已备份到 $backupDir" -ForegroundColor DarkGray
}

if ($Mode -eq 'fill') {
    $filled = 0
    foreach ($p in $plan) {
        if (-not $p.NeedsFill) { continue }
        $idx = $p.Index
        if ($idx -lt 0 -or $idx -ge $rows.Count) { continue }
        $rows[$idx] = @($p.Row) + @([string]$p.Online)
        $filled++
        Write-Host ("  补齐 #$($p.Id)：online_s=$($p.Online)（$(Format-Dur $p.Online)）")
    }
    if ($filled -eq 0) {
        Write-Host '没有需要补齐的记录。' -ForegroundColor Yellow
    } elseif (-not $DryRun) {
        $out = @()
        if ($header) { $out += $header }
        $out += ($rows | ForEach-Object { ($_ -join ',') })
        Set-Content -Path $cyclesPath -Value $out -Encoding UTF8
        Write-Host "已写回 cycles.csv（$filled 条）" -ForegroundColor Green
    }
}
elseif ($Mode -eq 'adopt') {
    $target = if ($CycleId -gt 0) {
        $plan | Where-Object { [int]$_.Id -eq $CycleId } | Select-Object -First 1
    } else {
        $plan | Sort-Object { [int]$_.Id } | Select-Object -Last 1
    }
    if (-not $target) { throw "没找到要接续的周期（CycleId=$CycleId）" }

    $maxId = ($plan | ForEach-Object { [int]$_.Id } | Measure-Object -Maximum).Maximum
    $newId = [int]$maxId + 1
    $r = $target.Row
    $quality = if ($r[10] -eq 'charged_estimated') { 'estimated' } else { $r[10] }
    $nowUnix = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()

    $state = [ordered]@{
        id              = $newId
        start_at        = $r[1]
        start_unix      = [int64]$r[2]
        start_level     = [int]$r[3]
        quality         = $quality
        offline_s       = [int64]$r[8]
        online_s        = [int64]$target.Online
        charge_min      = [int64]$r[9]
        last_seen_unix  = [int64]$nowUnix
    }

    Write-Host ''
    Write-Host ("将接续 #{0}：{1} 起，原时长 {2}，质量 {3} → 新周期 id {4}" -f `
            $target.Id, $r[1], (Format-Dur $target.Duration), $quality, $newId)
    Write-Host ("  补算的在线时长：$(Format-Dur $target.Online)（来自 sessions.csv）")
    Write-Host '  该行会从 cycles.csv 移除，end_level 丢弃，等下次插线才重新记终点。' -ForegroundColor Yellow
    if (Test-Path $statePath) {
        Write-Host '  当前进行中的周期会被这条覆盖（原 state 已备份）。' -ForegroundColor Yellow
    }

    if (-not $DryRun) {
        $idx = $target.Index
        if ($idx -ge 0 -and $idx -lt $rows.Count) { $rows.RemoveAt($idx) }
        $out = @()
        if ($header) { $out += $header }
        $out += ($rows | ForEach-Object { ($_ -join ',') })
        Set-Content -Path $cyclesPath -Value $out -Encoding UTF8
        ($state | ConvertTo-Json) | Set-Content -Path $statePath -Encoding UTF8
        Write-Host "已写入 cycle-state.json，并从 cycles.csv 移除 #$($target.Id)" -ForegroundColor Green
        Write-Host '启动服务后，卡片会接着这条周期继续计时。' -ForegroundColor Green
    }
}

if ($DryRun) {
    Write-Host ''
    Write-Host 'DryRun：以上改动均未落盘。去掉 -DryRun 再跑一次。' -ForegroundColor Yellow
} elseif (Test-Path $backupDir) {
    Write-Host ''
    Write-Host "如需回滚，把 $backupDir 里的文件复制回 $dir 即可。" -ForegroundColor DarkGray
}
