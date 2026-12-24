# 移植到 Windows 和 macOS

目前只有 Linux 版。这份文档写给在真机上做移植的人：哪些能直接用，哪些要重写，每个平台有哪些坑。先读 [design.md](design.md)，三条不变量在任何平台都不能放松。

文中的 Windows 和 macOS 方案**还没有在真机上验证过**，它们是起点，不是结论。带链接的是查证过的事实。

## 怎么开工

1. 在目标机器上 `cargo build`，把编译不过的地方补齐。`sys.rs` 是主要的一处，其余见下表。
2. 先只做只读的部分：`scan`、`doctor`。拿几台真实的乱机器跑，确认诊断准确。
3. 再做 `rescue`。先写“改完不对就还原”，后写“怎么改”。
4. 照着 `tests/e2e/` 搭一个能反复弄乱、反复重置的环境：Windows 用 Sandbox 或虚拟机快照，macOS 用虚拟机快照。

## 哪些能直接用

| 部分 | 情况 |
|---|---|
| `version.rs` `project.rs` `resolve.rs` `model.rs` `agents.rs` `ui.rs` | 与平台无关 |
| `walk.rs` `scan.rs` | 遍历和识别可以用。起点目录、跳过名单、可执行文件名要换：Windows 是 `node.exe`，而且常常直接放在安装目录里，没有 `bin` 这一层 |
| `owner.rs` | 判断方式可以用，路径特征要补 |
| `journal.rs` | 流程可以用。Windows 要新增一种步骤：注册表值，要记下改动前的内容**和类型** |
| `venv.rs` | macOS 直接可用。Windows 的虚拟环境没有链接，只需改 `pyvenv.cfg` |
| `install.rs` | 源的地址不变，文件名和压缩格式要换。目前写死了 `linux` |
| `sys.rs` | 整个重写。`binary_arch` 只认 ELF，`foreign_mounts` 读 `/proc/mounts`，`account` 和 `other_user` 读账户库，`reserve` 用的 `fallocate` 只有 Linux 有 |
| `probe.rs` `rc.rs` | macOS 可用。Windows 上 PATH 不在启动脚本里，这两块只用来处理 PowerShell 配置 |
| `clean.rs` | `in_use` 靠 `/proc` 判断目录是否正被使用，两个平台都要换实现。换好之前不要开放合并和删除 |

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

建议的做法：

1. 找出系统 PATH 里属于运行时的条目，例如 `C:\Program Files\nodejs`、各种 JDK 的 `bin`、Oracle 的 `javapath`。
2. 把它们从系统 PATH **移到**用户 PATH，排在垫片后面。命令一条不丢，只是换了位置。
3. 只有这一步需要管理员权限。单独启动一个提权的子进程，只做这一件事，做完退出。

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
| `java -version` 与 `JAVA_HOME` 对不上 | Oracle 安装程序把 `javapath` 放在系统 PATH 最前，或把 `java.exe` 放进了 `System32` | 按上面的办法移动；`System32` 里的只报告 |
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

### 其他要认识的安装

- 版本管理器：nvm-windows、fnm、Volta、pyenv-win、uv、conda、Scoop、Chocolatey、winget、jabba。
- 新的 [Python 安装管理器](https://docs.python.org/3/using/windows.html)：命令放在 `%LocalAppData%\Python\bin`。旧的官方安装包在 `%LocalAppData%\Programs\Python\PythonXY`。
- Python 会在注册表 `Software\Python` 下登记自己（PEP 514），可以用来补充扫描结果。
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
