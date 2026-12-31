# 开发约定

hidread 是 Windows 单文件托盘程序。它通过 ATK HID 报告读取一只鼠标的电量和有线状态，记录在线会话与充放电周期。改动统计、持久化或协议前先查[设计方案](docs/hidread-设计方案.md) 中的对应章节。

## 构建与调试

```powershell
cargo test --locked
cargo build --release --locked
```

- 打包使用 `build.cmd` 或 `pwsh -File tools/build.ps1`。脚本读取 `Cargo.toml` 的版本，生成 `dist/hidread-<版本>-win64.zip` 和 SHA256，并清掉旧发布包。
- 用独立实例、空闲端口和临时数据目录验证服务。只按 PID 停掉自己启动的实例，避免按进程名结束用户正在运行的托盘程序。`data/` 保存真实记录，`target/` 和 `dist/` 为构建产物。

```powershell
$env:HIDREAD_INSTANCE = 'test'
.\target\release\hidread.exe serve --no-tray --port 8740 --data-dir .\target\manual-test-data
# 在另一个终端查看状态
curl.exe http://127.0.0.1:8740/health
```

## 实现约束

- 服务中由采样线程持有 HID 句柄，HTTP 查询读取快照。查询需要读盘时，在释放 `inner` 锁后执行。
- 启动服务先取得单实例锁，再绑定端口，然后加载并恢复账本。重启时先成功启动子进程，再释放互斥量。
- 归档遵循「先追加成功，再清状态」。推进状态前要保留失败重试和启动按 ID 对账。`sessions`、`cycles`、`daily` 等只读命令不归档过期状态。
- 会话时间用 `chrono::DateTime<Local>`，记录同时写 RFC3339 与 Unix 秒。逐日本地业务日边界统一由 `business_bounds` 计算，`/daily` 与 `/week` 要保持统计一致。
- 数值配置项在 `Config` 的 `numeric_fields!` 中登记读写和校验，其他字段同步更新 `apply_json`、`to_json` 和 `check_raw`。HTTP 保存经 `SAVE_LOCK` 串行化，配置原子替换，注册表更新失败时回滚。自启注册命令为 `serve --autostart`，让数据目录随配置变更。
- 新增接口时补单测或可复现的 `curl.exe` 命令。涉及实际行为的说明先核对源码，验证完成后再报告结果。

## 数据格式演进

hidread 是个人长期使用的工具，存量数据规模小。沿用日文件迁入 `records/YYYY/MM/` 的做法，**一次性迁移存量数据，运行时代码只维护当前格式**。格式变更时先在账本副本上预览和迁移，核对记录、编号和统计结果，再切换运行时读写逻辑。旧备份恢复到独立目录后再迁移，保留备份原件。

此规则适用于所有持久化数据，包括目录结构、CSV 账本和 JSON 快照。**不保留任何旧格式的运行时兼容逻辑**，禁止双格式读写、旧字段别名、缺列猜测、自动升级或回退到旧路径。旧格式仅允许由独立的一次性迁移脚本处理。遇到无法按当前格式恢复的数据，明确报错并保留原件。未经用户明确授权，不改动真实数据和历史备份。

周期 CSV 固定 14 列。充电快照必须同时具备 `charge_id` 和 `charge_start_unix`。先用 `migrate-cycles.ps1 -Mode fill` 迁移账本，再用 `-Mode state` 迁移快照。

## 旧账本工具

- `pwsh tools/migrations/backfill-charges.ps1 -DryRun` 从历史采样预览补充电周期。正式写入会重新编号并同步进行中周期的 ID，先从托盘退出。
- `pwsh tools/migrations/migrate-cycles.ps1 -DataDir <副本目录> -DryRun` 预览迁移。默认 fill 给 13 列放电行追加 discharge，12 列还要从 sessions.csv 补算在线秒数。回填和 adopt 前先完成迁移。adopt 只允许将放电周期接为进行中，已有进行中周期时须显式传 `-ReplaceCurrent`。
- 两个脚本以无 BOM 的 UTF-8 写入，避免旧版 PowerShell 生成带 BOM 的 JSON 导致读取失败。

## 提交与协作

- 提交标题用 `type(scope): 中文简述`，`type` 为 `feat`、`fix` 或 `style`。正文用条目写改动、原因和验证。
- 修复、文案和样式用 patch，行为或统计口径调整用 minor，数据格式不兼容用 major。
- 只做当前任务所需的改动。默认由用户执行提交、推送及处理合并冲突。用户明确交办时按当次要求执行。
