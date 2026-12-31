#Requires -Version 5.1
# 先退出托盘程序。仅移动指定目录顶层的日文件，保留文件名与原始内容。
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$DataDir,
    [switch]$DryRun
)
$ErrorActionPreference = 'Stop'
$root = Get-Item -LiteralPath $DataDir -Force
if ($root -isnot [IO.DirectoryInfo]) { throw "不是数据目录：$DataDir" }

$plan = @(
    foreach ($file in Get-ChildItem -LiteralPath $root.FullName -File -Force) {
        if ($file.Name -cnotmatch '^(history|events)-([0-9]{4}-[0-9]{2}-[0-9]{2})[.]csv$') { continue }
        $date = [datetime]::MinValue
        if (![datetime]::TryParseExact($Matches[2], 'yyyy-MM-dd', [cultureinfo]::InvariantCulture,
                [Globalization.DateTimeStyles]::None, [ref]$date)) {
            Write-Warning "跳过无效日期：$($file.Name)"
            continue
        }
        if ($file.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "请先检查链接文件：$($file.FullName)"
        }
        $dir = $root.FullName
        foreach ($part in 'records', $date.ToString('yyyy', [cultureinfo]::InvariantCulture), $date.ToString('MM', [cultureinfo]::InvariantCulture)) {
            $dir = Join-Path $dir $part
            if (Test-Path -LiteralPath $dir) {
                $item = Get-Item -LiteralPath $dir -Force
                if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                    throw "目标路径被占用或是链接：$dir"
                }
            }
        }
        $target = Join-Path $dir $file.Name
        if (Test-Path -LiteralPath $target) {
            throw "目标已存在，未移动任何文件。请先核对：$target"
        }
        [pscustomobject]@{ Source = $file.FullName; Directory = $dir; Target = $target }
    }
)
foreach ($move in $plan) {
    Write-Host "$($move.Source) -> $($move.Target)"
    if (!$DryRun) {
        [void][IO.Directory]::CreateDirectory($move.Directory)
        [IO.File]::Move($move.Source, $move.Target)
    }
}
if ($DryRun) { Write-Host "预览：共 $($plan.Count) 个文件，未做更改。" }
else { Write-Host "已迁移 $($plan.Count) 个文件。" }
