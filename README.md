# T3 Cleaner

在 [T3 Code](https://github.com) 里删除会话后，各智能体那边往往还留着这个会话的记录：会话中切换过的其他智能体、以及子智能体的记录都算。T3 Cleaner 把这些残留找出来列成清单，确认后一次清理。

**T3 自己的数据库只读不写。** 清理只作用于各智能体的数据目录。

## 它清理什么

对照 T3 的会话数据库（`~/.t3/userdata/statev2.sqlite`），找出其中已删除会话在以下位置留下的记录：

| 智能体 | 数据目录 | 清理内容 |
| --- | --- | --- |
| Claude | `~/.claude` | 会话与子智能体转录，以及 `session-env`、`file-history`、`tasks` 目录 |
| Codex | `~/.codex` | `sessions` 与 `archived_sessions` 中的会话记录 |
| Pi | `~/.pi/agent` | 会话文件 |
| Antigravity | `~/.t3/userdata/providers/antigravity`（T3 托管）和 `~/.gemini`（CLI 默认目录，含 `antigravity-acp` 与 `antigravity-cli`） | 会话记录库、会话标注、brain 工件、jetbox 摘要记录 |

默认还会计入「父会话已在 T3 中删除、自身尚未删除」的子会话。仍被未删除会话引用、或仍在运行的会话会被跳过并在清单里注明。

清理动作分三种：整份删除文件或目录、按会话 ID 删掉 jsonl 里的对应行、按会话 ID 删掉 sqlite 表里的对应行。解析不了的内容会原样保留，不会被误删。

## 用法

直接运行打开窗口。左侧按智能体筛选，可以按智能体或记录类型分组查看明细，确认后再清理。扫描和清理都在后台进行，不卡住界面。按 `F5` 重新扫描。

命令行：

```text
t3-cleaner --list                 只列出待清理的记录，不做改动
t3-cleaner --clean --yes          永久删除（必须同时加 --yes）
t3-cleaner --no-orphans           不计入父会话已删除、自身未删除的子会话
t3-cleaner --snapshot <目录>      不开窗口，把界面渲染成浅色/深色图片
```

也可以指定数据位置：`--t3-db`、`--claude-dir`、`--codex-dir`、`--pi-dir`、`--antigravity-dir`、`--antigravity-user-dir`。

`--clean` 不带 `--yes` 会拒绝执行并退出，建议先用 `--list` 看清楚范围。删除是永久的，没有回收站。

## 构建

需要 Rust 1.89 及以上（edition 2024）。

```bash
cargo build --release
```

Windows 上会通过 `build.rs` 把 `assets/t3-cleaner.ico` 嵌入可执行文件。安装包用 Inno Setup 编译 `installer/windows-x64.iss`，产物输出到 `dist/`。

推送 `v*` 标签会触发 GitHub Actions 的 Release 工作流，只构建 Windows x64，发布安装包和免安装压缩包（内含 `t3-cleaner.exe` 与许可证文件，解压即可运行）。在 Actions 页手动运行时只上传构建产物，不发布 Release。

界面基于 [cpui](https://crates.io/crates/cpui)，sqlite 使用 rusqlite 的 bundled 构建，不依赖系统 sqlite。

## 许可

MIT，见 [LICENSE](LICENSE)。

图标另有出处：Tabler Icons（MIT，见 `assets/LICENSE-Tabler.txt`），智能体图标来自 Simple Icons 与 LobeHub lobe-icons（见 `assets/LICENSE-agent-icons.txt`），各商标归其所有者。
