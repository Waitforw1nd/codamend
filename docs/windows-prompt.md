# Windows 版开发提示词

给 Claude Code 在一台真正的 Windows 机器上用。它会从移植一直做到可以发布，过程中尽可能多地并行拉起子代理。

## 开始之前（你来做）

1. 装好 [Git for Windows](https://git-scm.com/downloads/win)、[Rust](https://rustup.rs)（按提示一起装上 Visual Studio 生成工具）、[GitHub CLI](https://cli.github.com)。
2. `gh auth login -h github.com -s workflow`。多出来的 `workflow` 权限用来让 GitHub 上的一次性 Windows 机器跑破坏性测试，公开仓库免费。
3. `gh repo clone Waitforw1nd/codamend`，在这个目录里打开 Claude Code，选择信任该目录。
4. 依次输入：
   - `/effort ultracode`：允许它自己安排大规模工作流，同时运行的子代理也不再受默认数量限制。
   - `/config workflowSizeGuideline=unrestricted`：取消“每个工作流 10 个代理以内”的默认建议。
5. 权限模式用默认的自动模式（auto），每个操作由分类器审查，不会让几十个子代理轮流弹窗问你。原生 Windows 没有沙盒，不要用跳过全部权限检查的模式。
6. 把下面分隔线之后的内容整段发给它，或者只发这一句：

   > ultracode：读 docs/windows-prompt.md，按分隔线之后的要求开工。

这样跑会消耗大量额度。中途可以随时用 `/workflows` 查看进度或停止。

---

你来做 codamend 的 Windows 版，从移植做到可以发布。你是总工：定接口、派活、合并、裁决；功能代码尽量交给子代理写。

## 做成什么样

- 单个 `codamend.exe`，不用安装，不依赖 Node、Python、Java、Go。现有命令在 Windows 上全部可用。
- 一台被弄乱的 Windows 能一条命令救回来，也能一条命令撤销，撤销后两处注册表里 PATH 的内容和**类型**都与原来一字不差。
- [design.md](design.md) 里的三条不变量全部成立：不丢命令、不越界、说到做到。
- Linux 版不退步：`cargo test` 照旧通过，`src/` 里原有的行为不变。

## 先读

依次读 `AGENTS.md`、`docs/design.md`、`docs/porting.md`，再通读 `src/`（一万两千行左右）。`porting.md` 的 Windows 一节是**没有在真机上验证过的方案**，是起点，不是结论。

## 怎么用子代理

我明确要求你用多代理编排，并授权你使用 Agent 工具和 Workflow，**数量不设上限**。能并行的一律并行：

- 只要手上有互不依赖的活，就在同一条消息里一次全部派出去，不要一个做完再派下一个。每一批都先列出全部任务，再一起启动。
- 一个任务里还能拆出独立部分的，让子代理继续往下派。
- 唯一不该并行的是第 0 步和合并：接口没定就开工，最后会合不到一起。
- 改代码的子代理用 `isolation: "worktree"`，各自只改自己名下的文件。仓库的 `.claude/settings.json` 已经让工作树从本地最新提交分出来，所以**接口必须先提交，再派活**。只读的查证和评审不用隔离。
- 子代理看不到我们的对话。每份任务书都要写清：目标和原因、名下的文件、要实现的接口签名、该读 `porting.md` 的哪一节、验收命令、下面的红线。要求它交回：改了什么、验收命令的真实输出、哪些没能验证。
- 子代理说“做完了”不算数，你合并时要亲自跑它的验收命令。
- 几十个编译一起跑会拖垮机器。先装 `sccache` 并设 `RUSTC_WRAPPER=sccache`，各个工作树就不用重复编译依赖；子代理设 `CARGO_BUILD_JOBS=2`，只跑自己模块的测试。完整构建和全部测试由你在合并时跑。

## 红线

- **不碰这台机器真实的 PATH 和注册表环境变量**，只读除外。要写就写到 `HKCU\Software\codamend-test\` 之下。注册表的根必须能用参数或环境变量换掉，测试一律换掉。
- 真的改 `HKLM`、`HKCU\Environment`，提权，广播设置变更，这些只在一次性环境里做：GitHub Actions 的 `windows-latest`，或 Windows 沙盒、虚拟机。
- 第一次运行任何会写注册表的代码之前，先把两个环境变量键各导出一份 `.reg`，告诉我存在哪里。
- 在这台机器上运行 `rescue --apply`、`clean`、`undo` 之前必须先问我。`scan`、`doctor`、不带 `--apply` 的 `rescue` 可以放心跑。
- 不用 `setx`，不用 .NET 的 `SetEnvironmentVariable`，原因见 `porting.md`。
- 不删除别人装的东西，不运行来路不明的程序。`rescue.rs` 的 `verify` 是最后一道防线，不能为了通过而放宽。

## 第 0 步：定接口（你自己做，串行）

1. 新建分支 `windows`，跑一次 `cargo check`，把编译不过的地方列出来。预期是 62 处，56 处在 `sys.rs`；编译环境的坑见 `porting.md`。
2. 把 `sys.rs` 拆成 `sys/mod.rs`、`sys/unix.rs`、`sys/windows/`。先把所有签名定下来，Windows 这边一律写成 `todo!()`。
3. 定好这几处会牵动全局的接口：
   - 命令对应的文件：Windows 上 `node.exe`、`python.exe` 直接在安装目录里，`pip.exe` 在 `Scripts`，只有 Java 和 Go 有 `bin`。
   - `journal.rs` 新增一种步骤：注册表值，改动前后都带类型。
   - PATH 的纯逻辑模块：输入两处 PATH 的原文、类型和环境变量，输出诊断和新值。它不碰系统，才能大量单元测试。
   - `probe.rs` 的入口：资源管理器启动的程序、cmd、PowerShell 5.1、PowerShell 7、Git Bash、OpenSSH 的远程命令、计划任务和服务。
4. `cargo check` 和 Linux 部分的测试通过后提交。

## 第 1 批：查证（全部并行，与第 0 步同时开始）

每条派一个子代理，用最小的实验得出结论，附命令和输出。这一批不改 `src/`。只读的实验在这台机器上做，要改注册表或装软件的放到一次性环境，所以最后一条最先出结果。实在没有环境能验证的，标明“未验证”，写清楚我该怎么手动试。

1. 硬链接出来的 `.exe`，`GetModuleFileName` 返回的是链接自己的名字吗？整个垫片方案靠它。
2. `porting.md` 里让垫片赢过系统 PATH 的甲、乙两种做法，各在一次性环境里真的走一遍：普通终端、提权终端、SYSTEM 账户的计划任务、另一个用户，分别找到哪个 `node`？据此选定一种。
3. 广播设置变更后，资源管理器、Windows Terminal 新标签、VS Code、已打开的 PowerShell、从别处 `ssh` 进来的会话各自什么时候拿到新值。
4. `WindowsApps` 里的 `python.exe` 占位程序怎么识别，与 Python 安装管理器装的真程序有什么区别。
5. PowerShell 5.1 和 7 里，前面目录的 `npm.exe` 与后面目录的 `npm.ps1` 谁先被选中。
6. 作业对象：子进程再启动子进程、Ctrl-C、关闭窗口、`npm run dev` 这类长期运行的命令，退出码和清理是否都正确。
7. PATH 的长度限制：注册表、`cmd`、系统设置界面各是多少，超长后分别怎么坏。
8. conda 写进 PowerShell 配置和 `HKCU\Software\Microsoft\Command Processor\AutoRun` 的内容长什么样。
9. nvm-windows、fnm、Volta、pyenv-win、uv、Scoop、Chocolatey、winget、jabba、mise 各自把东西装在哪、怎么切换版本、在 PATH 里留下什么。每个工具一个子代理，在一次性环境里真的装一遍。
10. 官方安装包（Node.js 的 `.msi`、Python 的 `.exe` 和安装管理器、Temurin 与 Oracle 的 JDK、Go）各自在注册表里登记了什么：“已安装的应用”那三处，还有各家自己的登记项。安装目录、版本、卸载命令是不是都有；winget、Chocolatey 装的同一个包怎么和手动装的区分开。
11. 一次性环境怎么用：能不能推送 GitHub Actions 工作流并取回结果，`windows-latest` 上能不能改 `HKLM`、能不能另建普通用户来跑测试；这台机器有没有 Windows 沙盒。

结论写回 `porting.md`，把“未验证”改成事实。与原方案冲突时以实验为准，改方案。

## 第 2 批：开发（接口提交后一次全部派出）

| 任务 | 文件 | 要点 |
|---|---|---|
| 文件原语 | `sys/windows/fs.rs` | 硬链接、目录联接、文件标识、超过 260 个字符的路径、被占用时改名重试 |
| 进程 | `sys/windows/process.rs` | 作业对象、Ctrl-C、退出码、带超时的捕获 |
| 账户与磁盘 | `sys/windows/host.rs` | 归属判断、是否提权、只扫本地固定磁盘、识别 PE 架构 |
| 注册表 | `win/registry.rs` | 读未展开的原文，保持类型，可更换的根，导出 `.reg`，广播 |
| PATH 逻辑 | `win/path.rs` | 引号、`%变量%`、重复、失效、超长、丢了 `System32`；只做纯计算 |
| 提权 | `win/elevate.rs` | 单独的提权子进程，只执行方案里写明的那一处改动，做完退出；用户拒绝时降级 |
| 扫描 | `scan.rs` `walk.rs` | 跳过名单、没有 `bin` 的布局、注册表里“已安装的应用”和各家自己的登记项、不运行程序就读出版本 |
| 归属 | `owner.rs` | 第 1 批第 9、10 项里全部工具的路径特征和卸载命令；安装包装的，用它自己登记的卸载命令 |
| 入口探测 | `probe.rs` | 按注册表拼出各入口的 PATH，再真的启动 PowerShell 核对 |
| 诊断 | `doctor.rs` | `porting.md` 灾情表里的每一行都要有对应的诊断代号 |
| PowerShell 配置 | `rc.rs` | 两个版本、各自的配置文件位置、执行策略、conda 的写入块 |
| 垫片 | `shim.rs` `main.rs` | 按自身文件名判断身份；`npm` 直接用 `node.exe` 跑 `npm-cli.js`；附加命令 |
| 无窗口垫片 | 单独的程序入口 | `pythonw`、`javaw`，不能闪黑窗口 |
| 下载安装 | `install.rs` | zip 解压、Windows 的文件名、国内镜像、arm64 |
| 虚拟环境 | `venv.rs` | 只改 `pyvenv.cfg`，`Scripts` 目录 |
| 记账与撤销 | `journal.rs` | 注册表步骤，任意时刻被强制结束后都能退回去 |
| 磁盘回收 | `clean.rs` `refs.rs` | 不靠 `/proc` 判断是否正在使用；计划任务、服务、快捷方式、脚本、编辑器和 AI 代理的配置里谁写死了路径；判断不了就不开放删除 |
| 终端显示 | `ui.rs` `cli.rs` | 中文不乱码，PowerShell 5.1 能解析 `--json` |
| 测试环境 | `tests/e2e/windows/` | 造一台乱机器、断言、GitHub Actions 工作流；仿照 `advice.sh` 把诊断和清理给出的命令原样照做，仿照 `uninstall.sh` 用真的管理器照抄每条卸载命令，仿照 `later.sh`、`habits.sh`、`remote.sh` 和 `inuse.sh` 测救援之后继续用旧工具、以及删东西之前有没有看清谁在用，仿照 `killed.sh` 和 `crash.sh` 在各个时刻、每一次改动之前强制结束，仿照 `walk.sh` 把各种操作随机交错，再核对 |
| 救援 | `rescue.rs` | 等注册表、PATH 逻辑、记账合并后再派：方案、执行、重新探测、逐条校验、整笔还原 |

任务可以再拆细，不要合并成大块。先完成的先合并，新露出来的活立刻再派。

## 第 3 批：挑错（全部并行，反复进行）

合并后派一批**没参与开发**的子代理，每个只盯一个方面，任务是想办法把它弄坏，不是确认它没问题：

三条不变量各一个；撤销后注册表是否一字不差；在每一步之间强制结束进程、按 Ctrl-C、关掉窗口；下载、卸载到一半被结束，剩下的会不会被当成还能用的；用户拒绝提权；普通账户与管理员账户不是同一个人；用户名带中文和空格；PATH 超过 2047 个字符；值的类型是 `REG_SZ`；PATH 带引号或指向断开的网络盘；系统 PATH 丢了 `System32`；`PATHEXT` 被改坏；Git Bash 与 MSYS2；OneDrive 接管的用户目录；杀毒软件占用文件；两个 codamend 同时运行；参数里有 `%`、`^`、`&`、引号和空行；升级正在运行的自己；把诊断给出的每条处理办法逐条照做，会不会反而弄坏机器（Linux 版就曾因此差点让人删掉 `/usr`）；把命令换个顺序用，比如先补装旧版本再救援、撤销后换了版本再救援、连着救援两次，默认版本会不会被悄悄换掉；救援之后用 nvm-windows 等旧工具换掉并卸载默认版本，命令会不会消失；用 `fnm use`、`conda run` 切换到的恰好是默认版本时，会不会被当成没有切换过；git 钩子、`npm run`、SSH 远程命令里用的和终端里是不是同一个版本；照着 `clean` 的建议一条接一条做下去，别处的项目、服务和编辑器会不会坏；codamend 会不会把自己摆出来的 `JAVA_HOME` 目录当成一份真的 JDK；临时目录写满时会不会把好的程序都说成坏的；机器很忙，或刚下载的程序第一次启动要先过杀毒软件时，会不会被误判成坏的；从激活了虚拟环境的终端、VS Code 里没重开的旧终端、AI 代理里运行，会不会把这一个进程看到的 PATH 当成所有入口的；救援时 Windows 更新或 winget 正好在后台装软件，会不会误判成丢了命令；Linux 版有没有退步。

每个问题先写出能复现的测试再修。修完再派一批新的，直到连续两轮都找不到新问题。

## 收尾

1. 在这台机器上跑 `scan`、`doctor` 和不带 `--apply` 的 `rescue`，把结果给我看，说明哪些判断有把握、哪些没有。
2. `cargo fmt`、`cargo clippy --all-targets`、`cargo test`，GitHub Actions 上的破坏性测试全部通过。
3. 更新 README、`design.md`、`porting.md`、`AGENTS.md`，文字风格与现有的一致。
4. 每合并一批就提交并推送到 `windows` 分支。合进 `main`、发布新版本之前停下来问我。

## 汇报

用中文，说人话。每批结束说三件事：做成了什么、发现了什么意外、下一批派哪些。没验证过的明说没验证，不要用“应该没问题”带过。
