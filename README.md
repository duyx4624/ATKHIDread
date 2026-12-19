# hidread

**English summary**

`hidread` is a small Windows tray utility that reads the battery level of ATK-solution 2.4G mice and exposes it through a local HTTP dashboard. It polls the device on a configurable tick, records battery samples and online sessions as CSV files, and records both discharge cycles (unplug → replug) and charging cycles (plug → unplug).

- Single-file Windows executable (~800 KB), no runtime dependencies.
- Battery curve, daily online time, weekly heatmap, and charge/discharge cycles.
- Self-contained settings page at `http://127.0.0.1:8731` with no external assets.
- Local-only by default; write APIs reject non-loopback origins.
- Portable layout: `config.json` and `data/` live next to the executable.

Quick start: unzip a release package, run `hidread.exe`, then right-click the tray icon for settings. Build from source with `build.cmd` (or `pwsh tools/build.ps1`); the script produces `dist/hidread-<version>-win64.zip`.

Details: [design (Chinese)](docs/hidread-设计方案.md) · [protocol & measurements (Chinese)](docs/hidread-设计方案-详细版.md) · [usage (Chinese)](使用说明.txt). Licensed under [MIT](LICENSE).

---

## 项目简介

hidread 读取 ATK 方案 2.4G 鼠标（VID `373B`，PID `11D9` / `11E7`，HID usage page `FF02`）的电量，把每次「设备在线」记成会话，按天落盘，再用本地网页查看曲线与使用时段。

它不追求精确到秒的行为分析，只求长期趋势可信、数据可自己复算。程序为单文件 Windows 可执行文件，默认只监听回环地址。

## 功能特性

- 按节拍采样电量与有线状态，形成可回看的曲线。
- 识别使用时段：每日时长、日历周视图、使用时段热力图。
- 记录放电与充电周期：拔线到下次插线算一次续航，插线到下次拔线算一次充电，连续插拔由防抖窗口挡掉。
- 周期记录支持完整历史、按时间和质量筛选、单次充放电曲线及筛选结果导出。
- 首页预览近 7 天电量。点击「浏览历史」可切换 1、3、7、30、90 天、半年、一年或全部，也可选择起止日期、前后翻页或回到最近。
- 使用时段支持本周、近 30 天、按月和按年查看。点击曲线、日期列或年度热力图中的一天，可以同时查看当天电量与在线时段。
- 业务日口径为 04:00–次日 03:59，凌晨使用归入前一天。
- 设置页可在线改配置并重启服务，支持 HKCU 开机自启。
- 数据目录按总量上限清理，最近 7 天始终保留。

## 运行环境

- Windows 10 / 11。
- ATK 方案的 2.4G 鼠标（接收器或数据线均可；插线时读数因端电压换算会偏高，属正常现象）。
- 源码构建需要 Rust 工具链（项目在 1.98.1 下验证过）。
- 浏览器访问 `http://127.0.0.1:8731`。

## 快速开始

1. 从发布包中解压出 `hidread.exe`、`config.example.json` 和 `plugins/`。
2. 双击 `hidread.exe`：无控制台窗口，托盘区出现电池图标。
3. 右键托盘图标 → **打开设置页** / **重启服务** / **退出**。
4. 若托盘图标被系统收进「隐藏的图标」，点任务栏 `^` 后拖到常显区域即可。

首次运行请确认鼠标接收器已插好；设置页电量应有数值。无窗口运行时日志写在 `data\hidread.log`。

## 从源码构建

```bat
build.cmd
```

或显式调用 PowerShell 脚本：

```powershell
pwsh -NoProfile -ExecutionPolicy Bypass -File tools/build.ps1
```

脚本会执行 `cargo build --release`，读取 `Cargo.toml` 中的版本号，把 `hidread.exe`、`config.example.json`、`plugins/` 和按当前版本重写过的 `使用说明.txt` 收进 `dist\hidread-<版本>\`，压缩为 `dist\hidread-<版本>-win64.zip`，并打印包大小与 SHA256。

也可以只编译不打包：

```bash
cargo build --release
```

## 配置

把 `config.example.json` 复制为 `config.json` 后修改，重启生效；也可以直接在设置页改完点「保存并重启」。未知键会被忽略，缺项走内置默认值。

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `bind` / `port` | `127.0.0.1` / `8731` | 监听地址与端口 |
| `tick_s` | `60` | 采样节拍，实际间隔带 ±10% 抖动 |
| `sleep_s` | `60` | 驱动休眠档位，决定快探间隔 |
| `offline_after_fails` | `2` | 判离线前至少确认几次 |
| `history_interval_s` | `300` | 稳态写盘间隔 |
| `data_max_mb` | `200` | 数据目录总量上限 |
| `cycle_*` | 见示例配置 | 满电出发阈值、插拔防抖 |
| `cycle_dead_hours` | 24 | 失联超过该小时数后保留放电周期并标记观测不完整，排除出平均续航。充电按最后观测收尾。恢复时若无线电量较上次无线读数回升至少 10 个百分点，按疑似中途充电另起估算周期。 |
| `pids` | `["11D9","11E7"]` | 兼容的 PID 列表 |

开机自启默认关闭，需到设置页「服务」分组手动勾选；只写当前用户注册表，不需要管理员权限。注册的命令是 `serve --autostart`，数据目录由 `config.json` 决定——改了数据目录，下次开机就跟着走。

## 浏览历史

电量弹窗的日期和使用时段都以本地 04:00 划分业务日，包含所选首尾两天。首页电量缩略图则滚动显示最近 168 小时。短窗口保留采样点，密集时保留峰谷、插拔和离线断点。超过 90 天按业务日显示最低、最高和末次电量，橙色刻度标记当天有过插线读数。半年和一年快捷项分别取 180 和 365 天。

「全部」使用现有的记录，某天原始文件缺失时会自动读取月归档。原文件与备份都已清理的日期无法还原。使用时段独立读取 `sessions.csv`，时间轴按当前查看的记录自动裁剪，可勾选「完整 24 小时」。年度热力图按自然年排列，色块深浅表示当天在线总时长，空白描边为未来日期。

「每日使用」默认列出近 14 天，支持近 7 天、近 30 天、按月、按年和自选日期。点击任意一行进入单日详情，返回时保留原来的日期范围和滚动位置。蓝色条按当前表内最长在线时间缩放。点击「导出当前范围 CSV」可保存相同日期的统计。

## 周期记录

首页显示最近 10 个已归档周期。点击「查看全部」可查看完整账本，默认按结束时间从新到旧排列，每页 20 条。可选择近 3 个月、近半年、按年或自定义日期，再按类型、质量筛选。日期以结束时刻所属的业务日为准，跨月周期只计一次。导出 CSV 包含当前筛选和排序下的全部页。

摘要按筛选结果计算。放电次数包含所有匹配的放电记录，平均及最佳在线续航只纳入起止明确、在线时长有效的满电或未充满出发周期。平均充电时长纳入完整、部分及有起止记录的历史回填充电周期。点击一行查看对应时段的曲线，缺少原始采样和备份时只能显示周期账本数据。

## 剩余续航与电池健康趋势

设置页根据最近 3 至 5 个有效放电周期，取折算满电在线时长的中位数，再乘当前无线电量比例。插线、离线或读数过期时暂停预测。日均使用量取最近最多 14 个完整业务日，跳过首次记录当天和今天，至少有 3 天才换算剩余天数。

有效周期需有明确的起止电量，在线至少 1 小时且掉电至少 20 个百分点。累计 6 个有效周期后，比较最早和最近各 3 次的折算满电时长中位数。回报率和使用习惯也会影响趋势，不能据此测量电池容量。

## 数据文件

数据都在 exe 同级的 `data\` 目录，整个目录可随程序一起搬走。

| 文件 | 内容 |
|---|---|
| `history-YYYY-MM-DD.csv` | 电量采样曲线：电量、有线状态、链路、读取耗时 |
| `sessions.csv` | 每次会话一行：起止时间、时长、结束原因 |
| `cycles.csv` | 周期记录：放电（拔线 → 再插线）与充电（插线 → 再拔线），`kind` 列区分 |
| `events-YYYY-MM-DD.csv` | 状态跳变：上线、离线、重启 |
| `hidread.log` | 无窗口运行时的日志，超过 2 MB 自动重开 |

清理按目录总量控制（默认 200 MB），超限从最旧的按天文件删起，最近 7 天硬保留；`sessions.csv` 与 `cycles.csv` 是累积记录，不参与清理。

## 自动备份与恢复

程序启动和跨日时，在清理旧文件前检查数据目录下的 `backups/`。备份失败时保留原始数据，约一小时后重试。设置页的「记录」区显示最近一次账本备份日期或失败提示。

- `weekly-YYYY-MM-DD/` 首次运行即创建，之后每隔至少 7 天备份一次，保留最近 6 份。包括已有的 `cycles.csv`、`sessions.csv`、两份状态 JSON 和根据设置页配置生成的 `config.json`。临时命令行和环境变量覆盖不写入配置备份。
- `monthly-YYYY-MM/` 按月存放已经结束的自然日的 `history-*.csv`，启动或跨日时补齐，保留本月及前 11 个月。

恢复时先退出程序并留存原目录。把同一份周备份中的账本和状态文件放进空数据目录，按需从月目录复制采样文件。要恢复配置，请把备份中的 `config.json` 放到 exe 旁，确认数据路径后再启动。备份独立于数据上限，和原数据位于同一磁盘时无法防止硬盘损坏。

## HTTP 接口

| 路径 | 作用 |
|---|---|
| `/` | 设置页（内嵌 HTML，无外部资源） |
| `/battery` | 当前电量快照与链路状态 |
| `/cycles?limit=10` | 周期明细及统计，`limit=all` 读取全部已归档周期。续航预测始终基于全部记录 |
| `/history?cycle=12&max=3500` | 按周期编号读取从开始到结束的电量采样 |
| `/history?hours=&max=` | 最近最多 720 小时的曲线数据，极值在降采样前计算 |
| `/history?start=2026-01-01&end=2026-01-31` | 按业务日查询，`start=all` 从最早记录开始，省略结束日则查到今天。超过 90 天返回每日汇总 `days` |
| `/daily?start=2026-01-01&days=31`、`/daily.csv` | 同一范围的每日统计，以业务日计，最多 366 天。省略 start 时取最近 N 天 |
| `/week?days=&start=` | 按起始业务日查询 1 至 366 天，超过 60 天只返回每日时长，不展开时段 |
| `/api/config` | 读写配置（POST 需 `application/json` 与回环来源） |
| `/health` | 存活与设备状态 |

## LiteMonitor 插件

把 `plugins\MouseBattery.json` 复制到 `LiteMonitor\resources\plugins\`，然后在 LiteMonitor 里重载插件。任务栏会显示「鼠标 70%」，低于 30% 变红。

## 文档

- [设计方案（精简版）](docs/hidread-设计方案.md)
- [设计方案（详细版）](docs/hidread-设计方案-详细版.md)——协议字节级推导、实测数据与源码索引
- [使用说明](使用说明.txt)
- [AGENT.md](AGENT.md)——开发约定

## 升级与卸载

升级只需替换 `hidread.exe`，保留 `data\` 与 `config.json`；新版对旧配置的未知键宽容、缺项走默认。

卸载：设置页取消「开机自启」→ 托盘右键「退出」→ 删除本目录。

## 许可

[MIT](LICENSE) © 2026 duyx4624
