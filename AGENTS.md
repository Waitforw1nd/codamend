# 给 AI 代理的说明

codamend 用 Rust 写成，修复本机混乱的 Node.js、Python、Java、Go 环境。动手前先读 [docs/design.md](docs/design.md)；做 Windows 或 macOS 版先读 [docs/porting.md](docs/porting.md)。

## 不能破坏的约定

- 三条不变量：不丢命令、不越界、说到做到。`rescue.rs` 的 `verify` 是最后一道防线，不能为了让救援“成功”而放宽它。
- 改用户的文件只走 `journal.rs`，先记账再动手。能撤销才算做完。
- 不删除别人安装的东西，只给出对应的卸载命令。
- 不执行来路不明的程序。
- 垫片不改子进程的 PATH，也不能因为自己的文件损坏而让用户的命令失效。
- 诊断代号（`SCENE_SPLIT` 等）是对外接口，可以新增，不要改名。

## 开发

- **不要在真实机器上试 `rescue --apply`、`clean`、`undo`，只在容器里试。** 换掉 `HOME` 也不够：以 root 运行时，它还会修 `/usr/local/bin` 里的断链和被改指的系统 Python。`scan`、`doctor` 和不带 `--apply` 的 `rescue` 不改动环境，可以放心跑。
- 提交前：`cargo fmt`、`cargo clippy --all-targets`、`cargo test`。改了救援、垫片、启动脚本相关的代码，还要跑 `tests/e2e/run.sh`。
- `run.sh` 默认测 `dist/` 里的发布版，改完代码先运行 `scripts/build-static.sh`；想快一点就用 `BIN=target/debug/codamend tests/e2e/run.sh`。
- 验收脚本的判断必须来自重新启动的 shell，不能只看 codamend 自己的输出。
- 平台相关的代码尽量收在 `sys.rs`。

## 写法

- 界面文字、注释、文档、提交信息都用中文，简短直接。
- 注释写原因，不复述代码。
- 提交信息形如 `fix(shim): 登记表损坏时退回系统命令`。
