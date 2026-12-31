# hidread

hidread 是一个 Windows 托盘工具，用来记录 ATK 方案 2.4G 鼠标的电量和在线时段。已在 ATK X1 Ultimate 2.0 上验证，支持 2.4G 接收器和 USB 数据线。网页和所需资源都随单文件 exe 提供。

*Windows tray utility for logging ATK mouse battery levels and online time. The local dashboard shows battery history, charging cycles, and estimated runtime. The optional LiteMonitor plugin displays the latest reading.*

## 开始使用

1. 在 Windows 10 或 11 上解压发布包，插好接收器或数据线，双击 `hidread.exe`。
2. 右键托盘图标，选择「打开设置页」。默认地址为 [127.0.0.1:8731](http://127.0.0.1:8731)。
3. 展开「设置」可调整采样节拍、数据目录和数据上限，也可开启登录时自启。手动配置可将 `config.example.json` 复制为 exe 同目录的 `config.json`，修改后重启。

双击后若没有出现托盘图标，先查看任务栏的隐藏图标，再检查数据目录中的 `hidread.log`。升级时从托盘退出，保留配置和数据。旧版日文件需先按下方「数据与备份」迁移，再启动新版。卸载前先关闭「开机自启」，退出后按需保留历史数据。

页面右上角可选择跟随系统、浅色或深色，浏览器会记住选择。将鼠标悬停在设置项旁的圈问号上，或用 Tab 键聚焦、触屏点按，即可查看说明。

## 托盘图标样式

在「设置 → 服务 → 托盘图标样式」中选择样式，点击「保存并重启」即可生效。

左侧是 **极简线框**（`outline`），右侧是 **现代扁平**（`flat`，默认）。每组大图下方为 16 × 16 像素预览。

![深浅色任务栏上的两种鼠标电量图标及离线电池图标](docs/tray-styles.png)

在线时，鼠标图标中的数字表示电量百分比。蓝色表示有线连接，带斜线的灰色电池表示已离线或尚未读到电量。

### 启动提示

手动启动时，右下角的提示窗沿用托盘样式，配色跟随 Windows 任务栏，约 4 秒后自动关闭。开机自启时静默运行。

左列为极简线框，右列为现代扁平。从上到下依次为无线电量 50%、有线读数 100% 和尚无读数。

![hidread 启动提示的两种样式及无线、有线和暂无读数状态](docs/startup-notices.png)

## 查看历史

| 面板 | 如何使用 |
|---|---|
| 电量曲线 | 首页预览最近 7 天。点「浏览历史」可按日期翻页或查看全部可用记录。超过 90 天按天显示电量最低值、最高值和末次读数。 |
| 使用时段 | 首页显示本周。历史可按月查看，也可用年度热力图找某一天。 |
| 每日使用 | 首页预览近 7 天，历史默认近 14 天。可切换日期范围、打开单日详情或导出所选日期的 CSV。 |
| 周期记录 | 首页显示最近 10 个充放电周期。点「查看全部」可按结束日期、类型和记录质量筛选，点击单条可看曲线。CSV 导出包括筛选结果的所有页。 |

按日期浏览和统计时，业务日从本地 04:00 开始，凌晨的使用归入前一天。在线时长以鼠标应答为准。插线后的电量读数可能立即抬高，曲线会标记有线采样。

「预计剩余续航」根据近期有效放电周期估算剩余在线时长。插线、离线或读数陈旧时暂停显示。「电池健康趋势」比较早期与近期的折算续航，结果也受回报率和使用习惯影响。

## 数据与备份

- 数据默认保存在 exe 同目录的 `data/`。目录不可写时，程序尝试使用 `%LOCALAPPDATA%\hidread\data`。
- 采样与事件按自然日存为 `records/YYYY/MM/` 下的 CSV，在线会话和充放电周期分别追加到 `sessions.csv` 和 `cycles.csv`。达到数据上限（默认 200 MB）时优先清理较早的采样和事件文件，保留近期文件与两个账本。
- `backups/` 保留最近 6 份账本备份和本月及前 11 个月的采样归档，单独轮换。按日期查看曲线时，缺失的原文件可从月归档读取。

如果数据目录顶层有 `history-YYYY-MM-DD.csv` 或 `events-YYYY-MM-DD.csv`，请先从托盘退出并备份数据。新版只读取新目录和现有月归档。首次启动新版前，在项目根目录运行以下命令。发布包中的脚本位于 exe 旁，使用时去掉 `tools/`。自定义数据目录请替换 `.\data`。

```powershell
pwsh -File tools/migrate-records.ps1 -DataDir .\data -DryRun
pwsh -File tools/migrate-records.ps1 -DataDir .\data
```

脚本只移动顶层日期有效的采样和事件文件，不改写内容。目标重名会在移动前中止，需先核对冲突文件。中途意外停止后可重新运行。

周期账本只接受 14 列，充电快照需要独立编号。升级或恢复备份时，先退出程序并备份，在独立副本上按顺序预览和迁移。核对编号、时长和统计后再切换数据。发布包中的命令去掉 `tools/`。

```powershell
pwsh -File tools/migrate-cycles.ps1 -DataDir .\data -Mode fill -DryRun
pwsh -File tools/migrate-cycles.ps1 -DataDir .\data -Mode fill
pwsh -File tools/migrate-cycles.ps1 -DataDir .\data -Mode state -DryRun
pwsh -File tools/migrate-cycles.ps1 -DataDir .\data -Mode state
```

只有确认是旧放电记录才执行 `fill`。13 列行只补 `discharge`，12 列行还需完整的 `sessions.csv` 补算在线秒数。怀疑截断时先核对备份，不能靠补列修复。只有快照而无账本时直接运行 `state`。它为旧充电起点分配新编号，起点电量保持未知，移除旧字段。已是当前格式的文件不会重写。回填或接续周期前先完成迁移。

恢复时先退出程序并留存现有数据。将同一份周备份中的账本和状态 JSON 复制到空数据目录，按需从月归档复制采样 CSV 到对应的 `records/YYYY/MM/` 目录。若要恢复配置，把周备份中的 `config.json` 放到 exe 旁，并确认它指向要使用的数据目录。

## LiteMonitor

把 `plugins\MouseBattery.json` 复制到 `LiteMonitor\resources\plugins\`，再重载插件。短标签为鼠标图标 🖱，旁边显示电量百分比。如果 hidread 改过端口，在插件中同步修改「服务端口」。

## 构建与开发

在 Windows 上安装 Rust 工具链，运行 `build.cmd` 或 `pwsh -File tools/build.ps1`。脚本生成 `dist/hidread-<版本>-win64.zip`，输出 SHA256，并清理 `dist/` 下的旧发布包。仅编译可运行 `cargo build --release`。

- 随发布包提供的 [使用说明](使用说明.txt)
- 统计口径、存储、HTTP 接口与 HID 协议见 [设计方案](docs/hidread-设计方案.md)
- 调试与提交约定见 [AGENT.md](AGENT.md)

[MIT](LICENSE) © 2026 duyx4624
