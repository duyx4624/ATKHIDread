# 迁移旧数据与恢复备份

以下命令在仓库根目录执行。发布包中的迁移脚本和 exe 同级，命令中去掉 `tools/migrations/`。先退出程序并备份，在副本上操作。

## 迁移日文件

如果数据目录顶层有 `history-YYYY-MM-DD.csv` 或 `events-YYYY-MM-DD.csv`，请先从托盘退出并备份数据。新版只读取新目录和现有月归档。首次启动新版前，在项目根目录运行以下命令。自定义数据目录请替换 `.\data`。

```powershell
pwsh -File tools/migrations/migrate-records.ps1 -DataDir .\data -DryRun
pwsh -File tools/migrations/migrate-records.ps1 -DataDir .\data
```

脚本只移动顶层日期有效的采样和事件文件，不改写内容。目标重名会在移动前中止，需先核对冲突文件。中途意外停止后可重新运行。

## 迁移周期账本

周期账本只接受 14 列，充电快照需要独立编号。升级或恢复备份时，先退出程序并备份，在独立副本上按顺序预览和迁移。核对编号、时长和统计后再切换数据。

```powershell
pwsh -File tools/migrations/migrate-cycles.ps1 -DataDir .\data -Mode fill -DryRun
pwsh -File tools/migrations/migrate-cycles.ps1 -DataDir .\data -Mode fill
pwsh -File tools/migrations/migrate-cycles.ps1 -DataDir .\data -Mode state -DryRun
pwsh -File tools/migrations/migrate-cycles.ps1 -DataDir .\data -Mode state
```

只有确认是旧放电记录才执行 `fill`。13 列行只补 `discharge`，12 列行还需完整的 `sessions.csv` 补算在线秒数。怀疑截断时先核对备份，不能靠补列修复。只有快照而无账本时直接运行 `state`。它为旧充电起点分配新编号，起点电量保持未知，移除旧字段。已是当前格式的文件不会重写。回填或接续周期前先完成迁移。

## 恢复备份

恢复时先退出程序并留存现有数据。将同一份周备份中的账本和状态 JSON 复制到空数据目录，按需从月归档复制采样 CSV 到对应的 `records/YYYY/MM/` 目录。若要恢复配置，把周备份中的 `config.json` 放到 exe 旁，并确认它指向要使用的数据目录。
