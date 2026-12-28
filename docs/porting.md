# 移植到 Windows 和 macOS

目前已有 Linux 版，Windows 已实现看清和补缺，真实下载与清理仍待一次性环境验收。Windows 第三步（修复）与 macOS 版待完成。这份文档写给在真机上做移植的人：哪些能直接用，哪些要重写，每个平台有哪些坑。先读 [design.md](design.md)，三条不变量在任何平台都不能放松。

Windows 的真机只读实测与各工具源码核查已写回本文；第三步修复及受限于一次性环境尚未动态跑过的环节仍标明“未验证”。macOS 方案还没有在真机上验证过。

Windows 版可以直接用 [windows-prompt.md](windows-prompt.md) 里写好的提示词开工，它会并行拉起多个子代理，先查证、再开发、再挑错。

## 怎么开工

顺序和 [design.md](design.md) 的“出发点”一样：先看清，再补缺，再修。看清只读磁盘，每个人都用得上，也不会弄坏东西，做完就能单独发布。

1. **（Windows 已完成）** 拆分平台层并在目标机器上打通编译。`sys.rs` 已拆分为 `sys/mod.rs`、`sys/unix.rs`（与原 Linux 版零差异）和 `sys/windows/`（`fs.rs`、`host.rs`、`process.rs`），并新增 `win/`（`registry.rs`、`vars.rs`），在 Windows MSVC + 静态 CRT 下全目标零警告编译通过。
2. **（Windows 已完成）** 先把只读的部分做扎实并单独可发布：`open`（含双击 `FreeConsole` 零黑框、`open --pin` 开始菜单快捷方式、只读“环境变量”页）、不带参数的 `codamend`、`have`、`agents`、`scan`、`doctor` 与 `clean` 只读报告。已在真实 Windows 机器上与独立 PowerShell 磁盘/注册表枚举脚本逐项对账验收。
3. **（Windows 已实现，待一次性环境验收）** `install`、`adopt`、包管理器补装、按目录清缓存和孤立环境隔离，见下方“补缺”。
4. 最后做 `rescue`。先写“改完不对就还原”，后写“怎么改”。
5. 照着 `tests/e2e/` 搭一个能反复弄乱、反复重置的环境。Windows 11 家庭版原生没有 Windows Sandbox，公开仓库在 GitHub 账号存在账单锁定时也无法分配 `windows-latest` 运行器，因此 Windows 测试分两层：本地单测强制通过参数或环境变量（如 `CODAMEND_TEST_REG_ROOT`）把注册表根换到 `HKCU\Software\codamend-test\...`，文件实验限在 `%TEMP%` 临时目录；改真实 `HKLM`/`HKCU\Environment`、装卸 `.msi`、提权、新建普通账户的破坏性端到端测试只在一次性虚拟机快照、Sandbox 或解锁后的 `windows-latest` 中运行，脚本首行必须检查一次性环境哨兵，发现开发机工作区立即拒绝退出。macOS 用虚拟机快照。

## 哪些能直接用

| 部分 | 情况 |
|---|---|
| `version.rs` `project.rs` `resolve.rs` `model.rs` `ui.rs` `git.rs` | 主逻辑与平台无关。Windows 上 `model::Install::exclusive` 不能看 `include/node`（官方 Node `.zip` 和 `.msi` 均不带它，改看 `node_modules\npm` 或 `nodevars.bat`，并把 `C:\Program Files\Microsoft` 这类混装其他软件的公共厂商父目录排除在外）；`resolve::Shelf::bins` 要把版本目录本身纳入候选（Node 和 Python 无 `bin` 层）；`ui.rs` 拼命令要区分命令位和参数位 |
| `overview.rs` | 流程可以用。`BINS`（程序常放、却不一定在 PATH 里的地方）要换；`spell` 写出来的命令面向 Windows PowerShell 5.1（兼容 PS 7），见下面“命令写给谁”；`npm_open` 在 Windows 上看实际全局 `prefix`（官方 `.msi` 默认是普通用户可写的 `%AppData%\npm`，不能看 `root\lib`） |
| `pkgs.rs` | 读元数据的部分可以用，`RECORD` 无论 `CRLF`（pip）还是 `LF`（uv）内部路径都用 `/`。Windows 上 Python 全局、虚拟环境以及 conda 的基础环境和所有命名子环境，包都在 `<root>\Lib\site-packages`（均无 `lib/pythonX.Y`；conda 在 Python 3.15+ 另支持 `lib\python\site-packages`；`pip --user` 在 `%AppData%\Python\PythonXY\site-packages`，无点号）。npm 全局包不止一处：只有官方 `.msi` 写了内置 `npmrc` 才在 `%AppData%\npm\node_modules`；官方 `.zip` 及 `nvm-windows`、`fnm`、`mise` 默认直接在 `<node_root>\node_modules`（无 `lib\` 和 `bin\`）；Scoop 在 `persist\<pkg>\bin\node_modules`；Volta 在 `%LocalAppData%\Volta\tools\image\packages`；pnpm 全局默认在 `%LocalAppData%\pnpm\global`。`pkgs::born` 不能只找 `/`，要从 `Scripts\activate` 或 `activate.bat` 读盘符路径（跳过含 `$VIRTUAL_ENV` 的转换行），并与展开 8.3 短名、剥去 `\\?\` 后的真实路径比较。共用文件和实际占用大小见下面“包、硬链接与体积测速” |
| `needs.rs` | 判断可以用。给出的命令要换：Windows 官方 Python 没有 `python3.exe`（敲 `python3` 会落到 `WindowsApps` 商店占位程序），一律用 `python`，虚拟环境里是 `Scripts\python.exe`；装包直接调 `python.exe -m pip` 或 `uv.exe`（`uv` 和 `mise` 的 Python 初始没有 `Scripts\pip.exe`，且经 `.cmd` 传 `>=`、`<`、`=` 会被 `cmd.exe` 当成文件重定向）；串联命令与临时前置 PATH 见“命令写给谁” |
| `agents.rs` | 清单可以用。`agents::clean` 必须按 `['/', '\\']` 切分路径（只按 `'/'` 会把长 Windows 路径和所有含中文路径误判丢弃）；清坏变量改写 `$env:VAR = $null`。各工具规则文件位置见下面“AI 工具从哪里读规则” |
| `web.rs` `web/` | 可以用。`sys::peer_uid` 靠 `/proc/net/tcp` 认出连接的主人，macOS 用 `proc_pidfdinfo`，Windows 用 `GetExtendedTcpTable`（端口取低 16 位大端，匹配 `local == client && remote == server` 行）查到进程再比对用户 SID，`OpenProcess` 返回 `ERROR_ACCESS_DENIED (5)` 时必须按非本人连接拒绝（Fail-Closed）；`sys::browse` 换成 `open` 和 `ShellExecuteW`；`add_to_menu` 在另外两个平台做成 `.app` 和开始菜单快捷方式（走 `conhost.exe --headless` 零闪窗）；Windows 下 `act` 只转交参数给命令行版自己，不把网页文本交给 PowerShell |
| `walk.rs` `scan.rs` | 遍历和识别可以用。Windows 上 `node.exe`、`python.exe` 直接在安装根目录（无 `bin`），Java 和 Go 在 `bin`；Python 静态版本读 `<root>\include\patchlevel.h`，Node 扫二进制内嵌的 `nodejs.org/download/release/v<VER>`。必须跳过 `WindowsApps` 商店占位程序及各处垫片和跳板（Oracle `javapath*`、含 `volta-shim.exe` 的 `C:\Program Files\Volta`、`mise\shims`、`fnm_multishells`、`<scoop>\shims`、`chocolatey\bin`、`C:\Program Files\PyManager`、伴 `*.__target__` 的 `%LocalAppData%\Python\bin`、`.local\bin` 下的 `uv.Trampoline`），并对 `pyenv-win` 单版本目录下的 4 个 `python*.exe` 副本按 `(root, Python)` 归并 |
| `owner.rs` | 判断方式可以用，路径特征要补。`USUAL`、`HOMES`、`MOVED`、`SHELVES`、`SYSTEM`、`packaged`、`COMMON`（各盘根目录、`C:\Users`、`C:\Program Files*`）和 `TEMP`（必含 `\AppData\Local\Temp\`，防误认 `%Temp%\bun-node-*\node.exe`）都要换成这个平台的，另把 `C:\Python*`、CI 预装的 `C:\hostedtoolcache\windows` 和 `C:\Miniconda` 纳入可信范围。`behind` 从 PATH 往上找管理器时，Node/Python 往上一层、Java/Go 往上两层；Scoop 的 `current`、`fnm`、`mise` 是目录联接（Junction），`nvm-windows` 的 `%NVM_SYMLINK%` 是目录符号链接（SymbolicLink），`uv` 跳板读 PE 资源 `UV_PYTHON_PATH` 反推。`maker` 读 `conda-meta/history` 的 `# cmd:` 须兼容 `Scripts\conda-script.py`、`Scripts\conda`、`Library\bin\mamba.exe`、`_conda.exe` 和 `constructor` 五种写法；`conda_envs` 读 `environments.txt` 改用 `Path::is_absolute` |
| `journal.rs` | 流程可以用。Windows 新增注册表步骤：记下改动前的内容和**真实类型**（实测用户 `HKCU` 乃至 `windows-latest` 出厂 `HKLM` 的 `Path` 常已是 `REG_SZ`），撤销时严格按原类型恢复，不能硬编码 `REG_EXPAND_SZ` |
| `venv.rs` | macOS 直接可用。Windows 虚拟环境的 `Scripts\python.exe` 是普通 PE 启动器（非符号链接，`carries` 不适用），只需改 `pyvenv.cfg`；`Lib\site-packages` 路径不含版本号，`sites` 从 `pyvenv.cfg` 的 `version_info` / `version` 取次版本号；`is_rigged` 改为检查 `Scripts\` 下的 `python*._pth`、多余 `pyvenv.cfg` 或篡改的 `python3*.dll` |
| `install.rs`、`install/windows.rs` | 按系统选发行文件。Windows 解压后先试跑，再整目录放入。已存在的目标不覆盖，移走失败不回退原地删除 |
| `sys.rs` | 整个重写。`only_root_writes` 和 `is_ours` 在 Windows 要看访问控制列表：`C:\` 根目录下新建的文件夹（含 Server 2025 开启继承的 `C:\`）普通用户可能可写，不能因为路径像就当成管理员放的。`path_dirs` 和 `tool` 只认 PATH 里的绝对路径。`binary_arch` 在 macOS 认 Mach-O 和通用二进制，在 Windows 认 PE（遇到 `0x8000001B` `APPEXECLINK` 先用 `FSCTL_GET_REPARSE_POINT` 取目标路径再读 PE）。`disk_usage` 在 Windows 用目录级 `FileIdExtdDirectoryInfo` 取 `AllocationSize` 与 128 位 `FileId`。`foreign_mounts`、`account`、`other_user`、`reserve` 要换实现；`crowding` 在 macOS 用 `getloadavg`，Windows 看 CPU 使用率。`run_apart`（及 Windows 的 `capture`）用带 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的作业对象，主进程退出或中断时子进程跟着结束；macOS 没有 `PR_SET_PDEATHSIG`。`hold` 在 Windows 用 `SetConsoleCtrlHandler`；`run_on_screen` 在 macOS 用 `openpty`，Windows 用 ConPTY。`lineage` 在 macOS 用 `proc_pidinfo`，Windows 用 `CreateToolhelp32Snapshot`；`given_env` 在另外两个平台返回空；`typed` 在 macOS 用 `KERN_PROCARGS2`（系统自带的 shell 可能不给看，要实测），Windows 返回假。`scratch` 在另外两个平台没有 `/dev/shm`。Windows 内部调 `cmd.exe` 一律带 `/d` 跳过损坏的 `AutoRun` |
| `probe.rs` `rc.rs` | macOS 可用，但 `probe.rs` 里认 `exec` 换掉 shell 的那一段靠 `/proc` 找父进程，见上一行。Windows 上基准 PATH 来自注册表，这两块用来核对并处理 PowerShell 5.1（`WindowsPowerShell`）与 7（`PowerShell`）下的 `profile.ps1`（`AllHosts`）和 `Microsoft.PowerShell_profile.ps1`（`CurrentHost`），“文档”目录必须经 `FOLDERID_Documents` 解析以兼容 OneDrive 重定向 |
| `shim.rs` | 选版本的规则可以用。macOS 除 `typed` 外可直接用；Windows 在 PowerShell 配置里实现同一套规则，其中 `fnm use system` 的会话联接指向哨兵 `Z:\_fnm_\Nothing\Should\Be\Here\installation`（无 `bin` 层），`pyenv-win` 的 `PYENV_VERSION` 多版本以空格分隔，`conda` 激活后在 `CONDA_PREFIX` 根、`Scripts\`、`Library\bin\` 下找命令（Windows `conda run` 不设 `CONDA_ROOT`） |
| `clean.rs`、`clean/windows.rs` | Windows 按真实目录去重，复核入口、进程映像和静态引用。允许清理有把握的缓存，孤立环境另走 `win/orphans.rs`。不合并或卸载运行时 |
| `refs.rs` | 判断方式可以用，要看的地方得换：Windows 是计划任务、服务、快捷方式、`.cmd` 脚本、`App Paths` 注册表项和各编辑器在 `%AppData%` 里的配置；macOS 是 `~/Library/LaunchAgents`、`/Library/LaunchDaemons` 和 `~/Library/Application Support`。没看过的地方要写进提示里，不能说“没人用” |

---

## Windows

### 和 Linux 最大的不同

Windows 的 PATH 是**数据**，存在注册表的两个地方：

- 系统：`HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment`
- 用户：`HKCU\Environment`

新会话的环境块由 `userenv.dll!CreateEnvironmentBlock` 生成，实测有三条硬规则：

1. **只有 `Path` 拼接，其余变量全部是用户覆盖系统。** `Path`（及遗留的 `LibPath`、`Os2LibPath`、`AutoexecPath`）按 `<系统展开值>;<用户展开值>` 拼接，[用户的永远排在系统的后面](https://devblogs.microsoft.com/oldnewthing/20231212-00/?p=109137)。**`PATHEXT` 不拼接**：用户在 `HKCU\Environment` 写 `PATHEXT=.PY` 会直接抹掉系统的 `.COM;.EXE;.BAT;.CMD`。
2. **系统键里不能写 `%ProgramFiles%`。** `CreateEnvironmentBlock` 先加载 `HKLM`（同键内先 `REG_SZ` 后 `REG_EXPAND_SZ`），此时只有 `SystemRoot`、`SystemDrive` 就绪，`ProgramFiles`、`ALLUSERSPROFILE` 与 `HKCU` 变量都是在这之后才注入的。因此 `HKLM` 的 `REG_EXPAND_SZ` 里写 `%SystemRoot%` 会展开成 `C:\Windows`，写 **`%ProgramFiles%` 或引用用户变量则原样保留字面量不展开**；到了 `HKCU` 阶段才都能展开（其中 `TEMP`/`TMP` 会被系统转成 `ADMINI~1` 这类 8.3 短路径）。一旦某个值被写成了 `REG_SZ`，`%变量%` 完全不展开。
3. **用户目录里的垫片赢不了系统 PATH。** 只要 `C:\Program Files\nodejs`、Oracle `javapath`、Temurin 或 `C:\Program Files\Volta` 在系统 PATH 里，加到用户 PATH 的任何东西都排在它们后面。这就是 Windows 上版本管理特别难做的根源。

### 让垫片赢

不要把 `%USERPROFILE%\.codamend\shims` 加进系统 PATH。那是普通用户能写的目录，放进系统 PATH 等于让任何普通程序都能替换管理员和系统服务要执行的命令。

有两种做法，需在一次性环境里动态验证后再定（**甲、乙在普通终端、提权终端、`SYSTEM` 计划任务和另一标准用户下的实测目前未验证，留待第三步查证**）：

**甲：把垫片放在受保护的目录。** 在 `C:\Program Files\codamend\shims` 放一份很小的垫片，把这个目录加到系统 PATH 最前面。

- **写入系统 `HKLM` `Path` 时必须写字面路径 `C:\Program Files\codamend\shims`**，不能写 `%ProgramFiles%\codamend\shims`（系统键展开时 `ProgramFiles` 尚未注入）。
- 原来的条目一条不动，服务、计划任务、其他用户都不受影响。
- 垫片只看**当前用户**自己的 `.codamend`，没有就转给 PATH 里的下一个。SYSTEM 账户没有这个目录，自然落到原来的程序上。
- 已经提权的进程里，不要去运行用户目录里的程序，直接用系统那份，否则等于给普通程序开了提权的口子。
- Node 和 Go 的安装包升级时把自己加在末尾，不影响我们。Oracle 的 `javapath`、Temurin `.msi` 和 Volta `.msi` 会插到系统 PATH 最前，要由诊断发现。

**乙：把运行时条目挪到用户 PATH。** 找出系统 PATH 里的 `C:\Program Files\nodejs`、JDK 的 `bin`、`javapath`、`Volta`，移到用户 PATH，排在垫片后面。

- 不用往 `Program Files` 里放东西。
- 以 SYSTEM 或其他账户运行的服务、计划任务只看得到系统 PATH，会找不到 `node` 和 `java`。这违反“不丢命令”，除非能证明这台机器上没有这样的用法。

目前倾向甲。两种都只有改系统 PATH 这一步需要管理员权限：单独启动一个提权的子进程，只做这一件事，做完退出。

写 `HKCU` 必须由没有提权的进程来做：用另一个管理员账户提权时，那个进程看到的 `HKCU` 是管理员的，不是用户的。用户拒绝提权时退一步：不动系统 PATH，只报告哪些命令会被系统那份抢先，并说明怎么处理。

### 改注册表的规矩与长度断崖

- **不要用 `setx`。** 它[最多写 1024 个字符](https://learn.microsoft.com/windows-server/administration/windows-commands/setx)，超出的部分直接硬截断写盘，还会把 `REG_EXPAND_SZ` 覆写成 `REG_SZ`。
- **不要用 .NET 的 `SetEnvironmentVariable`。** 它[会强制写成 `REG_SZ`](https://hahndorf.eu/blog/AddingToPathVariable)，`%JAVA_HOME%\bin`、`%SystemRoot%` 从此不再展开。真机上的 `HKCU\Environment\Path`（如过往跑过 `pyenv-win` 安装脚本），乃至 GitHub Actions `windows-latest` 出厂镜像的 `HKLM` `Path`（官方镜像脚本调了 `.NET SetEnvironmentVariable`），实测都已经变成了 `REG_SZ`。
- **读原文用 `RegQueryValueExW`，循环剥除尾部全部 `0u16`。** 禁止不带 `RRF_NOEXPAND` 调 `RegGetValueW`：传 `RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ` 而不带 `RRF_NOEXPAND` 时，它会悄悄展开 `%变量%` 并把类型谎报成 `REG_SZ`。第三方安装器写出的值末尾可能有 0 个、1 个或多个 `0u16`，按 `cbData / 2` 解码后必须剥净尾部所有 `0u16`，写回时附 1 个 `0u16`。
- **记账与撤销必须保留原类型。** 改之前把两个键的原文和真实 `RegType`（`REG_SZ` 或 `REG_EXPAND_SZ`）都记进 `journal.rs`，再另存一份 `.reg`；`undo` 时严格按原类型写回，不能硬编码 `REG_EXPAND_SZ`。
- 写完广播 `WM_SETTINGCHANGE`（`lParam` 为 `"Environment"`），新从资源管理器打开的终端才能拿到新值；已打开的终端和宿主不会自动更新，要提醒重开。（*注：在真注册表 `HKLM`/`HKCU\Environment` 上改写、真实运行 `setx` 截断及广播后各宿主刷新时机的动态实验目前**未验证***。）

各环节的 `PATH` 长度上限与损坏方式经单字符二分实测，存在两条致命断崖：

| 长度阈值（UTF-16 字符） | 损坏方式 |
|---|---|
| `> 1,024` | `setx.exe` 硬截断到 1,024 字符写盘，并把类型改成 `REG_SZ` |
| `> 2,047` | 系统“环境变量”对话框（`sysdm.cpl`）报“此环境变量太大”拒绝保存（GUI 手动弹窗点击**未验证**），老旧 NSIS 安装包有覆写风险；现代内核与终端在 `2,048`、`4,096` 下正常 |
| **`>= 8,192`** | **`cmd.exe` 整条 `PATH` 归零**：`8,191` 时头尾命令均正常，一到 `8,192`，`cmd.exe` 直接把内部 `PATH` 清空（`cmd /d /c path` 只剩 `PATH=`），连排第 1 位的 `System32` 命令也全部找不到；`.bat` 里跑 `set "PATH=%PATH%;..."` 则在 `~8,165+` 字符超命令行上限报 `The input line is too long`（退出码 `255`） |
| **`> 32,714 - exe目录长度`**（约 `32,639 ~ 32,695`） | **所有 Win32 子进程启动猝死**：`ntdll.dll` 启动进程时把 `<exe目录>;C:\Windows\SYSTEM32;C:\Windows\system;C:\Windows;.;<PATH>` 拼进上限 `32,767` `WCHAR` 的 `UNICODE_STRING`，超出 1 个字符，任何子进程（含 `powershell.exe`、`where.exe`）在进 `main()` 前直接以 **`0xC0000017 (STATUS_NO_MEMORY)`** 崩溃（`SearchPathW` 在 `>= 32,767` 报 `ERROR_FILENAME_EXCED_RANGE = 206`；分散在多个变量的总环境块实测 `84,000+` 字符正常） |

### 常见灾情

| 现象 | 原因 | 处理 |
|---|---|---|
| `ping`、`where` 都找不到了 | 系统 PATH 被覆盖丢了 `System32`；或 `PATH` 被改成 `REG_SZ` 导致 `%SystemRoot%` 未展开；或合并后 `PATH >= 8,192` 触发 `cmd.exe` 整条 `PATH` 归零 | 补回基本条目（`%SystemRoot%\system32`、`%SystemRoot%`、`%SystemRoot%\System32\Wbem`、`%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\`），恢复 `REG_EXPAND_SZ`，清理超长冗余项 |
| 新进程启动直接报 `0xC0000017` | 合并后 `PATH` 超过约 `32,640` 字符，触发 `ntdll.dll` `UNICODE_STRING` 溢出 | 紧急去重并移除失效目录，把长度压回安全范围 |
| 所有自己装的命令都不见了 | `setx` 1,024 字符截断或某个安装程序覆盖了 PATH | 从三处找回：还没重启的进程（资源管理器、开着的终端）内存里的旧 PATH；全盘扫描的结果；常见程序的默认目录 |
| 输入 `python` 或 `python3` 弹出应用商店 | `%LocalAppData%\Microsoft\WindowsApps` 里有未装商店占位程序（`0x8000001B` 重解析点指向 `!PythonRedirector` / `AppInstallerPythonRedirector.exe`） | 让垫片排在它前面。不能删这个目录，`winget`、`wt` 也在里面 |
| `java -version` 与 `JAVA_HOME` 对不上，或 Maven/Gradle 报错 | `java.exe`/`javac.exe`/Oracle `javapath` 完全不看 `JAVA_HOME`（设错仍退出码 `0`）；`mvn.cmd`、`gradlew.bat` 在 `JAVA_HOME` 目录不存在或误指 `\bin` 时退出码 `1`，带双引号且含空格（如 `"C:\Program Files\..."`）时触发 `cmd.exe` 引号破裂语法崩溃（`mvn`/`gradle` 真机运行**未验证**） | 让垫片排到 `javapath` 前面并统一 `JAVA_HOME`（`System32` 里的 `java.exe` 只报告）；去掉 `JAVA_HOME` 的引号和末尾 `\bin` |
| `go version`、`go env` 都报 `cannot find GOROOT directory` | `GOROOT` 指向不存在的目录或带了双引号（退出码均为 `2`，连 `go env` 都无法运行）；误指 `\bin` 时 `go build` 退出码 `1` 报 `package fmt is not in std`；指到另一版本报 `does not match go tool version`（双版本真机对跑**未验证**） | Go 自带编译期路径，无需设 `GOROOT`；失效或错指时提示清除 |
| `python -V` 正常，一运行代码就报 `No module named 'encodings'` | `PYTHONHOME` 设错（指向不存在目录、带引号、误指 `\Lib` 或跨版本污染）：**`python -V` 不加载标准库，仍返回退出码 `0`**，`-c` 才以退出码 `1` 报 `init_fs_encoding` 致命错误 | 健康检查必须用 `-c` 不能只跑 `-V`；提示清除全局 `PYTHONHOME` |
| `node`、`npm`、`npx` 一运行就以退出码 `9` 退出 | 全局 `NODE_OPTIONS` 含非法开关、禁入参数（如 `--version`）、未闭合引号，或与当前 Node 版本不兼容的 `--openssl-legacy-provider` | 诊断指出 `NODE_OPTIONS` 具体报错值并建议清除 |
| 打开 `cmd` 或跑 `npm` 脚本就报“系统找不到指定的路径”，或自动进某环境 | `HKCU` 或 `HKLM` 的 `Software\Microsoft\Command Processor\AutoRun` 残留已卸载的钩子（如 `conda_hook.bat`），非交互 `cmd /c` 也会触发（真机写入 `AutoRun` 动态触发**未验证**） | `codamend` 内部调 `cmd.exe` 一律加 `/d`；指向文件已不存在的 `AutoRun` 记账后停用 |
| 打开 PowerShell 红字报错，或 `npm` 报“禁止运行脚本” | `conda`、`fnm` 写了 `$PROFILE` 或命中 `npm.ps1`，而 [Windows 默认执行策略 `Restricted` 禁止运行脚本](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_execution_policies) | 诊断识别 `$PROFILE` 执行策略报错；垫片是 `npm.exe`，自然绕开 `npm.ps1` |
| `PATHEXT` 被改坏或被用户变量覆盖 | 用户在 `HKCU` 设 `PATHEXT` 覆盖了系统值，少了 `.EXE`/`.CMD`、漏了前导点号，或设为空串（为空时 `cmd.exe` 有内置回退，而 PowerShell 和 `where.exe` 无回退，所有不带后缀的命令全挂；`CreateProcessW` 则无视 `PATHEXT` 只补 `.exe`） | 补回默认值 `.COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC` |
| PATH 里有引号、重复、已删除的目录 | 历次安装卸载的残留 | 失效的停用，重复的只留第一个；看不懂的不动 |

### 垫片怎么做

- 用真正的 `.exe`，不要用 `.cmd`：批处理会破坏带 `%`、`^`、`&`、`<`、`>`、`=` 的参数，而且很多程序直接调 `CreateProcessW` 启动 `node`，不看 `PATHEXT` 只认 `.exe`。
- 用硬链接指向同一个程序，靠 `GetModuleFileName` 取自身文件名判断身份（不能依赖 `argv[0]`）。
- 没有 `exec`，只能启动子进程、等它结束、转交退出码。照 [CPython 官方启动器](https://github.com/python/cpython/blob/v3.13.0/PC/launcher2.c)的做法：放进作业对象，标志用 `KILL_ON_JOB_CLOSE` 加 `SILENT_BREAKAWAY_OK`，并设置 Ctrl-C 处理函数，让子进程自己决定怎么退出。
- `pythonw` 和 `javaw` 需要图形子系统（`SUBSYSTEM:WINDOWS`）的程序，否则会闪出黑窗口，要单独编译一份入口。
- `npm`、`npx` 直接用选好的 `node.exe` 去跑 `npm-cli.js`，不要经过 `npm.cmd`。
- `JAVA_HOME` 用目录联接（Junction，`0xA0000003`），普通用户无需管理员权限或开发者模式即可创建。
- 正在运行的 `.exe` 不能覆盖，但可以改名。升级自身时先把旧的改名，再放新的。
- *未验证项（留待第三步查证）*：硬链接 `.exe` 上 `GetModuleFileName` 返回链接自身文件名、PowerShell 5.1/7 中前目录 `.exe` 与后目录 `.ps1` 的命中先后、作业对象在嵌套子进程与 `npm run dev` 长期运行下的 Ctrl-C 退出码清理，均需在第三步开工前实测确认。

### 双击就能打开

- **双击识别不能只看 `GetConsoleProcessList == 1`。** AI 代理、IDE 或脚本以 `CreateProcess(..., CREATE_NO_WINDOW, ...)` 无参数后台调用 `codamend`（取文本总览）时，系统会分配无窗口伪控制台，`GetConsoleProcessList` **同样返回 `1`**。无参数启动必须**同时满足** `GetConsoleProcessList == 1 && GetConsoleWindow() != NULL && GetConsoleMode(stdout) != 0`，才当作 `codamend open`。
- **藏黑窗口必须用 `FreeConsole()`，不能用 `ShowWindow(SW_HIDE)`。** Windows 11 默认将双击控制台程序委托给 Windows Terminal（`OpenConsole.exe` + `WindowsTerminal.exe`），此时 `GetConsoleWindow()` 返回的是 `0×0` 内部 `PseudoConsoleWindow`，实测 `ShowWindow(SW_HIDE)` 返回 `0` 完全无效，Windows Terminal 黑框会一直停在屏幕上。调用 **`FreeConsole()`** 后，`OpenConsole.exe` 与刚弹出的 Windows Terminal 窗口立即自动关闭，主进程继续在后台提供网页服务，且在 `panic = "abort"` 的 `--release` 构建下后续 `println!`/`eprintln!` 仍返回 `Ok(())` 不崩溃。
- **开始菜单快捷方式零闪窗。** `codamend open --pin` 在 `%AppData%\Microsoft\Windows\Start Menu\Programs\codamend.lnk` 用 `IShellLinkW` 创建快捷方式，目标设为 `C:\Windows\System32\conhost.exe`、参数设为 `--headless "<codamend.exe>" open`、图标指向 `<codamend.exe>,0`，实测 `GetConsoleWindow() == 0x0`，点击后 **0 毫秒无闪窗**。
- **下载标记与 SmartScreen。** 浏览器下载的 `.exe` 带有 NTFS `:Zone.Identifier` 备用数据流（`ZoneId=3`）。终端或子进程走 `CreateProcessW` 完全忽略它；资源管理器双击走 `ShellExecuteExW` -> `IAttachmentExecute::CheckPolicy` 返回 `S_FALSE`，在开启 SmartScreen 的标准 Windows 上弹出“Windows 已保护你的电脑”，用户需点 **“更多信息”** 再点 **“仍要运行”**（共 2 下；本机策略已关 SmartScreen，蓝色图形拦截框点击本身**未验证**）。发布说明要写清，经 `winget`、`Scoop` 分发或 `Unblock-File` 可免除，长远需要代码签名。
- **防火墙与跨账户连接隔离。** 只绑定 `127.0.0.1`（及 `[::1]`）走回环伪接口，防火墙开启 `NotifyOnListen=True` 下实测 **0 弹窗、0 建规则**。`web.rs` 用 `GetExtendedTcpTable` 反查客户端 PID 后调 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `OpenProcessToken(TOKEN_QUERY)` + `EqualSid`：同一用户下的普通进程、提权 High-IL 进程、Microsoft Edge 沙盒 `NetworkService` 子进程均能成功读取并匹配 SID；跨账户进程会返回 **`ERROR_ACCESS_DENIED (5)`，必须按非本人连接直接拒绝（Fail-Closed）**，绝不能映射成 `None` 放行。
- **关掉网页自动退出。** Edge 实测 F5 刷新 4 ms 内重连不误退；关闭标签页时 `pagehide` 的 `keepalive` `/api/bye` 可靠送达，等当前挂起的 20 秒长轮询归零并过宽限期后，约 **`10~22` 秒**删净 `open.json` 退出 `0`（浏览器崩溃未发 `/api/bye` 则走 2 小时 `IDLE` 兜底）。看门狗调 `std::process::exit(0)` 时后台扫描可能正跑着 `sys::capture`，子进程必须绑入 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 作业对象，防止留下孤儿进程。

### 包、硬链接与体积测速

- **目录级批量取大小与 128 位 `FileId`（`sys/windows/fs.rs`）。** 不要用 `GetCompressedFileSizeW`（对未压缩普通文件漏算簇对齐，且每个文件多开一次路径），也不要逐文件调 `CreateFileW`（7.8 万文件的 `node_modules` 要开 7.8 万个句柄，耗时数秒，还会被杀毒驱动逐个拦截）。定案做法：对目录句柄调 **`GetFileInformationByHandleEx(hDir, FileIdExtdDirectoryInfo)`**，64 KB 缓冲一次批量取回目录内所有文件的真实物理分配 **`AllocationSize`**（对普通双簇文件、MFT 常驻小文件、NTFS 压缩文件、稀疏文件均精确）、**128 位 `FileId`**（配 `VolumeSerialNumber`，同时兼容 NTFS 与 Windows 11 Dev Drive / `windows-latest` `D:` 盘的 **ReFS**）和 `ReparsePointTag`；再对每个包根目录仅抽查 1 个文件的 `FILE_READ_ATTRIBUTES` `FileStandardInfo.NumberOfLinks` 识别外部缓存单次硬链接。递归时必须跳过带 `FILE_ATTRIBUTE_REPARSE_POINT` 的目录（Junction / Symlink），防止重复统计或死循环。实测 3.2 万文件三态硬链接树 8 线程仅 **`74 ms`**（句柄减少 97.5%），7.85 万文件真实 Bun 仓库 **`186 ms`**，比逐文件开句柄快 **10~44 倍**，结果精确到 1 字节。（*注：本机 Defender 实时防护原为关闭状态，Defender 实时开启下的绝对耗时**未验证***。）
- **`WindowsApps` 占位程序识别。** `%LocalAppData%\Microsoft\WindowsApps` 下**所有** MSIX 执行别名（包括正常的 `winget.exe`、`wt.exe`、商店装的真 Python、`pymanager` MSIX 别名）都是 **0 字节 + `IO_REPARSE_TAG_APPEXECLINK (0x8000001B)`**，且对别名本身调 `std::fs::canonicalize` 或 `File::open` 都会报 `os error 1920`。不能凭“0 字节 + `0x8000001B`”一刀切：遍历时筛出 `0x8000001B` 后，用 `CreateFileW(dwDesiredAccess=0, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)` + `DeviceIoControl(FSCTL_GET_REPARSE_POINT)`（零执行、零弹窗）读出 4 个 UTF-16 字符串：
  - `String[1]` 以 **`!PythonRedirector`** 结尾，或 `String[2]` 以 **`\AppInstallerPythonRedirector.exe`** 结尾 → **未安装的应用商店占位程序**，绝不执行，供 `doctor.rs` 诊断；
  - `String[0]` 为 `PythonSoftwareFoundation.Python.3.<X>_qbz5n2kfra8p0` → 商店真 Python，无需提权即可直接打开 `String[2]` 目标路径读 PE 头；
  - `String[0]` 为 `PythonSoftwareFoundation.PythonManager_3847v3x7pw1km` → `pymanager` 路由别名，跳过不作为运行时登记。

### 命令写给谁

Windows 上各家 AI 工具调用的默认 Shell 分成两派：主力 IDE 与多数 CLI（Codex、Gemini CLI、Antigravity、Copilot CLI、Devin、Grok、Droid、Goose、Qoder Agent、VS Code / Cursor 集成终端）走 PowerShell——标准 Windows 10/11 默认未装 PowerShell 7（本机未装，`pwsh.exe` 真机执行**未验证**），全部落到 **Windows PowerShell 5.1 `powershell.exe`**（多数 CLI 还带 `-NoProfile`）；Claude Code、opencode、Kilo CLI、Kimi Code、Crush 走 Git Bash / POSIX；Qwen Code、Cline CLI、Aider 走 `cmd.exe`。

一旦路径带空格、中文、括号 `(x86)`、单引号 `'` 或方括号 `[v1]`，PowerShell 与 `cmd`/Git Bash **不存在通用调用语法**（PowerShell 调用引号路径强制要求前置 `& `，后两者见到行首 `&` 直接报语法错误），因此分两层写：

1. **网页与命令行的补缺、诊断、清理命令统一面向 Windows PowerShell 5.1**（PS 7 严格向上兼容），全路径不用 `~`：
   - **拆分命令位 `cmd_path` 与参数位 `arg`**：仅含字母数字（含中文）及 `\/._-:+` 且不以 `-` 开头时免引号（如 `.venv\Scripts\python.exe`，PS 与 `cmd` 均能直接运行）；其余情况用 PowerShell 单引号包裹并将内部 `'` 写成 `''`（纯字面量，不展开 `$VAR`），**命令位写 `& '...'`，参数位只写 `'...'`（参数位加 `&` 会报错）**。
   - **切目录与串联命令**：跨盘或防 `[v1]` 通配符切目录用 `Set-Location -LiteralPath '...'`；多条命令遇错即停用 **`cmd1; if ($?) { cmd2 }`**（严禁用 PS 5.1 报错的 `&&`，也严禁用前一步失败仍继续往下跑的裸 `;`；挪开不可信 `.venv` 用 `Move-Item -LiteralPath .venv -Destination .venv.old -ErrorAction Stop`）。
   - **装 Python 包直调 `.exe`，禁走 `.cmd`**：Windows 无 `python3.exe`，一律用 `python` 和 `.venv\Scripts\python.exe -m pip` 或 `uv.exe`。实测经 `.cmd` 批处理传 `'pandas>=2,<3'` 时，`cmd.exe` 会把 `=`、`,` 当分隔符、把 `>2` `<3` 当成文件重定向，在当前目录生成垃圾文件 `2` 并报错。
   - **Node 脚本与变量清理**：Node 目录下的 `npm.cmd` 自带 `%~dp0\node.exe` 查找，`node` 不在 PATH 时直接调 `& '...\npm.cmd'` 即可；仅 `%AppData%\npm\*.cmd` 且 `node` 不在 PATH 时才前置 `$env:PATH = 'D:\node;' + $env:PATH; ...`；清坏变量用 `$env:GOROOT = $null`。
2. **写给 AI 的清单（`agents.rs`）路径统一用正斜杠 `/`**：同一份 `CLAUDE.md` 会被 Git Bash 系和 PowerShell 系工具同时读取。无空格无特殊字符的正斜杠路径 `C:/.../codamend.exe` 在 PS 5.1、PS 7、`cmd.exe`、Git Bash 四处全部直通；含空格时写单引号 `'C:/.../python.exe'`，并在清单规则中写明：Windows 用 `python` 和 `.venv/Scripts/python.exe`（不用 `python3`），PowerShell 调用引号路径前加 `& `，PS 5.1 串联用 `; if ($?) { ... }`，清变量用 `$env:VAR = $null`，严禁用 `setx` 或另下 `.msi`/`.exe` 安装包。

入口探测（`probe.rs`）上，注册表合成的基准 PATH 各处一致，但 VS Code、Cursor、Antigravity 会跑 PowerShell `$PROFILE`，带 `-NoProfile` 的 AI 代理不跑——`conda`、`fnm`、`jabba` 常只在 `$PROFILE` 里起作用，两边不一致的命令照样按 `overview::uneven` 写全路径。

项目清单用 `agents --project .` 查询，可以重复指定本地目录。Windows 拒绝 UNC 项目路径。需要 npm 且没有项目级依赖目录时，只有盘点显示 npm 不在 PATH 或入口不一致、选中的 Node.js 旁确实有可信的 `npm.cmd`、项目没有其他包管理器约束，才在项目清单里给出它的完整路径。共享规则不会把一个项目的路径带到另一个项目。`have` 始终查全局。

### AI 工具从哪里读规则

本地 Codex 的可选启动配置由 `agents --codex-hook` 输出。Windows 只生成本地盘符绝对路径，有空格时按 PowerShell 命令位加 `&` 和引号。钩子只执行 `agents --session`，按工作目录选项目。用户在 Codex 中自行审阅，不自动创建或覆盖 `hooks.json`，也不修改终端配置。

按本机实测与上游源码逐个核实，`agents.rs` 在 Windows 上分四类处理（WSL 是独立 Linux 家目录，那边用 Linux 版）：

- **在 `%UserProfile%` 下、与 Linux 相对路径一致的：** `Claude Code`（`.claude\CLAUDE.md`，`CLAUDE_CONFIG_DIR`；注意 `.claude.json` 在家目录根不在 `.claude\` 内）、`Codex`（`.codex\AGENTS.md`，有非空 `AGENTS.override.md` 时只读它，`CODEX_HOME`）、`Gemini CLI` 与 `Antigravity`（共用 `.gemini\GEMINI.md`）、`Copilot CLI`（`.copilot\copilot-instructions.md`，`COPILOT_HOME`，**仅 CLI 读它，VS Code Copilot 插件不读**）、`Grok`（`.grok\AGENTS.md`，`GROK_HOME`，`Claude::Also`）、`Qwen Code`（`.qwen\QWEN.md`，`QWEN_HOME`）、`Kimi Code`（`.kimi-code\AGENTS.md`，`KIMI_CODE_HOME`）、`CodeBuddy`（`.codebuddy\CODEBUDDY.md`，`CODEBUDDY_CONFIG_DIR`，`signs` 排除只有 `logs`/`diagnostics` 的后台目录）、`Qoder`（国际版 `.qoder\AGENTS.md` `QODER_CONFIG_DIR`，**并新增国内版 `Qoder CN` `.qoder-cn\AGENTS.md` `QODERCN_CONFIG_DIR`**；`signs` 排除只有 `browser-connector` 的空壳）、`TRAE CLI`（`.trae\AGENTS.md`，凭 `traecli.toml` 与 Trae IDE 区分）、`Droid`（`.factory\AGENTS.md`）、`Kiro`（`.kiro\steering\codamend.md`，`KIRO_HOME`；`signs` 认 CLI 的 `.kiro\settings` 或 IDE 的 `%AppData%\Kiro\User\settings.json`，避开第三方 `KiroCrew` 的 `.kiro\crew`）、`Augment`（`.augment\rules\codamend.md`，兼查 `%AppData%\Code\User\globalStorage\augment.vscode-augment`）。
- **在 Windows 上仍留在 `%UserProfile%\.config\<tool>`（不走 `%AppData%`）的：** `opencode`（`.config\opencode\AGENTS.md`，`XDG_CONFIG_HOME`，`Claude::Instead`）、`Kilo Code`（`.config\kilo\AGENTS.md`，`XDG_CONFIG_HOME`，`Claude::Instead`——这两者在没有自身规则文件时回退读 `.claude\CLAUDE.md`，**有 Claude Code 时严禁替它们新建文件**）、`Amp`（`.config\amp\AGENTS.md`）、`Crush`（`.config\crush\CRUSH.md`，`XDG_CONFIG_HOME`，检测“用过”须兼查状态目录 `%LocalAppData%\crush`）。
- **迁入 `%AppData%` 或系统“文档”目录的 4 个工具（必须按平台分支）：**
  - `Devin`：**`%AppData%\devin\AGENTS.md`**（`DEVIN_CONFIG_HOME`，`Claude::Also`；未改默认设置前无 `config.json`，`signs` 必须包含 `"cli"`）。
  - `Goose`：**`%AppData%\Block\goose\config\.goosehints`**（同时认 `AGENTS.md`，`GOOSE_PATH_ROOT`）。
  - `Zed`：**`%AppData%\Zed\AGENTS.md`**（忽略 `XDG_CONFIG_HOME`，标志 `settings.json`）。
  - `Cline`：**双轨分裂**——CLI 端在 `%UserProfile%\.cline\rules\codamend.md`（`CLINE_DIR`，标志 `data`）；**VS Code 插件端**在 **`<FOLDERID_Documents>\Cline\Rules\codamend.md`**（必须调 `SHGetKnownFolderPath(FOLDERID_Documents)` 兼容 OneDrive 文档重定向，插件标志查 `%AppData%\Code\User\globalStorage\saoudrizwan.claude-dev`）。
- **扩展 IDE / 插件与手动粘贴（`PASTE`）：** VS Code `GitHub Copilot Chat` 插件读 **`%AppData%\Code\User\prompts\codamend.instructions.md`**（标志 `globalStorage\github.copilot-chat`；顶部**必须带 `---\napplyTo: "**"\n---`** 才会每次对话自动注入，撤销拔除后若只剩该头部应整文件删掉）；`Windsurf` 读 `%UserProfile%\.codeium\windsurf\memories\global_rules.md`（有 **6,000 字符静默截断上限**，合并后超长则跳过并说明）；`Roo Code`（`.roo\rules\codamend.md`）与 `Continue`（`.continue\rules\codamend.md`，`CONTINUE_GLOBAL_DIR`）可兼查对应 VS Code `globalStorage`；`Cursor`（全局 User Rules 存于 `%AppData%\Cursor\User\globalStorage\state.vscdb`）与 `Trae` IDE（`.trae\user_rules` / `.trae-cn`）无全局磁盘 Markdown 文件，维持 `PASTE`；`Aider` 全局只读 `.aider.conf.yml` 不自动加载 Markdown，不入 `TOOLS`。
- *未验证项*：本机未安装的 AI 工具（Zed、Goose、Cline 插件、Kilo/Roo/Copilot/Augment/Continue 插件、Gemini CLI、Copilot CLI、opencode、Qwen、TRAE CLI、Amp、Crush、AWS Kiro IDE、Trae IDE）均据官方文档与源码核定，实装后的首次目录生成与 UI 注入**未在本机实装验证**。

### 补缺

- 按当前程序的 x64 或 arm64 架构选包。Node 的 `win-x64-zip` 索引项对应 `win-x64.zip`。Go 取 `windows-amd64.zip` 或 `windows-arm64.zip`，Temurin 只接受 Adoptium 对应仓库的 Windows JDK ZIP。Python 取 python-build-standalone 的 `pc-windows-msvc-install_only[_stripped].tar.gz`。
- 沿用 `mirror cn` 和自定义镜像。下载先验 SHA-256，解压只认单一顶层目录里的普通文件和目录。禁止设备名、数据流、绝对路径、父目录跳转和链接。下载和首次试跑都在 `installs\.partial\stage-<随机数>`，首启给 120 秒。试跑版本符合、目标不存在才整目录改名。扫描、登记和查询不能采用半成品。
- `install --tool pnpm|yarn|uv` 按白名单用已有 npm 或 pip 安装到数据目录的 `tools`。不运行远程安装脚本，不改全局 PATH。npm 禁用生命周期脚本，pnpm 取 10 系列，旧锁另选兼容版本。uv 只装 wheel。工具缺失时先补工具，重新盘点再给项目依赖命令。
- `clean --orphan` 只处理家目录 `.virtualenvs` 下能用激活记录和 `.project` 确认来历的独立环境。原项目父目录必须仍在固定磁盘上，权限错误、断链、来源不明、夹带源码或正在使用都保留。隔离后复核目录标识、文件名、长度和修改时间，清空前检查引用。无法穷尽动态生成的命令或受保护进程内部的使用情况。Windows 虚拟环境接回方案只涉及 `pyvenv.cfg`，本阶段不执行自动修复。
- 已在 Windows x64 用模拟索引、测试归档、临时目录和新进程验证。真实源站完整下载与安装、杀毒软件占用、arm64 启动及标准账户验收仍待一次性系统，见 `tests/e2e/windows/supplement.ps1`。

### 缓存在哪

Windows 缓存分布在四处，扫描后要按 `canonicalize` 真实路径去重（如 `%UserProfile%\go` 是指向 `D:\gopath` 的联接时避免算两遍）：

- **`%LocalAppData%`：** `npm-cache\_cacache`（及 `_npx`）、`pip\Cache`、`uv\cache`（**禁删父目录 `%LocalAppData%\uv`**，内有 `uv-receipt.json`）、`Yarn\Cache`（1.x）、**`Yarn\Berry\cache`**（Yarn 2/3/4，若有 `.pnp.cjs` 项目需提示删后下次运行要重跑 `yarn install`）、`pnpm\store`、`go-build`、**`node-gyp\Cache`**、**`conda\conda\pkgs`**、`{miniforge3,miniconda3,anaconda3}\pkgs`、`pypoetry\Cache\cache` 与 `pypoetry\Cache\artifacts`（**严禁删父目录 `%LocalAppData%\pypoetry\Cache`**，同级 `virtualenvs\` 存着用户所有虚拟环境）。
- **`%UserProfile%`：** `.bun\install\cache`（禁删 `.bun\install`）、`go\pkg\mod`（**须兼查 `%GOPATH%\pkg\mod` 与 `%AppData%\go\env` 中的 `GOMODCACHE`**，并保留 `used` 检查以保护里面正在运行的 `golang.org\toolchain@*`）、`.gradle\caches`、`.m2\repository`（始终 `Purge::Ask`）、**`.conda\pkgs`**、`{miniforge3,miniconda3,anaconda3}\pkgs`、`scoop\cache`（若纳入 Cargo，只删 `.cargo\registry\cache`、`registry\src`、`git\checkouts`，禁删含 `bin\` 的 `.cargo`）。
- **各本地固定磁盘根目录 `<Drive>:\.pnpm-store`：** 因 NTFS 硬链接不能跨卷，项目在 `D:`、`E:` 盘时 pnpm 自动建 `D:\.pnpm-store\v11`、`E:\.pnpm-store\v11`。调 `pnpm store prune` 时必须把工作目录设到对应盘根（否则只清 `C:` 盘）；且 **`v11\projects\<hash>` 是指向用户真实项目源码根目录的目录符号链接**，删除时绝不能跟随重解析点。
- **`nvm-windows`：** 无持久 `.cache`，仅安装中断时在 `%NVM_HOME%\temp` 残留临时压缩包。

Windows 清理按以下边界执行。

- 清理入口是 `codamend clean --cache <目录>`。网页仅传位置。命令行重新读取已知位置并且复查占用，按真实目录核对用途，直接用长路径和文件句柄预检，先把顶层项挪入临时目录再删除。保留根目录联接，子联接不跟随。只读文件与硬链接分别有回归测试。
- Maven、自定义绝对目录、可能在用的 conda 包、含自动工具链的 Go 模块、Yarn Berry 等只给提示。pnpm 仍有工具或 links 时不自动清，uv 有可用程序时限定 `--cache-dir` 执行 prune。任何入口看不到使用者时保留。
- 进程按可见映像路径检查，脚本、配置、计划任务、服务、App Paths 和快捷方式做静态检查。受限进程及无法解读的命令行仍有盲区，运行时卸载与合并未开放。

### 编译环境

- 依赖 `aws-lc-sys`（TLS 用）在 x64 上[需要 NASM](https://aws.github.io/aws-lc-rs/requirements/windows.html)。不想装就设 `AWS_LC_SYS_PREBUILT_NASM=1`，用它自带的预编译文件。arm64 需要 clang-cl。
- 发布版要静态链接 C 运行库（`-C target-feature=+crt-static`），否则在没装 VC++ 运行库的机器上启动不了。

### 官方安装包与版本管理器

#### 1. 官方安装包、三处 `Uninstall` 与 PEP 514

Windows“已安装的应用”（ARP）登记在三处：`HKLM\Software\Microsoft\Windows\CurrentVersion\Uninstall`、`HKLM\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall`、`HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall`。遍历时**必须跳过 `SystemComponent == 1`（及 `NoRemove == 1`）**的子项（否则会挑中 Python `.exe` 拆出的 9 个子 MSI 或 `Java Auto Updater`）。

- **Node.js 官方 `.msi`：** `Uninstall\{GUID}` 的 `InstallLocation` **恒为空**，必须回退读 `HKLM\Software\Node.js\InstallPath`（32 位在 `WOW6432Node`），用同键 `Version == DisplayVersion` 关联 `{ProductCode}`。
- **Python 传统官方 `.exe`（WiX Burn）：** 引导器实测为 **32 位 i386 PE（`0x014C`）**，单用户装在 `HKCU\...\Uninstall\{BundleGUID}`，**`InstallAllUsers=1` 机器级安装被重定向在 `HKLM\Software\WOW6432Node\...\Uninstall\{BundleGUID}`**。主项同样无 `InstallLocation`，必须由 PEP 514 `Software\Python\PythonCore\<WinVer>\InstallPath` 按 `BundleProviderKey == "CPython-<WinVer>"`（或 `InstalledFeatures\exe == DisplayVersion`）关联，卸载取主项的 `QuietUninstallString`。
- **PEP 514（`Software\Python`）与新版 `pymanager`（PEP 773）：** `uv`（`Astral`）、`pyenv-win -r`、勾选注册的 `conda` 和 `pymanager` 都会写 `Software\Python`。`scan.rs` 可用它补充候选路径，但 `owner.rs` **必须先判各管理器目录特征和 `ManagedByPyManager == 1`**，最后才把 `PythonCore` 归为官方安装包。`pymanager` 的真运行时在 **`%LocalAppData%\Python\pythoncore-<tag>`**（含 `__install__.json`，ARP `HKCU\...\Uninstall\pymanager-<id>` 自带 `--yes` 静默 `UninstallString`）；而 `WindowsApps` MSIX 别名、管理员 `.msi` 目录 `C:\Program Files\PyManager`（含 `pymanager.json`）及 `%LocalAppData%\Python\bin`（644 KB 硬链接启动器，旁伴 `<name>.exe.__target__`，无 `Lib\`）都是路由跳板，扫描必须跳过。
- **JDK 官方 `.msi`（Temurin、Microsoft OpenJDK、Oracle）：** 均有 `InstallLocation`（兜底键 `Software\Eclipse Adoptium\JDK\<ver>\hotspot\MSI\Path`、`Software\Microsoft\JDK\...`、`Software\JavaSoft\...\JavaHome`；Temurin 默认不写 `JavaSoft` 且把 `bin` 插到系统 PATH 最前）。Oracle 的 `Common Files\Oracle\Java\javapath*` 与 `java8path*` 是指向 697 KB `shimconsole.exe` 转发器的 Junction，`canonicalize` 不会解到真 JDK，扫描必须跳过。
- **Go 官方 `.msi`：** 有 `InstallLocation`，自家键在 **`HKCU\Software\GoProgrammingLanguage\installLocation`**（在 `HKCU` 且不是 `Software\Go`）。
- **原生 MSI 静默卸载规范化：** 官方 `.msi` 均无 `QuietUninstallString`，且 Node、Temurin、Microsoft OpenJDK、JRE 8 的 `UninstallString` 写的是 `MsiExec.exe /I{GUID}`（原样执行会弹交互向导）；凡 `WindowsInstaller == 1` 且子键为 `{GUID}`，卸载命令统一写成 **`msiexec.exe /x "{GUID}" /qn /norestart`**。

#### 2. 免启动区分 `winget`、`Chocolatey` 与手动双击安装包

`winget` 和 `Chocolatey` 安装 Node、Python、JDK、Go 时多半直接运行上述官方 `.msi`/`.exe`，在 `Uninstall` 注册表里不留自己的名字，必须靠它们各自的本地账本在毫秒内免启动区分：

- **`winget`：** ① 便携包位于 `%LocalAppData%\Microsoft\WinGet\Packages\<Id>_<Source>`（机器级在 `C:\Program Files\WinGet\Packages` 或 `Program Files (x86)` 同位置），ARP 显式带 `WinGetPackageIdentifier` 与 `WinGetInstallerType = "portable"`（注意：未开开发者模式建不了符号链接或清单设 `ArchiveBinariesDependOnPath: true` 时，winget 跳过 `WinGet\Links` 直接把包目录加进 PATH）；② 调 `.msi`/`.exe` 的包靠**只读解析本地 SQLite 3 `installed.db`**（桌面打包版 `%LocalAppData%\Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState\*\installed.db`，Server/非打包版 `%LocalAppData%\Microsoft\WinGet\State\*\*\installed.db`），用活跃 ARP 子键名转小写匹配 `productcodes` 表（手动双击装的包绝不在库中）；卸载统一用 **`winget uninstall --product-code "<ARP子键>" --exact --silent --disable-interactivity --accept-source-agreements`**。
- **`Chocolatey`（默认 `C:\ProgramData\chocolatey` 或 `%ChocolateyInstall%`，扫描跳过 `chocolatey\bin`）：** 先确认 `lib\<id>\<id>.nuspec` 存在，再匹配三类形态：① 调 `.msi`/`.exe` 的包（其中 `python312` 默认装在 `C:\Python312` 并收紧 ACL 为仅管理员可写，只在 `chocolatey\bin` 放 `python3.12.exe` 垫片）靠 **`.chocolatey\<id>.<ver>\.registry` 明文 UTF-8 XML** 中的 `<KeyPath>` / `<InstallLocation>` 匹配；② 无 ARP 的外部解压包（如 `openjdk` 解压至 `C:\Program Files\OpenJDK\jdk-<ver>`）靠 **`lib\<id>\*.txt`（`*.zip.txt`）** 记录的解压路径前缀匹配；③ `lib\<id>\tools` 便携包按路径前缀直认。卸载须定位实际载荷包并并列带上仅依赖它的同名空元包（如 `choco uninstall python python3 python312 -y`、`choco uninstall nodejs nodejs.install -y`），**绝对禁止加 `-x`**（`python312` 依赖 `vcredist2015`，加 `-x` 会误卸系统 VC++ 运行库）。

#### 3. 其余版本管理器与 CI 预装目录

| 工具 | 默认位置与搬家配置 | 布局、切换与扫描/卸载规矩 |
|---|---|---|
| **`Scoop`** | `%UserProfile%\scoop`、全局 `C:\ProgramData\scoop`；除 `SCOOP`/`SCOOP_GLOBAL` 外**必读 `%UserProfile%\.config\scoop\config.json`（及 `%XDG_CONFIG_HOME%\scoop\config.json`）的 `root_path`/`global_path`** | `current` 为 Junction，扫描跳过 `shims`（`.exe` 目标仅配 `.exe` + `.shim`）。**`nodejs*` 与各 `*-jdk` 在 `shims` 下 0 个垫片**，直接写 `apps\<pkg>\current[\bin]` 入 PATH（JDK 另写 `JAVA_HOME`），`behind` 须同时认 `current` 与 `shims`。`scoop uninstall <pkg>` 会删光该 `<pkg>` 下所有历史 `<ver>` 且删空激活 JDK 的 `JAVA_HOME`，**同一 `apps\<pkg>` 下多 `<ver>` 共存时禁建议 `scoop uninstall`** |
| **`nvm-windows`** | v1.2+ 默认 `%LocalAppData%\nvm` + `C:\nvm4w\nodejs`（旧版 `%AppData%\nvm` + `C:\Program Files\nodejs`）；读 `NVM_HOME` **及 `settings.txt` 的 `root:`** | 无 `versions\node` 与 `bin` 层（`<root>\v20.18.0\node.exe`），双写 `HKLM`/`HKCU`。**`%NVM_SYMLINK%` 是 `mklink /D` 目录符号链接（`0xA000000C`）**，未开开发者模式的非管理员跑 `nvm use` 或卸激活版会弹 UAC；默认版看 `NVM_SYMLINK`，非激活版卸载 `nvm uninstall {v}` |
| **`fnm`** | `%AppData%\fnm`（次选 `.fnm`，忽略 `XDG_DATA_HOME`，搬家看 `FNM_DIR`） | `node-versions\v<ver>\installation\node.exe`（无 `bin`）；会话 Junction 在 `%LocalAppData%\fnm_multishells\*`，**`fnm use system` 指向哨兵 `Z:\_fnm_\Nothing\Should\Be\Here\installation`**；不写注册表全靠 `$PROFILE`；卸载 `fnm --fnm-dir <root> uninstall {v}` |
| **`Volta`** | 数据 `%LocalAppData%\Volta`（`VOLTA_HOME`），垫片 `C:\Program Files\Volta` | `tools\image\node\<ver>\node.exe`（无 `v` 无 `bin`）。MSI 把 **`C:\Program Files\Volta` 插到系统 `HKLM` PATH 最前**，里面的 `node.exe`/`npm.exe` 是 `volta-shim.exe` 的文件拷贝（不在 `shims` 目录，**必须凭同目录 `volta-shim.exe` 跳过**防死循环）；未实现 `volta uninstall node`，不给卸载命令 |
| **`mise`** | 数据 `%LocalAppData%\mise`（`MISE_DATA_DIR`），**全局配置仍在 `%UserProfile%\.config\mise`** | `installs\` 下 Node/Python 无 `bin`（Python 根下合成 `pip.cmd`，初始无 `Scripts\pip.exe`），Java/Go 有 `bin`；实验态真实目录在 `mise\i\<label>-<hash>`；扫描跳过 `mise\shims`（`mise-shim.exe` 拷贝）；卸载 `mise uninstall <tool>@{dir}` |
| **`pyenv-win`** | `%UserProfile%\.pyenv\pyenv-win`（多一层 `\pyenv-win`，脚本按自身相对位置定位） | `versions\<ver>\python.exe`（无 `bin`），单版本复制出 `python.exe`/`python3.exe`/`python3XX.exe`/`python3.XX.exe` 4 个副本需归并；安装脚本会把 `HKCU` `Path` 写成 `REG_SZ`；`PYENV_VERSION` 多版本用空格分隔；卸载 `<root>\bin\pyenv.bat uninstall -f {dir}` |
| **`uv`** | **`%AppData%\uv\python`** 与 **`%AppData%\uv\tools`**（`Roaming`，忽略 `XDG_DATA_HOME`，搬家看 `UV_PYTHON_INSTALL_DIR`/`UV_TOOL_DIR`；仅缓存在 `%LocalAppData%\uv\cache`） | `cpython-<ver>-...\python.exe`（无 `bin`，`Scripts\` 仅 `.empty` 无 `pip.exe`）。**`%UserProfile%\.local\bin\python3.X.exe` 是 47 KB `uv.Trampoline` PE 启动器**（以 `LOAD_LIBRARY_AS_DATAFILE` 读 `RT_RCDATA` `UV_PYTHON_PATH` 识别跳板并反推 `uv\python`）；卸载 `uv python uninstall {dir}` |
| **`conda`** | `%UserProfile%`、`%LocalAppData%`、`%ProgramData%`、`C:\tools` 下的 `{miniconda3,miniforge3,anaconda3}` 及 `C:\Miniconda`（`CONDA` 变量） | 子环境在 `<base>\envs`、`%UserProfile%\.conda\envs`、**`%LocalAppData%\conda\conda\envs`** 及 `.condarc` `envs_dirs`；`conda-meta\history` 含 5 种 `# cmd:` 形态；`conda init` 写 `Command Processor\AutoRun` 与 **`$PROFILE.CurrentUserAllHosts`（`Documents\{WindowsPowerShell,PowerShell}\profile.ps1`）**；NSIS `Uninstall` 无 `InstallLocation`（从 `UninstallString` 反推）；子环境卸载 `<base>\Scripts\conda.exe env remove -y -p "<env>"` |
| **`jabba`** | `%UserProfile%\.jabba`（`JABBA_HOME`） | `jdk\<dir>\bin\java.exe`（有 `bin`），默认别名在 `default.alias`；不写注册表 PATH、无垫片，仅在 `Microsoft.PowerShell_profile.ps1` 加载 `jabba.ps1`；卸载必须写全路径 `<root>\bin\jabba.exe uninstall {dir}`（`system@*` 用 `unlink`） |
| **CI 工具缓存** | `C:\hostedtoolcache\windows`（`RUNNER_TOOL_CACHE` / `AGENT_TOOLSDIRECTORY`） | `windows-latest` 预装的多版本 Node、Python、Temurin JDK、Go 直接解压在此，无 `Uninstall` 注册表项，`owner.rs` 纳入可信目录 |

- *未验证项*：受限于 GitHub Actions 账单锁定与本机家庭版无沙盒，在一次性机器上动态运行各安装器与切换命令（`pymanager install`、`nvm-setup.exe /VERYSILENT`、`VoltaSetup` 写 `HKCU` 类型、`winget` 在 Server 非打包态落盘 `installed.db`、`choco` 动态生成 `.registry`、`pyenv-win`/`Scoop`/`jabba` 动态装卸、新装 conda 在清空 PATH 下跑 `PYTHON_ARGS`、标准账户 `DevMode=0/1` 切换回显，以及 `windows-latest` 直写 `HKLM` 与 `net user` + `seclogon` 无特权子进程实跑）**尚未动态执行（未验证）**，10 任务探测矩阵已就绪于远程分支 `origin/ci/win-probe`。

### 容易漏掉的

- **中文、空格、括号与 8.3 短路径规范化：** 用户名或项目路径常含中文、空格、`(x86)`、`[v1]`、`'`，且 `%TEMP%` 默认展开成 `ADMINI~1` 短名、`std::fs::canonicalize` 又会加上 `\\?\` 前缀。所有路径比对（含写进 `pyvenv.cfg` 的、`pkgs::born`、`owner::is_temp`）都必须走统一的 `sys::real_path` 展开短名并剥除普通盘符前的 `\\?\`。
- **OneDrive 接管“文档”目录：** PowerShell 的 `$PROFILE` 与 Cline VS Code 插件规则都在系统“文档”目录下，开启 OneDrive 备份后会迁到 `%OneDrive%\Documents`，必须调 `SHGetKnownFolderPath(FOLDERID_Documents)`，不能硬拼 `%UserProfile%\Documents`。
- **终端编码与全局 Profile 预置：** Windows PowerShell 5.1 读管道时不按 UTF-8 解码，`--json` 的输出要把非 ASCII 字符转义；另外 `windows-latest` 的全局 `C:\Windows\System32\WindowsPowerShell\v1.0\profile.ps1` 出厂预置了 `$ErrorActionPreference="Stop"`，不带 `-NoProfile` 测试启动入口时要留意。
- **测试隔离红线：** 注册表根必须能通过参数或环境变量换到 `HKCU\Software\codamend-test\Environment`，绝不能拿开发机真实的 PATH 做实验。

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
