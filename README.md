# T3 Cleaner

T3 Cleaner 清理已在 T3 Code 中删除的会话留下的本地记录，覆盖 Claude、Codex、Pi 和 Antigravity。扫描会追踪同一会话中使用过的智能体及其子会话，并列出待清理的记录供你确认。

**T3 Code 的会话数据库优先以只读方式打开（不执行任何写入；仅在 WAL 共享内存索引无法以只读模式读取时回退连接以读取内容）。清理范围限于各智能体的数据目录，删除后无法通过回收站恢复。**

![T3 Cleaner 主界面，展示四种智能体的待清理记录（示例数据）](assets/screenshot.png)

## 下载与使用

Windows x64 提供安装版（`*-setup.exe`）和免安装版（`*.zip`）。运行安装程序，或解压 ZIP 后双击 `t3-cleaner.exe`。 [下载 Windows x64 版本](https://github.com/li357315807/t3-cleaner/releases)

1. 打开 T3 Cleaner，等初次扫描完成。
2. 在左侧选择智能体，按智能体或记录类型分组查看，展开分组核对明细。取消勾选可排除整个分组。左侧筛选也会限定清理范围。
3. 确认后，程序会重新扫描，只清理已选且仍符合条件的项目，并报告跳过的数量。复检失败时会停止清理。按 `F5` 可手动重新扫描。

## 清理范围

程序以 `~/.t3/userdata/statev2.sqlite` 为依据查找已删除会话的残留。默认也会纳入父会话已删除、自身仍保留的子会话，可在设置中关闭。仍在运行或仍被未删除会话引用的记录会跳过，并在扫描结果中注明。

| 智能体 | 默认数据目录 | 清理内容 |
| --- | --- | --- |
| Claude | `~/.claude` | 会话与子智能体转录，以及对应的 `session-env`、`file-history`、`tasks` 目录 |
| Codex | `~/.codex` | `sessions` 与 `archived_sessions` 中的会话记录 |
| Pi | `~/.pi/agent` | 会话文件 |
| Antigravity | `~/.t3/userdata/providers/antigravity`（T3 托管）、`~/.gemini`（CLI，含 `antigravity-acp` 和 `antigravity-cli`） | 会话记录库、会话标注、brain 工件和 jetbox 摘要记录 |

独立的会话文件或目录会整体删除。共享的 JSONL 文件和 SQLite 表按会话 ID 删除对应行。无法解析的内容会保留。

## 命令行

在 `t3-cleaner.exe` 所在目录打开 PowerShell，先查看清单，再按需执行清理。

```powershell
.\t3-cleaner.exe --list
.\t3-cleaner.exe --clean --yes
```

`--clean` 会重新扫描并永久删除本次扫描匹配的记录，必须同时传入 `--yes`。如需排除父会话已删除、自身仍保留的子会话，请在两条命令中都加上 `--no-orphans`。

| 参数 | 用途 |
| --- | --- |
| `--list` | 只列出待清理的记录 |
| `--clean --yes` | 执行永久清理 |
| `--no-orphans` | 排除父会话已删除、自身仍保留的子会话 |
| `--t3-db <文件>` | 指定 T3 Code 的会话数据库 |
| `--claude-dir <目录>`、`--codex-dir <目录>`、`--pi-dir <目录>` | 指定对应智能体的数据目录 |
| `--antigravity-dir <目录>` | 指定 T3 托管的 Antigravity 数据目录 |
| `--antigravity-user-dir <目录>` | 指定 Antigravity CLI 的数据目录 |
| `--snapshot <目录>` | 无窗口生成浅色和深色界面截图 |
| `--help` | 显示用法 |

## 从源码构建

需要 Rust 1.89 或更高版本（edition 2024）。SQLite 随程序构建，无需安装系统 SQLite。 [界面库 cpui](https://crates.io/crates/cpui)

```sh
cargo build --release
```

Windows 构建产物位于 `target/release/t3-cleaner.exe`，构建脚本会嵌入应用图标。生成安装包时，用 Inno Setup 6 编译 [windows-x64.iss](installer/windows-x64.iss)，输出位于 `dist/`。

推送 `v*` 标签会触发 Windows x64 Release 工作流，发布安装包和免安装 ZIP。手动运行该工作流只上传构建产物。 [Release 工作流](.github/workflows/release.yml)

## 许可

项目采用 MIT 许可。 [LICENSE](LICENSE)
