#Requires -Version 5.1
<#
  把旧版 cycles.csv 迁移到新格式，或把某条已归档周期接成"进行中"。

  用法（先跑 -DryRun 看要改什么）：
    pwsh tools\migrate-cycles.ps1 -DryRun
    pwsh tools\migrate-cycles.ps1 -Mode fill                 # 给旧行补第 13 列 online_s（安全，可重复跑）
    pwsh tools\migrate-cycles.ps1 -Mode fill -Recompute      # 连已有 online_s 一起按 sessions.csv 重算
    pwsh tools\migrate-cycles.ps1 -Mode adopt                # 把最后一条**放电**周期接成当前周期
    pwsh tools\migrate-cycles.ps1 -Mode adopt -CycleId 12    # 指定 id（充电行会被拒绝）

  参数：
    -DataDir <路径>  数据目录。**显式传参时只认这个目录**：里面没有 cycles.csv 就立刻退出，
                     不会再去猜别的账本（以前会静默回退，容易改到真实数据）
    -CycleId <n>     adopt 时指定 cycle_id，缺省取最大的放电周期
    -Recompute       fill 时连已有 13 列的记录也重算 online_s（修正之前写错的数）
    -ReplaceCurrent  cycle-state.json 里已有进行中周期时，允许 adopt 覆盖它
    -DryRun          只打印，不写文件
    -Force           服务在跑时也强行执行（不推荐）

  注意：adopt 会把那条记录从 cycles.csv 移进 cycle-state.json，
        它的 end_level 被丢弃（等下次插线才重新记终点），
        所以历史统计里会少一条、当前周期多一条。
        充电周期（第 14 列 kind=charge）不能被 adopt：Rust 侧从 start_unix 恢复的
        顶层周期一律按放电处理，把充电行接进去等于把充电历史改写成放电。
#>
[CmdletBinding()]
param(
    [string]$DataDir = '',
    [ValidateSet('fill', 'adopt')]
    [string]$Mode = 'fill',
    [int]$CycleId = 0,
    [switch]$Recompute,
    [switch]$ReplaceCurrent,
    [switch]$DryRun,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

function Resolve-DataDir {
    param([string]$Hint)
    # 显式指定时只认这一个目录：回退到别的账本会把"空目录 / 拼错的路径"
    # 变成"悄悄改写另一处真实数据"（审查 P1-04）
    if ($Hint) {
        $p = [IO.Path]::GetFullPath($Hint)
        if (-not (Test-Path (Join-Path $p 'cycles.csv'))) {
            throw "指定的数据目录里没有 cycles.csv：$p`n显式传 -DataDir 时只认该目录，不会回退到其他账本。"
        }
        return $p
    }
    foreach ($c in @((Join-Path $PSScriptRoot '..\data'), (Join-Path $PSScriptRoot 'data'), 'C:\Apps\myapp\hidread\data')) {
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
    # sessions.csv 由程序追加写入，通常没有表头。旧代码无条件 `Select-Object -Skip 1`，
    # 会把第一条会话（也就是最老那个周期对应的在线时长）直接丢掉（审查 P2-11）。
    # 判据与 cycles.csv 一致：首字段能不能当数字。
    $sessionLines = @(Get-Content -Path $sessionsPath -Encoding UTF8 | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    $sessHasHeader = $sessionLines.Count -gt 0 -and ((($sessionLines[0] -split ',')[0].Trim()) -notmatch '^\d+$')
    $sessionRows = if ($sessHasHeader) { $sessionLines | Select-Object -Skip 1 } else { $sessionLines }
    foreach ($line in $sessionRows) {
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
    if (-not $_.NeedsFill -and $Recompute) { $flag = '待重算 online_s' }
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

# 写盘统一用"不带 BOM 的 UTF-8"：Windows PowerShell 5.1 的
# `Set-Content -Encoding UTF8` 会给文件加 BOM，而 Rust 侧直接把文本交给
# serde_json，BOM 会让整个快照解析失败并被静默忽略（审查 P1-05）。
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

if ($Mode -eq 'fill') {
    $filled = 0
    foreach ($p in $plan) {
        $needFill = $p.NeedsFill
        # -Recompute：已有 13 列的记录也按 sessions.csv 重算，
        # 用来修正之前写错的 online_s（普通重跑只补列，不会纠正错值）
        if (-not ($needFill -or $Recompute)) { continue }
        $idx = $p.Index
        if ($idx -lt 0 -or $idx -ge $rows.Count) { continue }
        if ($needFill) {
            $rows[$idx] = @($p.Row) + @([string]$p.Online)
            Write-Host ("  补齐 #$($p.Id)：online_s=$($p.Online)（$(Format-Dur $p.Online)）")
        } else {
            $old = [int64]0
            [void][int64]::TryParse([string]$p.Row[12], [ref]$old)
            if ($old -eq $p.Online) { continue }
            $row = @($p.Row)
            $row[12] = [string]$p.Online
            $rows[$idx] = $row
            Write-Host ("  重算 #$($p.Id)：online_s $old → $($p.Online)（$(Format-Dur $p.Online)）")
        }
        $filled++
    }
    if ($filled -eq 0) {
        Write-Host '没有需要补齐/重算的记录。' -ForegroundColor Yellow
    } elseif (-not $DryRun) {
        $out = @()
        if ($header) { $out += $header }
        $out += ($rows | ForEach-Object { ($_ -join ',') })
        [IO.File]::WriteAllLines($cyclesPath, $out, $utf8NoBom)
        Write-Host "已写回 cycles.csv（$filled 条）" -ForegroundColor Green
    }
}
elseif ($Mode -eq 'adopt') {
    # 第 14 列 kind 决定这条记录是放电还是充电。旧代码不看它，
    # 于是"取最大 id"有可能选中充电行，随后把充电历史从 CSV 移走、
    # 又按放电恢复进状态文件（审查 P1-05）。
    $kindOf = { param($row) if ($row.Count -ge 14 -and $row[13]) { $row[13] } else { 'discharge' } }
    $discharges = @($plan | Where-Object { (& $kindOf $_.Row) -ne 'charge' })

    $target = if ($CycleId -gt 0) {
        $hit = $plan | Where-Object { [int]$_.Id -eq $CycleId } | Select-Object -First 1
        if ($hit -and (& $kindOf $hit.Row) -eq 'charge') {
            throw "#$CycleId 是充电周期（kind=charge），不能接成放电周期：Rust 侧恢复的顶层周期一律按放电处理，接进去会把充电历史改写成放电。"
        }
        $hit
    } else {
        $discharges | Sort-Object { [int]$_.Id } | Select-Object -Last 1
    }
    if (-not $target) { throw "没找到要接续的放电周期（CycleId=$CycleId）" }

    # 覆盖进行中的状态是破坏性操作：必须显式声明。
    # 进行中的周期可能是放电（id）也可能是**只充电**（charge_id）——
    # 只看 id 会漏掉"正在充电、还没开始放电"的快照。
    # 0.2.9 之前的快照没有 charge_id，只有 charge_started_unix / charge_start_unix，
    # 运行时依然能把它恢复成充电周期，所以这里也要一并识别。
    if (Test-Path $statePath) {
        $cur = $null
        try { $cur = Get-Content $statePath -Raw -Encoding UTF8 | ConvertFrom-Json } catch { $cur = $null }
        if ($null -ne $cur) {
            $curId = [int64]0
            $curChargeId = [int64]0
            $legacyCharge = [int64]0
            if ($null -ne $cur.id) { [void][int64]::TryParse([string]$cur.id, [ref]$curId) }
            if ($null -ne $cur.charge_id) { [void][int64]::TryParse([string]$cur.charge_id, [ref]$curChargeId) }
            foreach ($k in @('charge_start_unix', 'charge_started_unix')) {
                if ($null -ne $cur.$k) {
                    $ts = [int64]0
                    if ([int64]::TryParse([string]$cur.$k, [ref]$ts) -and $ts -gt 0) { $legacyCharge = $ts }
                }
            }
            if (($curId -gt 0 -or $curChargeId -gt 0 -or $legacyCharge -gt 0) -and -not $ReplaceCurrent) {
                $names = @()
                if ($curId -gt 0) { $names += "放电 #$curId" }
                if ($curChargeId -gt 0) { $names += "充电 #$curChargeId" }
                if ($legacyCharge -gt 0) { $names += '充电（旧格式快照）' }
                throw ("cycle-state.json 里已有进行中的周期（" + ($names -join '、') + "），adopt 会覆盖它。确认要替换请加 -ReplaceCurrent。")
            }
        }
    }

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
        [IO.File]::WriteAllLines($cyclesPath, $out, $utf8NoBom)
        # 先写临时文件并回读确认能被 JSON 解析，再替换正式文件
        $tmp = "$statePath.tmp"
        [IO.File]::WriteAllText($tmp, ($state | ConvertTo-Json), $utf8NoBom)
        $parsed = Get-Content $tmp -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($null -eq $parsed.id) { throw "新状态文件校验失败，未替换 $statePath" }
        Move-Item -Path $tmp -Destination $statePath -Force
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
