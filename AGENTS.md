# 给 AI 代理的说明

codamend 用 Rust 写成，修复本机混乱的 Node.js、Python、Java、Go 环境。动手前先读 [docs/design.md](docs/design.md)；做 Windows 或 macOS 版先读 [docs/porting.md](docs/porting.md)；Windows 版有现成的提示词 [docs/windows-prompt.md](docs/windows-prompt.md)。

## 不能破坏的约定

- 三条不变量：不丢命令、不越界、说到做到。`rescue.rs` 的 `verify` 是最后一道防线，不能为了让救援“成功”而放宽它。
- 默认版本只来自用户的 `use` 和救援时各个入口实际在用的。`install` 不能换掉用户正在用的版本，机器上一份都没有时才用刚装的。默认的那份被卸掉后，命令不能消失，也不能悄悄换成别的大版本。
- 救援会让哪个入口的哪条命令换版本，方案里必须写出来，包括跟着变的 `python` 和 `JAVA_HOME`。
- 改用户的文件只走 `journal.rs`，先记账再动手。能撤销才算做完；要验收的，验收通过才能 `finish`。
- 停在任何一步都要能回到原样：改动期间用 `sys::hold` 接住 Ctrl-C，先退回去再退出。登记表里的默认版本一换就生效，也算改动，同样要先记账。
- 整个目录先改名再删，先在 `installs/.partial` 里备好再放过去：断在中间，剩下的不能被当成还能用的。
- 不删除别人安装的东西，只给出对应的卸载命令。
- 诊断和清理给出的办法，用户和 AI 代理会原样照做，所以照做之后不能造成损害：
  - 会丢东西、会换版本的只能是 `Fix::Advice`，`Fix::Command` 留给可以放心执行的修复，里面不能有 `rescue --apply`。
  - 只有没有主人、又独占一个目录的安装，才能建议删目录。
  - 卸载命令一律经 `Install::uninstaller` 取得，新增一种管理器就在 `tests/e2e/uninstall.sh` 里照抄执行一遍；正在用的、同一个版本不止一份的，都不建议卸载。“谁在用”以 `clean::Used` 为准，有入口看不到时就不下结论。
  - 几条办法先后照做、中间夹着救援或撤销，结果也不能变。
  - 写进命令里的路径用 `ctx.arg`，有空格也能照抄；要管理员权限的用 `sys::sudo`，不能需要回答问题。
  - 新增一条办法，就在 `tests/e2e/advice.sh` 里照做一遍。
- 不执行来路不明的程序。
- 登记的、比较的都是真实路径（`ctx.home`、`Layout::owns`），家目录可能是链接。
- 垫片不改子进程的 PATH，也不能因为自己的文件损坏而让用户的命令失效。
- 诊断代号（`SCENE_SPLIT` 等）是对外接口，可以新增，不要改名。

## 开发

- **不要在真实机器上试 `rescue --apply`、`clean`、`undo`，只在容器里试。** 换掉 `HOME` 也不够：以 root 运行时，它还会修 `/usr/local/bin` 里的断链和被改指的系统 Python。`scan`、`doctor` 和不带 `--apply` 的 `rescue` 不改动环境，可以放心跑。
- 提交前：`cargo fmt`、`cargo clippy --all-targets`、`cargo test`。改了救援、垫片、启动脚本相关的代码，还要跑 `tests/e2e/run.sh`。
- `run.sh` 默认测 `dist/` 里的发布版，改完代码先运行 `scripts/build-static.sh`；想快一点就用 `BIN=target/debug/codamend tests/e2e/run.sh`。构建期间不要改 `src/`。
- 改了记账、撤销，或者动手的先后顺序，要跑 `killed` 和 `crash`。前者在随便哪个时刻强制结束程序，后者把每一次改文件之前都试一遍，慢，但只有它找出了“先换默认版本、后记账”这类问题。
- 改了接入块、`env.sh` 或者切换的识别，要跑 `sessions`、`habits` 和 `remote`。
- 改了入口探测（`probe.rs`、`sys::given_env`），要跑 `container`、`sessions` 和 `remote`。容器和 tmux 里看到的环境可能已经被启动脚本改过，拿它当起点，每个入口看上去都一样，方案会说“版本都不变”，结果却变了。
- 改了识别、版本选择或下载，再加跑 `tests/e2e/run.sh brew versions@debian:13-slim versions@alpine:3.22` 和几个老系统（`centos:7`、`amazonlinux:2`、`rockylinux:8`）。
- 改了默认版本、安装、救援、撤销的先后关系，再跑几次 `tests/e2e/run.sh walk`：它把各种操作随机交错，核对版本只会因为用户自己选了才变。
- Adoptium 的接口下线时，加上 `DOCKER_ARGS="-e SKIP_JAVA=1"`（`versions` 那组是 `-e JAVAS=`）跳过下载 Java 的检查。
- 验收脚本的判断必须来自重新启动的 shell，不能只看 codamend 自己的输出。
- 平台相关的代码尽量收在 `sys.rs`。

## 写法

- 界面文字、注释、文档、提交信息都用中文，简短直接。
- 注释写原因，不复述代码。
- 提交信息形如 `fix(shim): 登记表损坏时退回系统命令`。
