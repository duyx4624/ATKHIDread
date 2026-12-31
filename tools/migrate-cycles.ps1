#Requires -Version 5.1
<#
  把旧版 cycles.csv 迁移到新格式，或把某条已归档周期接成"进行中"。

  用法（先跑 -DryRun 看要改什么）：
    pwsh tools\migrate-cycles.ps1 -DryRun
    pwsh tools\migrate-cycles.ps1 -Mode fill                 # 12 列补 online_s 和 kind，13 列只补 kind
    pwsh tools\migrate-cycles.ps1 -Mode fill -Recompute      # 连已有 online_s 一起按 sessions.csv 重算
    pwsh tools\migrate-cycles.ps1 -Mode state                # 仅升级旧版充电快照，先完成 CSV 迁移
    pwsh tools\migrate-cycles.ps1 -Mode adopt                # 把最后一条**放电**周期接成当前周期
    pwsh tools\migrate-cycles.ps1 -Mode adopt -CycleId 12    # 指定 id（充电行会被拒绝）

  参数：
    -DataDir <路径>  数据目录。显式传参时只认这个目录，state 可单独迁移没有账本的快照，
                     不会再去猜别的账本（以前会静默回退，容易改到真实数据）
    -CycleId <n>     adopt 时指定 cycle_id，缺省取最大的放电周期
    -Recompute       fill 时也重算已有的 online_s。仅在确认会话账本完整时使用。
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
    [ValidateSet('fill', 'state', 'adopt')]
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
        if ($Mode -eq 'state' -and (Test-Path -LiteralPath (Join-Path $p 'cycle-state.json'))) { return $p }
        if (-not (Test-Path -LiteralPath (Join-Path $p 'cycles.csv'))) {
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
if ($Recompute -and $Mode -ne 'fill') { throw '-Recompute 仅用于 fill' }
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

# ---------- 验证全部记录后才允许备份和写回 ----------
$utf8NoBom = New-Object System.Text.UTF8Encoding($false, $true)
$raw = if ($Mode -eq 'state' -and !(Test-Path -LiteralPath $cyclesPath)) { '' }
       else { [IO.File]::ReadAllText($cyclesPath, $utf8NoBom) }
# 保留原来的行尾、空行和末行是否换行，fill 只改需要补列的行。
$lines = [regex]::Split($raw, '(\r\n|\r|\n)')
$header = $null
$headerChanged = $false
$rows = New-Object System.Collections.ArrayList
$plan = New-Object System.Collections.ArrayList
$needSpans = $Recompute.IsPresent
$state = $null
if (Test-Path -LiteralPath $statePath) {
    $state = [IO.File]::ReadAllText($statePath, $utf8NoBom) | ConvertFrom-Json
    if ($null -eq $state) { throw 'cycle-state.json 为空，请先检查快照' }
}
for ($i = 0; $i -lt $lines.Count; $i += 2) {
    if ([string]::IsNullOrWhiteSpace($lines[$i])) { continue }
    $r = $lines[$i] -split ','
    $where = "cycles.csv 第 $($i / 2 + 1) 行"
    if ($r.Count -lt 12 -or $r.Count -gt 14) { throw "$where 列数异常，请检查原件" }
    if ($Mode -ne 'fill' -and $r.Count -ne 14) { throw "$where 请先运行 -Mode fill" }
    if ($r[0] -ceq 'cycle_id') {
        if ($header -or $rows.Count -or $r[11] -cne 'note' -or
            ($r.Count -ge 13 -and $r[12] -cne 'online_s') -or
            ($r.Count -eq 14 -and $r[13] -cne 'kind')) { throw "$where 表头异常" }
        $headerChanged = $r.Count -lt 14
        if ($r.Count -eq 12) { $lines[$i] += ',online_s' }
        if ($headerChanged) { $lines[$i] += ',kind' }
        $header = $lines[$i]
        continue
    }
    if ($r[0] -notmatch '^\d+$' -or $r[2] -notmatch '^-?\d+$' -or $r[5] -notmatch '^-?\d+$' -or
        [long]$r[5] -lt [long]$r[2] -or !$r[10].Trim() -or
        ($r.Count -eq 14 -and $r[13] -cnotin 'charge','discharge')) { throw "$where 周期字段异常" }
    foreach ($col in 7,8,9,12) {
        if ($col -lt $r.Count -and ($r[$col] -notmatch '^\d+$' -or [long]$r[$col] -lt 0)) {
            throw "$where 时长字段异常"
        }
    }
    if ($r.Count -lt 14) {
        # 只有旧放电行才能补 discharge。不能把充电行或截断的备注补成完整记录。
        if ($r[11] -eq 'unplugged' -or $r[10] -in 'backfill','full','charging' -or
            ($null -ne $state.charge_id -and [long]$state.charge_id -eq [long]$r[0])) {
            throw "$where 疑似缺失类型的充电记录，请先核对原件"
        }
        if ($null -ne $state.id -and [long]$state.id -eq [long]$r[0]) {
            throw "$where 与进行中放电周期同号，不能确定是否已完整归档，请核对原件"
        }
        if ($r.Count -eq 12) {
            $needSpans = $true
            foreach ($note in 'plugged_in','unplugged','no_reply','possible_recharge','history') {
                if ($r[11] -and $note -cne $r[11] -and $note.StartsWith($r[11])) {
                    throw "$where 备注可能已截断，请先核对原件"
                }
            }
        }
    }
    [void]$plan.Add([pscustomobject]@{
        Index = $rows.Count; Line = $i; Row = $r; Id = $r[0]; Online = $null; Duration = [long]$r[7]
    })
    [void]$rows.Add($r)
}

# 旧充电起点没有独立编号。不能猜测起点电量，也不能占用已有编号。
if ($Mode -eq 'state') {
    $old = $null -ne $state -and $state.PSObject.Properties['charge_started_unix']
    if (!$old -and ($null -eq $state.charge_start_unix -or $null -ne $state.charge_id)) {
        Write-Host '没有需要转换的旧充电快照。'
        return
    }
    if ($old -and ($state.PSObject.Properties['charge_start_unix'] -or $null -ne $state.charge_id)) {
        throw '快照中的充电字段冲突，请人工核对'
    }
    $start = if ($old) { $state.charge_started_unix } else { $state.charge_start_unix }
    if ($null -ne $start) {
        if ($start -isnot [long] -and $start -isnot [int]) { throw '旧充电时间戳无效' }
        [void][DateTimeOffset]::FromUnixTimeSeconds($start)
        if ($state.last_wired -eq $false) { throw '充电起点与连线状态冲突，请人工核对' }
        $maxId = [long]$state.id
        foreach ($p in $plan) { $maxId = [Math]::Max($maxId, [long]$p.Id) }
        $state | Add-Member -NotePropertyMembers @{
            charge_id = $maxId + 1; charge_start_level = $null
            charge_quality = 'estimated'; charge_online_s = 0; charge_offline_s = 0
        } -ErrorAction Stop
        if ($old) { $state | Add-Member -NotePropertyName charge_start_unix -NotePropertyValue $start }
        $state | Add-Member -NotePropertyName last_wired -NotePropertyValue $true -Force
        Write-Host "旧充电起点 $start → 充电周期 #$($state.charge_id)，起点电量未知"
    } elseif ($null -eq $state.start_unix) {
        throw '旧快照没有有效的周期起点，请人工核对'
    }
    $state.PSObject.Properties.Remove('charge_started_unix')
    if ($DryRun) { Write-Host 'DryRun：仅预览快照转换。'; return }
    $json = $state | ConvertTo-Json -Depth 8
    $backup = "$statePath.bak-$(Get-Date -Format 'yyyyMMdd-HHmmss-fff')"
    [IO.File]::WriteAllText("$statePath.tmp", $json, $utf8NoBom)
    [IO.File]::Replace("$statePath.tmp", $statePath, $backup)
    Write-Host "已转换 cycle-state.json，原件备份在 $backup"
    return
}

$spans = New-Object System.Collections.ArrayList
if ($needSpans) {
    foreach ($line in [IO.File]::ReadAllLines($sessionsPath, $utf8NoBom)) {
        if (!$line.Trim()) { continue }
        $c = $line -split ','
        if ($c[0] -eq 'session_id') { continue }
        if ($c.Count -ne 7 -or $c[2] -notmatch '^-?\d+$' -or $c[4] -notmatch '^-?\d+$' -or
            [long]$c[4] -lt [long]$c[2]) { throw 'sessions.csv 存在异常记录，无法补算在线时长' }
        [void]$spans.Add(@([long]$c[2], [long]$c[4]))
    }
    if (!$spans.Count) { throw 'sessions.csv 无会话，无法补算在线时长' }
}

$changed = $headerChanged
if ($headerChanged) { Write-Host '表头补齐到 14 列' }
foreach ($p in $plan) {
    $r = $p.Row
    if ($r.Count -eq 12 -or $Recompute) {
        $p.Online = Get-OnlineSeconds ([long]$r[2]) ([long]$r[5]) $spans
        if ($r.Count -eq 12) { $r += [string]$p.Online }
        else { $r[12] = [string]$p.Online }
    } else {
        $p.Online = [long]$r[12]
    }
    if ($r.Count -eq 13) { $r += 'discharge' }
    $line = $r -join ','
    if ($line -cne $lines[$p.Line]) {
        Write-Host "  #$($p.Id) → online_s=$($r[12]), kind=$($r[13])"
        $lines[$p.Line] = $line
        $changed = $true
    }
}
if ($Mode -eq 'fill' -and !$changed) {
    Write-Host '没有需要补齐或重算的记录。'
    return
}

$backupDir = Join-Path $dir ("backup-" + (Get-Date -Format 'yyyyMMdd-HHmmss-fff'))
if (-not $DryRun) {
    New-Item -ItemType Directory -Path $backupDir | Out-Null
    if ($Mode -eq 'adopt') {
        Copy-Item -LiteralPath $cyclesPath -Destination $backupDir
        if ($null -ne $state) { Copy-Item -LiteralPath $statePath -Destination $backupDir }
    }
}

if ($Mode -eq 'fill') {
    if (-not $DryRun) {
        $tmp = "$cyclesPath.tmp"
        [IO.File]::WriteAllText($tmp, ($lines -join ''), $utf8NoBom)
        [IO.File]::Replace($tmp, $cyclesPath, (Join-Path $backupDir 'cycles.csv'))
        Write-Host '已写回 14 列 cycles.csv'
    }
}
elseif ($Mode -eq 'adopt') {
    $discharges = @($plan | Where-Object { $_.Row[13] -ceq 'discharge' })

    $target = if ($CycleId -gt 0) {
        $hit = $plan | Where-Object { [int]$_.Id -eq $CycleId } | Select-Object -First 1
        if ($hit -and $hit.Row[13] -ceq 'charge') {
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
    if ($null -ne $state -and $state.PSObject.Properties['charge_started_unix']) {
        throw '请先运行 -Mode state 迁移充电快照'
    }
    if ($null -ne $state -and !$ReplaceCurrent) {
        throw 'cycle-state.json 已存在，adopt 会覆盖它。确认要替换请加 -ReplaceCurrent。'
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
    Write-Host ("  在线时长：$(Format-Dur $target.Online)")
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
