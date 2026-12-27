# 移植到 Windows 和 macOS

目前只有 Linux 版。这份文档写给在真机上做移植的人：哪些能直接用，哪些要重写，每个平台有哪些坑。先读 [design.md](design.md)，三条不变量在任何平台都不能放松。

文中的 Windows 和 macOS 方案**还没有在真机上验证过**，它们是起点，不是结论。带链接的是查证过的事实。

Windows 版可以直接用 [windows-prompt.md](windows-prompt.md) 里写好的提示词开工，它会并行拉起多个子代理，先查证、再开发、再挑错。

## 怎么开工

顺序和 [design.md](design.md) 的“出发点”一样：先看清，再补缺，再修。看清只读磁盘，每个人都用得上，也不会弄坏东西，做完就能单独发布。

1. 在目标机器上 `cargo build`，把编译不过的地方补齐。`sys.rs` 是主要的一处，其余见下表。Windows 的情况已经在 Linux 上查过（`cargo check --target x86_64-pc-windows-gnu`）：依赖全部能编译，本项目有 66 处报错，60 处在 `sys.rs`，其余在 `probe.rs`（3）和 `journal.rs`（3）。
2. 先只做只读的部分：`open`、不带参数的 `codamend`、`have`、`agents`、`scan`、`doctor`。拿几台真实的乱机器跑，自己另外找一遍磁盘来对照（`tests/e2e/overview.sh` 就是这么做的，它找出过整类漏掉的 conda 环境）。
3. 再做 `install` 和清缓存。
4. 最后做 `rescue`。先写“改完不对就还原”，后写“怎么改”。
5. 照着 `tests/e2e/` 搭一个能反复弄乱、反复重置的环境：Windows 用 Sandbox 或虚拟机快照，macOS 用虚拟机快照。

## 哪些能直接用

| 部分 | 情况 |
|---|---|
| `version.rs` `project.rs` `resolve.rs` `model.rs` `ui.rs` `git.rs` | 与平台无关 |
| `overview.rs` | 流程可以用。`BINS`（程序常放、却不一定在 PATH 里的地方）要换；`spell` 写出来的命令，用户和 AI 会贴进哪种 shell，见下面“命令写给谁” |
| `pkgs.rs` | 读元数据的部分可以用。Windows 上 Python 的包在 `Lib\site-packages`，npm 的全局包在 `%AppData%\npm\node_modules`，conda 的基础环境没有 `lib/pythonX.Y` 这一层。共用文件靠文件标识和链接数认，见 `sys::disk_usage` |
| `needs.rs` | 判断可以用。给出的命令要换：虚拟环境里是 `Scripts\python.exe`，不是 `bin/python`；临时把某个目录排到最前的 `PATH=…:$PATH 命令`，在 PowerShell 和 `cmd` 里都不是这样写 |
| `agents.rs` | 清单可以用。规则文件的位置要逐个核对，见下面“AI 工具从哪里读规则” |
| `web.rs` `web/` | 可以用。`sys::peer_uid` 靠 `/proc/net/tcp` 认出连接的主人，macOS 用 `proc_pidfdinfo`，Windows 用 `GetExtendedTcpTable` 查到进程再查它的用户；`sys::browse` 要换成 `open` 和 `ShellExecuteW`；`add_to_menu` 写的是 Linux 的 `.desktop`，另外两个平台做成 `.app` 和开始菜单里的快捷方式 |
| `walk.rs` `scan.rs` | 遍历和识别可以用。起点目录、跳过名单、可执行文件名要换：Windows 是 `node.exe`，而且常常直接放在安装目录里，没有 `bin` 这一层 |
| `owner.rs` | 判断方式可以用，路径特征要补。`USUAL`（各个管理器惯用的根目录）、`HOMES` 和 `MOVED`（能把它们搬走的变量）、`SHELVES`（放各个版本的目录）、`SYSTEM` 和 `packaged`（管理员和发行版放程序的地方）都要换成这个平台的：路径像管理器的，只有落在这些地方才会被运行，漏了一处，那里的版本就都成了“没有运行过”。`COMMON`（什么都往里放、不能算作项目的目录）也要换：Windows 上是各个盘的根目录、`C:\Users`、`C:\Program Files`。`behind` 从 PATH 里的命令往上两层找管理器，Windows 上没有 `bin` 这一层，nvm-windows、Scoop 的 `current` 又是目录联接。`maker` 从 `conda-meta/history` 里认出是哪个 conda 建的环境，Windows 上那一行写的是 `Scripts\conda-script.py` |
| `journal.rs` | 流程可以用。Windows 要新增一种步骤：注册表值，要记下改动前的内容**和类型** |
| `venv.rs` | macOS 直接可用。Windows 的虚拟环境没有链接，只需改 `pyvenv.cfg` |
| `install.rs` | 源的地址不变，文件名和压缩格式要换。目前写死了 `linux`。`remove` 改名失败时会退回去直接删，Windows 上不能这样：目录里有文件被占用时改名就会失败，这时应当停下来说明谁在用 |
| `sys.rs` | 整个重写。`only_root_writes` 和 `is_ours` 看属主和权限位，判断“只有管理员能写”“别人写不了”，Windows 要看访问控制列表：`C:\` 根目录下新建的文件夹，默认谁都能往里写，克隆到那里的仓库不能因为路径像就当成管理员放的。`path_dirs` 和 `tool` 只认 PATH 里的绝对路径，另外两个平台也要这样：当前目录可能就是别人的仓库。`binary_arch` 只认 ELF，`foreign_mounts` 读 `/proc/mounts`，`account` 和 `other_user` 读账户库，`reserve` 用的 `fallocate` 只有 Linux 有。`crowding` 读 `/proc/loadavg` 判断机器忙不忙，macOS 用 `getloadavg`，Windows 可以看 CPU 使用率。`run_apart` 用 `PR_SET_PDEATHSIG` 让自己被中断时子进程也跟着结束，macOS 没有它，Windows 用作业对象。`hold` 用信号处理函数接住 Ctrl-C 和关闭终端，好让改到一半的东西先退回去，Windows 用 `SetConsoleCtrlHandler`。`run_on_screen` 开一个伪终端，启动脚本里“有真正的终端才执行”的语句才看得到，macOS 也有 `openpty`，Windows 用 ConPTY。`lineage` 读 `/proc` 逐级往上找父进程，macOS 用 `proc_pidinfo`，Windows 用 `CreateToolhelp32Snapshot`；靠它的 `given_env` 只管容器和 WSL，另外两个平台返回空；`typed` 还要读父进程启动那一刻的环境，用来分清 `nvm use` 是终端里敲的还是脚本里的，macOS 用 `KERN_PROCARGS2`（系统自带的 shell 可能不给看，要实测），Windows 返回假就行。`scratch` 在 `/tmp` 写满时退到 `/dev/shm`，另外两个平台没有这个地方 |
| `probe.rs` `rc.rs` | macOS 可用，但 `probe.rs` 里认 `exec` 换掉 shell 的那一段靠 `/proc` 找父进程，见上一行。Windows 上 PATH 不在启动脚本里，这两块只用来处理 PowerShell 配置 |
| `shim.rs` | 选版本的规则可以用。`env.sh` 和 `env.fish` 靠接入块记下的变量认出终端里切换过的版本，除了上面说的 `typed` 都不读 `/proc`，macOS 可以直接用；Windows 要在 PowerShell 配置里实现同一套规则，见 [design.md](design.md) 的“几个容易做错的地方” |
| `clean.rs` | `CACHES` 里的位置和清理命令要换，见下面“缓存在哪”。`in_use` 靠 `/proc` 判断目录是否正被使用，两个平台都要换实现。换好之前不要开放合并和删除 |
| `refs.rs` | 判断方式可以用，要看的地方得换：Windows 是计划任务、服务、快捷方式、`.cmd` 脚本、`App Paths` 注册表项和各编辑器在 `%AppData%` 里的配置；macOS 是 `~/Library/LaunchAgents`、`/Library/LaunchDaemons` 和 `~/Library/Application Support`。没看过的地方要写进提示里，不能说“没人用” |

---

## Windows

### 和 Linux 最大的不同

Windows 的 PATH 是**数据**，存在注册表的两个地方：

- 系统：`HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`
- 用户：`HKCU\Environment`

新进程的 PATH 由两者拼成，[用户的接在系统的后面](https://devblogs.microsoft.com/oldnewthing/20231212-00/?p=109137)。

这有好有坏。好处是诊断不需要启动 shell，读注册表就行，而且所有入口天然一致，不会有“终端和 AI 代理不一样”的问题。坏处是**用户目录里的垫片赢不了系统 PATH**：只要 `C:\Program Files\nodejs` 在系统 PATH 里，我们加到用户 PATH 的任何东西都排在它后面。这就是 Windows 上版本管理特别难做的根源。

### 让垫片赢

不要把 `%USERPROFILE%\.codamend\shims` 加进系统 PATH。那是普通用户能写的目录，放进系统 PATH 等于让任何普通程序都能替换管理员和系统服务要执行的命令。

有两种做法，先在一次性环境里验证，再选一种：

**甲：把垫片放在受保护的目录。** 在 `C:\Program Files\codamend\shims` 放一份很小的垫片，把这个目录加到系统 PATH 最前面。

- 原来的条目一条不动，服务、计划任务、其他用户都不受影响。
- 垫片只看**当前用户**自己的 `.codamend`，没有就转给 PATH 里的下一个。SYSTEM 账户没有这个目录，自然落到原来的程序上。
- 已经提权的进程里，不要去运行用户目录里的程序，直接用系统那份，否则等于给普通程序开了提权的口子。
- Node 的安装包升级时把自己加在末尾，不影响我们。Oracle 的 `javapath` 会插到最前，要由诊断发现。

**乙：把运行时条目挪到用户 PATH。** 找出系统 PATH 里的 `C:\Program Files\nodejs`、JDK 的 `bin`、`javapath`，移到用户 PATH，排在垫片后面。

- 不用往 `Program Files` 里放东西。
- 以 SYSTEM 或其他账户运行的服务、计划任务只看得到系统 PATH，会找不到 `node` 和 `java`。这违反“不丢命令”，除非能证明这台机器上没有这样的用法。

目前倾向甲。两种都只有改系统 PATH 这一步需要管理员权限：单独启动一个提权的子进程，只做这一件事，做完退出。

写 `HKCU` 必须由没有提权的进程来做：用另一个管理员账户提权时，那个进程看到的 `HKCU` 是管理员的，不是用户的。

用户拒绝提权时退一步：不动系统 PATH，只报告哪些命令会被系统那份抢先，并说明怎么处理。

### 改注册表的规矩

- **不要用 `setx`。** 它[最多写 1024 个字符](https://learn.microsoft.com/windows-server/administration/windows-commands/setx)，超出的部分直接截断。乱机器上 PATH 超长是常态，很多人的 PATH 就是这样被毁掉的。
- **不要用 .NET 的 `SetEnvironmentVariable`。** 它[会写成 `REG_SZ`](https://hahndorf.eu/blog/AddingToPathVariable)，原来写的 `%JAVA_HOME%\bin` 从此不再展开。
- 直接读写注册表。读的时候取未展开的原文，写的时候保持 `REG_EXPAND_SZ`。
- 改之前把两个键的原文和类型都记进改动记录，再另存一份 `.reg`，工具打不开时用户也能自己导回去。
- 写完广播 `WM_SETTINGCHANGE`（`lParam` 为 `"Environment"`），否则新开的终端仍然拿到旧值。已经打开的终端不会更新，要提醒用户重开。

### 常见灾情

| 现象 | 原因 | 处理 |
|---|---|---|
| `ping`、`where` 都找不到了 | 系统 PATH 被覆盖，丢了 `System32` | 补回基本条目：`%SystemRoot%\system32`、`%SystemRoot%`、`%SystemRoot%\System32\Wbem`、`%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\` |
| 所有自己装的命令都不见了 | `setx` 截断或某个安装程序覆盖了 PATH | 从三处找回：还没重启的进程（资源管理器、开着的终端）的环境里有旧 PATH；全盘扫描的结果；常见程序的默认目录 |
| 输入 `python` 弹出应用商店 | `%LocalAppData%\Microsoft\WindowsApps` 里有占位程序 | 让垫片排在这个目录前面。不能删掉这个目录，`winget` 也在里面 |
| `java -version` 与 `JAVA_HOME` 对不上 | Oracle 安装程序把 `javapath` 放在系统 PATH 最前，或把 `java.exe` 放进了 `System32` | 让垫片排到它前面；`System32` 里的只报告 |
| 打开 `cmd` 就报错，或者自动进了某个环境 | conda 之类在 `HKCU\Software\Microsoft\Command Processor` 的 `AutoRun` 里写了命令 | 指向的文件已不存在时停用，同样要记账 |
| `npm` 报“禁止运行脚本” | PowerShell 优先找到 `npm.ps1`，而 [Windows 默认不允许运行脚本](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_execution_policies) | 垫片是 `npm.exe`，自然绕开 |
| `PATHEXT` 被改坏 | 少了 `.EXE` 或 `.CMD` | 补回默认值 |
| PATH 里有引号、重复、已删除的目录 | 历次安装卸载的残留 | 失效的停用，重复的只留第一个；看不懂的不动 |

### 垫片怎么做

- 用真正的 `.exe`，不要用 `.cmd`：批处理会破坏带 `%`、`^`、`&` 的参数，而且很多程序不经过 shell 直接启动 `node`，只认 `.exe`。
- 用硬链接指向同一个程序，靠自身文件名判断身份。Windows 上不能依赖 `argv[0]`，要用 `GetModuleFileName`。
- 没有 `exec`，只能启动子进程、等它结束、转交退出码。照 [CPython 官方启动器](https://github.com/python/cpython/blob/v3.13.0/PC/launcher2.c)的做法：放进作业对象，标志用 `KILL_ON_JOB_CLOSE` 加 `SILENT_BREAKAWAY_OK`，并设置一个 Ctrl-C 处理函数，让子进程自己决定怎么退出。
- `pythonw` 和 `javaw` 需要图形子系统的程序，否则会闪出黑窗口。要单独编译一份。
- `npm`、`npx` 直接用选好的 `node.exe` 去跑 `npm-cli.js`，不要经过 `npm.cmd`。
- `JAVA_HOME` 用目录联接（junction），创建它不需要管理员权限。
- 正在运行的 `.exe` 不能覆盖，但可以改名。升级自身时先把旧的改名，再放新的。

### 双击就能打开

- 从资源管理器双击启动时，这个控制台只属于我们自己：`GetConsoleProcessList` 返回 1。这时直接当作 `codamend open`，并把黑窗口藏起来；从终端里启动的照旧。
- 从网上下载的 `.exe` 带着“来自互联网”的标记，没有签名的会被 SmartScreen 拦下，要点“更多信息”再点“仍要运行”。发布时要写清楚，长远看得签名，或者经 winget、Scoop 分发。

### 命令写给谁

网页和清单里的命令要照抄能用，而 Windows 上照抄的地方不止一种：Windows PowerShell 5.1 不认识 `&&`；`cmd` 不展开 `~`；Git Bash 把反斜杠当转义；各家 AI 工具在 Windows 上用哪种 shell 也不一样。先查清再定写法，能写成一条命令的不要写成两条，路径写全，不用 `~`。

还要看是从哪里运行的。Linux 上最常见的乱法是终端里有 `node`、AI 代理里没有，所以清单里每条命令都在几个入口各找一遍，不一致的写全路径（`overview::uneven`）。Windows 上各个入口的 PATH 天然一样，但是会差在 PowerShell 的配置文件：conda、fnm 常常只在那里面起作用，AI 工具启动的 shell 多半不加载它。

### AI 工具从哪里读规则

文档里写的位置，没有在真机上逐个验证过：`%UserProfile%\.claude\CLAUDE.md`、`.codex\AGENTS.md`、`.gemini\GEMINI.md`、`.copilot\copilot-instructions.md`、`.config\opencode\AGENTS.md`；`%AppData%\Zed\AGENTS.md`、`%AppData%\devin\AGENTS.md`、`%AppData%\Block\goose\config\`。WSL 里是另一个家目录，那边要用 Linux 版。

### 缓存在哪

和 Linux 不同，多数在 `%LocalAppData%`：`npm-cache`、`pip\Cache`、`uv\cache`、`Yarn\Cache`、`pnpm\store`、`go-build`；`%UserProfile%` 下的 `.bun\install\cache`、`go\pkg\mod`、`.gradle\caches`、`.m2\repository` 一样。没有在真机上验证过。

### 编译环境

- 依赖 `aws-lc-sys`（TLS 用）在 x64 上[需要 NASM](https://aws.github.io/aws-lc-rs/requirements/windows.html)。不想装就设 `AWS_LC_SYS_PREBUILT_NASM=1`，用它自带的预编译文件。arm64 需要 clang-cl。
- 发布版要静态链接 C 运行库（`-C target-feature=+crt-static`），否则在没装 VC++ 运行库的机器上启动不了。

### 其他要认识的安装

- 版本管理器：nvm-windows、fnm、Volta、pyenv-win、uv、conda、Scoop、Chocolatey、winget、jabba。
- 新的 [Python 安装管理器](https://docs.python.org/3/using/windows.html)：命令放在 `%LocalAppData%\Python\bin`。旧的官方安装包在 `%LocalAppData%\Programs\Python\PythonXY`。
- Python 会在注册表 `Software\Python` 下登记自己（PEP 514），可以用来补充扫描结果。
- 用 `.exe`、`.msi` 安装包装的，登记在注册表的“已安装的应用”里，一共三处：`HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall`、`WOW6432Node` 下的同一位置、`HKCU` 下的同名项。名称、版本、安装目录、卸载命令都在那里，既能补充扫描，也能分清一份工具是安装包装的，还是 Scoop、nvm-windows、fnm 这类装的，后者多半不在里面。winget 和 Chocolatey 常常也是替你运行这些安装包，两边都会出现，归属要再核对。“安装目录”一栏可能是空的，要能退回到各家自己的登记项。这一条没有在真机上验证过。
- conda 会往 PowerShell 的配置文件里写初始化代码，这里可以复用 `rc.rs` 的思路。

### 容易漏掉的

- 用户名里有中文或空格。每个路径都要过一遍，包括写进 `pyvenv.cfg` 的。
- Windows PowerShell 5.1 读管道时不按 UTF-8 解码，`--json` 的输出要把非 ASCII 字符转义。
- 测试必须能指定另一个注册表根，例如 `HKCU\Software\codamend-test\Environment`，不能拿自己机器的真 PATH 做实验。

---

## macOS

和 Linux 很接近，`probe`、`rc`、`rescue` 基本可以直接用。要处理的差别：

- **登录 zsh 会重排 PATH。** `/etc/zprofile` 会调用 `path_helper`，[把 `~/.zshenv` 里加的目录挪到系统目录后面](https://gist.github.com/Linerre/f11ad4a6a934dcf01ee8415c9457e7b2)。现在的做法是 `.zshenv`、`.zprofile`、`.zshrc` 三处都接入，后两处在它之后执行，应该没有问题，但要实测。
- **图形程序不读 shell 配置。** 从程序坞启动的编辑器拿不到终端里的 PATH，是单独的一个入口，要加进探测。
- **`/usr/bin/python3` 和 `/usr/bin/java` 是占位程序。** 没装开发者工具时运行它们会弹出安装窗口。扫描时先确认 `xcode-select -p` 有结果再运行，否则只做静态识别。
- **安装位置：** Homebrew 的 `Cellar`（`/opt/homebrew` 和 `/usr/local` 都要看）、`/Library/Java/JavaVirtualMachines/*/Contents/Home`、`/Library/Frameworks/Python.framework/Versions`。后者是框架结构，根目录的推算方法不同。
- **架构：** `binary_arch` 要认 Mach-O 和通用二进制。Apple 芯片的机器上常混着 x64 的 Node，值得单独加一条诊断。
- **挂载点：** 用 `getmntinfo` 代替 `/proc/mounts`。跳过 `/System/Volumes/Data`，它和根目录是同一份内容，会扫两遍。
- **隐私权限：** 扫描 `~/Documents`、`~/Desktop`、`~/Downloads` 会弹出授权窗口。被拒绝时当作没有权限，跳过并计数。
- **签名：** 下载的程序会被拦下。Apple 芯片要求至少有临时签名，硬链接共用同一个签名，不受影响。
- bash 是 3.2 版。`env.sh` 只用了 POSIX 语法，应该没有问题。
