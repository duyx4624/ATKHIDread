#Requires -Version 5.1
<#
  从 history-*.csv 的 wired 段回填充电周期，并把 cycles.csv 重排成连续顺序。
  只接受 14 列账本。旧账本先运行 migrate-cycles.ps1 -Mode fill。

  用法（先 -DryRun 看要写什么）：
    pwsh tools\migrations\backfill-charges.ps1 -DryRun
    pwsh tools\migrations\backfill-charges.ps1            # 需先退出 hidread：会改 cycle-state.json 的 id

  参数：
    -DataDir <路径>  数据目录。显式传参时只认该目录，缺 cycles.csv 立刻退出；
                     不传才去猜 ..\..\data / ..\data / C:\Apps\myapp\hidread\data
    -DryRun          只打印，不写文件
    -Force           跳过"服务在跑"检查。**只用于在数据副本上验证**：
                     对生产数据边跑边改会导致进行中周期撞号

  重排规则：
    - 所有周期按 start_unix 升序（相同则按 end_unix）排列，cycle_id 从 1 连续编号
    - cycle-state.json 里进行中的周期改成 N+1（充电周期 N+2），避免下次收尾撞号
    - 写前备份 cycles.csv 与 cycle-state.json

  回填规则：
    - 只认成对的 wired 段：第一拍 wired=1 为起点，其后第一拍 wired=0 为终点；
      仍在插线中的尾巴（没有终点）不写，避免造出半截记录
    - 段长 < cycle_debounce_min 的丢弃，与实时逻辑一致
    - 起点电量取插线前最后一次无线读数（插线瞬间读数会因端电压虚高）；没有就留空
    - 终点电量取拔线后第一拍无线读数
    - online_s 优先按 sessions.csv 的会话区间裁剪求和（与实时口径同源）；没有会话文件时
      才退回 history 的采样间隔（≤ 2×history_interval_s）
    - quality=backfill、note=history：列表里能一眼认出，也可以按行撤销
    - 起点与已有充电行相差 ≤ 60s 视为已回填，跳过（可重复跑）
#>
[CmdletBinding()]
param(
    [string]$DataDir = '',
    [switch]$DryRun,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

function Resolve-DataDir {
    param([string]$Hint)
    # 显式指定时只认这一个目录：静默回退会把"空目录 / 拼错的路径"变成
    # "改写另一处真实账本"（审查 P1-04）
    if ($Hint) {
        $p = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Hint)
        if (-not (Test-Path (Join-Path $p 'cycles.csv'))) {
            throw "指定的数据目录里没有 cycles.csv：$p`n显式传 -DataDir 时只认该目录，不会回退到其他账本。"
        }
        return $p
    }
    foreach ($c in @((Join-Path $PSScriptRoot '..\..\data'), (Join-Path $PSScriptRoot '..\data'), 'C:\Apps\myapp\hidread\data')) {
        $p = [IO.Path]::GetFullPath($c)
        if (Test-Path (Join-Path $p 'cycles.csv')) { return $p }
    }
    throw '找不到 cycles.csv，请用 -DataDir 指定数据目录'
}

function Format-Rfc3339 {
    param([long]$Unix)
    return [DateTimeOffset]::FromUnixTimeSeconds($Unix).ToLocalTime().ToString('yyyy-MM-ddTHH:mm:sszzz')
}

# ---------- 前置检查 ----------
$dir = Resolve-DataDir $DataDir
$cyclesPath = Join-Path $dir 'cycles.csv'
$statePath = Join-Path $dir 'cycle-state.json'

Write-Host "数据目录：$dir" -ForegroundColor Cyan
Write-Host "模式：$(if ($DryRun) { 'DryRun（只打印，不写文件）' } else { '写入并重排' })" -ForegroundColor Cyan
Write-Host ''

$running = Get-Process hidread -ErrorAction SilentlyContinue
if ($running -and -not $DryRun) {
    if (-not $Force) {
        throw "hidread 正在运行（PID $($running.Id -join ',')）。重排会改 cycle-state.json 里进行中周期的 id，请先从托盘退出再执行；只看结果请加 -DryRun。"
    }
    Write-Warning "跳过运行检查：只应在数据副本上这样测试。对生产数据边跑边改会让进行中周期与重排后的 id 撞号。"
}

# ---------- 参数：优先读 config.json ----------
$debounceMin = 5
$historyInterval = 300
$cfgPath = Join-Path (Split-Path $dir -Parent) 'config.json'
if (Test-Path $cfgPath) {
    $cfg = Get-Content $cfgPath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($null -ne $cfg.cycle_debounce_min) { $debounceMin = [int]$cfg.cycle_debounce_min }
    if ($null -ne $cfg.history_interval_s) { $historyInterval = [int]$cfg.history_interval_s }
}
Write-Host "防抖 ${debounceMin} min · 基线 ${historyInterval} s" -ForegroundColor DarkGray

# ---------- 读采样点 ----------
if (!(Test-Path -LiteralPath (Join-Path $dir 'records') -PathType Container)) {
    throw "缺少采样目录 $dir\records，请先迁移日文件或恢复采样备份"
}
# history-*.csv 没有表头（和 cycles.csv 一样是裸行），逐行切分更稳
$points = New-Object System.Collections.Generic.List[object]
foreach ($f in Get-ChildItem -Path (Join-Path $dir 'records/????/??/history-*.csv') -File | Sort-Object Name) {
    foreach ($line in [IO.File]::ReadAllLines($f.FullName, [Text.Encoding]::UTF8)) {
        if (-not $line.Trim()) { continue }
        $c = $line -split ','
        if ($c.Count -lt 4 -or $c[1] -notmatch '^\d+$') { continue }   # 跳过表头与坏行
        if ($c[2] -eq '') { $lv = $null } else { $lv = [int]$c[2] }
        $points.Add([pscustomobject]@{
            Ts    = [long]$c[1]
            Level = $lv
            Wired = ([int]$c[3] -eq 1)
        })
    }
}
if ($points.Count -eq 0) { throw 'history-*.csv 里没有可用采样点' }
$points = $points | Sort-Object Ts
Write-Host "采样点 $($points.Count) 个：$((Format-Rfc3339 $points[0].Ts)) → $((Format-Rfc3339 $points[-1].Ts))" -ForegroundColor DarkGray

# ---------- 切 wired 段 ----------
$segments = New-Object System.Collections.Generic.List[object]
$start = $null
$startLevel = $null
$lastUnwired = $null
$segTs = New-Object System.Collections.Generic.List[long]

foreach ($p in $points) {
    if ($p.Wired) {
        if ($null -eq $start) {
            $start = $p.Ts
            $startLevel = $lastUnwired   # 插线前最后一次无线读数
            $segTs = New-Object System.Collections.Generic.List[long]
        }
        $segTs.Add($p.Ts)
    } else {
        if ($null -ne $start) {
            $segTs.Add($p.Ts)            # 拔线后第一拍，作为终点
            $segments.Add([pscustomobject]@{
                Start      = $start
                End        = $p.Ts
                StartLevel = $startLevel
                EndLevel   = $p.Level
                Points     = $segTs
            })
            $start = $null
        }
        $lastUnwired = $p.Level
    }
}

# ---------- 读已有 CSV 行 ----------
$header = $null
$existing = New-Object System.Collections.Generic.List[object]
foreach ($line in [IO.File]::ReadAllLines($cyclesPath, [Text.Encoding]::UTF8)) {
    if (-not $line.Trim()) { continue }
    $p = $line -split ','
    if ($p.Count -ne 14) { throw 'cycles.csv 必须为 14 列，请检查残行或先用 migrate-cycles.ps1 -Mode fill 迁移' }
    if ($p[0] -ceq 'cycle_id') {
        if ($header -or $existing.Count -or $p[12] -cne 'online_s' -or $p[13] -cne 'kind') {
            throw 'cycles.csv 表头异常'
        }
        $header = $line
        continue
    }
    if ($p[0] -notmatch '^\d+$' -or $p[2] -notmatch '^-?\d+$' -or $p[5] -notmatch '^-?\d+$' -or
        [long]$p[5] -lt [long]$p[2] -or !$p[10].Trim() -or $p[13] -cnotin 'charge','discharge') {
        throw 'cycles.csv 周期字段异常，已停止回填'
    }
    foreach ($col in 7,8,9,12) {
        if ($p[$col] -notmatch '^\d+$' -or [long]$p[$col] -lt 0) { throw 'cycles.csv 时长字段异常' }
    }
    $existing.Add([pscustomobject]@{
        Fields = $p
        Start  = [long]$p[2]
        End    = [long]$p[5]
        Kind   = $p[13]
        OldId  = [long]$p[0]
    })
}
$existingChargeStarts = @($existing | Where-Object { $_.Kind -eq 'charge' } | ForEach-Object { $_.Start })

# ---------- 读会话台账（online_s 的首选来源） ----------
$sessions = New-Object System.Collections.Generic.List[object]
$sessionsPath = Join-Path $dir 'sessions.csv'
if (Test-Path $sessionsPath) {
    foreach ($line in [IO.File]::ReadAllLines($sessionsPath, [Text.Encoding]::UTF8)) {
        if (-not $line.Trim()) { continue }
        $c = $line -split ','
        if ($c.Count -lt 5 -or $c[0] -eq 'session_id') { continue }
        if ($c[2] -match '^\d+$' -and $c[4] -match '^\d+$') {
            $sessions.Add([pscustomobject]@{ Start = [long]$c[2]; End = [long]$c[4] })
        }
    }
}

# ---------- 生成待补的充电行 ----------
$newRows = New-Object System.Collections.Generic.List[object]
$skipped = 0

foreach ($seg in $segments) {
    $dur = $seg.End - $seg.Start
    if ($dur -lt $debounceMin * 60) { $skipped++; continue }

    $dup = $false
    foreach ($s in $existingChargeStarts) {
        if ([Math]::Abs($s - $seg.Start) -le 60) { $dup = $true; break }
    }
    if ($dup) { $skipped++; continue }

    if ($sessions.Count -gt 0) {
        # 会话区间裁剪到段内：服务停跑的空档不算在线，和实时 online_s 一致
        $online = 0
        foreach ($s in $sessions) {
            $x = [Math]::Max($s.Start, $seg.Start)
            $y = [Math]::Min($s.End, $seg.End)
            if ($y -gt $x) { $online += ($y - $x) }
        }
    } else {
        # 没有 sessions.csv 的旧数据目录才退回 history 采样间隔
        $online = 0
        for ($i = 1; $i -lt $seg.Points.Count; $i++) {
            $g = $seg.Points[$i] - $seg.Points[$i - 1]
            if ($g -gt 0 -and $g -le 2 * $historyInterval) { $online += $g }
        }
    }
    $sl = ''
    if ($null -ne $seg.StartLevel) { $sl = [string]$seg.StartLevel }
    $el = ''
    if ($null -ne $seg.EndLevel) { $el = [string]$seg.EndLevel }
    $newRows.Add([pscustomobject]@{
        Fields = @('0', (Format-Rfc3339 $seg.Start), [string]$seg.Start, $sl,
                   (Format-Rfc3339 $seg.End), [string]$seg.End, $el, [string]$dur,
                   '0', '0', 'backfill', 'history', [string]$online, 'charge')
        Start  = $seg.Start
        End    = $seg.End
        Kind   = 'charge'
        OldId  = 0
    })
}

# ---------- 合并、排序、连续编号 ----------
$all = New-Object System.Collections.Generic.List[object]
foreach ($r in $existing) { $all.Add($r) }
foreach ($r in $newRows) { $all.Add($r) }
if ($all.Count -eq 0) {
    Write-Host 'cycles.csv 里没有任何周期，且历史里也没有可补的段。' -ForegroundColor Yellow
    return
}
$all = @($all | Sort-Object Start, End)

$n = 0
foreach ($r in $all) {
    $n++
    $r.Fields[0] = [string]$n
}

# ---------- 状态里进行中周期的 id ----------
$state = $null
$curNew = $null
$chargeNew = $null
$nextId = $n + 1
if (Test-Path $statePath) {
    $state = Get-Content $statePath -Raw -Encoding UTF8 | ConvertFrom-Json
    if ($null -eq $state -or $state.PSObject.Properties['charge_started_unix'] -or
        (($null -eq $state.charge_id) -ne ($null -eq $state.charge_start_unix))) {
        throw '请检查周期快照，旧快照先用 migrate-cycles.ps1 -Mode state 迁移'
    }
    if ($null -ne $state.id -and [long]$state.id -gt 0) {
        $curNew = $nextId
        $nextId++
    }
    if ($null -ne $state.charge_id -and [long]$state.charge_id -gt 0) {
        $chargeNew = $nextId
        $nextId++
    }
}

# ---------- 打印 ----------
Write-Host "重排后 $n 行（本次新增 $($newRows.Count)，跳过 $skipped 段）：" -ForegroundColor Green
foreach ($r in $all) {
    $kind = '放电'
    if ($r.Kind -eq 'charge') { $kind = '充电' }
    $old = '新增'
    if ($r.OldId -gt 0) { $old = "#$($r.OldId)" }
    Write-Host ('  新 #{0}  ← {1}  {2}  {3} → {4}' -f `
        $r.Fields[0], $old, $kind,
        (Format-Rfc3339 $r.Start).Substring(5, 11),
        (Format-Rfc3339 $r.End).Substring(5, 11))
}
if ($null -ne $curNew) {
    Write-Host "进行中放电周期 id：$($state.id) → $curNew" -ForegroundColor DarkGray
}
if ($null -ne $chargeNew) {
    Write-Host "进行中充电周期 id：$($state.charge_id) → $chargeNew" -ForegroundColor DarkGray
}

if ($DryRun) {
    Write-Host ''
    Write-Host 'DryRun：未写入。去掉 -DryRun 即执行（会先备份，并要求 hidread 已退出）。' -ForegroundColor Yellow
    return
}

# ---------- 写入（先备份） ----------
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$bak = "$cyclesPath.bak-$stamp"
Copy-Item $cyclesPath $bak
Write-Host "已备份：$bak" -ForegroundColor DarkGray

$lines = @()
if ($header) { $lines += $header }
foreach ($r in $all) { $lines += ($r.Fields -join ',') }
$tmp = "$cyclesPath.tmp"
$utf8 = New-Object System.Text.UTF8Encoding($false)
[IO.File]::WriteAllLines($tmp, $lines, $utf8)
[IO.File]::Replace($tmp, $cyclesPath, $bak)
Write-Host "已重写 $cyclesPath（$n 行）" -ForegroundColor Green

if ($state -and ($null -ne $curNew -or $null -ne $chargeNew)) {
    $stateBak = "$statePath.bak-$stamp"
    Copy-Item $statePath $stateBak
    if ($null -ne $curNew) { $state.id = $curNew }
    if ($null -ne $chargeNew) { $state.charge_id = $chargeNew }
    $stmp = "$statePath.tmp"
    [IO.File]::WriteAllText($stmp, ($state | ConvertTo-Json -Depth 8), $utf8)
    [IO.File]::Replace($stmp, $statePath, $stateBak)
    Write-Host "已更新 $statePath（进行中周期改用新 id）" -ForegroundColor Green
}

Write-Host '完成。启动 hidread 时会按 CSV 最大值重算下一个 id，不会撞号。' -ForegroundColor DarkGray
