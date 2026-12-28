# codamend

点开就看到这台机器上装了什么、缺什么，再一键告诉 AI 去哪里用。管 Node.js、Python、Java、Go，以及各个项目里装过的包。

![总览页：有什么、缺什么、占多少地方](docs/overview.png)

每个新开的 AI 对话都不知道你装过什么，于是又装一遍 Node，又建一个装着 numpy 的环境。时间一长，磁盘上到处是重复的包，终端里是 Node 22，AI 代理里却找不到 `node`。codamend 做三件事：

- **看得见。** 装了哪些版本、哪些包，各在哪里；哪些项目还缺什么；缓存和重复的包占了多少地方。
- **补得上。** 缺的版本、包管理器点一下就装好，本机有的不会再下载。环境乱了也能修，每一步都能撤销。
- **告诉 AI。** 一键把清单写进 Claude Code、Codex、Gemini CLI 等二十多种 AI 工具的规则文件，环境变了自动更新。以后的新对话先用已有的，确实没有才装。

目前支持 **Linux**。**Windows 预览版**可以看清本机环境、补装缺少的版本、登记本地副本、清理缓存并生成 AI 清单。Windows 接管、自动修复和 macOS 版仍在规划中，见 [移植说明](docs/porting.md)。

## 开始用

单个静态文件，不依赖 glibc 版本，也不需要先装好 Node 或 Python。arm64 的机器把下面的 `x64` 换成 `arm64`。

```bash
url=https://github.com/Waitforw1nd/codamend/releases/latest/download/codamend-linux-x64
curl -fLO $url && curl -fLO $url.sha256 && sha256sum -c codamend-linux-x64.sha256
chmod +x codamend-linux-x64
./codamend-linux-x64 open
```

浏览器里会打开一个本地网页。它只听本机，没有网址里的那串令牌谁都看不了，也不联网上传任何东西；关掉网页，程序自己结束。打开只是看，点了按钮才会动手。

第一次要扫描整块磁盘，通常几秒，之后马上就能看到。想以后点图标打开，运行 `./codamend-linux-x64 open --pin`，它会出现在应用菜单里。

### Windows 预览版

下载单个静态链接 C 运行库的 `codamend-windows-x64.exe`，不需要先装 VC++ 运行库、Node 或 Python，**直接双击就能打开**本地网页（启动后自动通过 `FreeConsole` 收起控制台黑框）。浏览器下载的未签名 `.exe` 首次双击遇到 SmartScreen 提示时，点“更多信息 → 仍要运行”，或在 PowerShell 中先执行一次 `Unblock-File .\codamend-windows-x64.exe`。

在 PowerShell 中也可以用命令行：

```powershell
.\codamend-windows-x64.exe open        # 打开本地网页
.\codamend-windows-x64.exe open --pin  # 放进开始菜单，以后点图标零闪窗打开
.\codamend-windows-x64.exe             # 在终端里直接看总览
.\codamend-windows-x64.exe install node@22 python@3.12
.\codamend-windows-x64.exe install --tool pnpm
.\codamend-windows-x64.exe have pnpm
.\codamend-windows-x64.exe clean       # 只看报告
```

补装放在 `%USERPROFILE%\.codamend`，不改 PATH 或默认版本。用输出里的完整路径运行。已有解压的副本时，先核对来源，确认后用 `adopt` 指定那一份 `.exe`。登记会试运行它。想另外下载可以给 `install` 加 `--fresh`，已验证的完整版本仍会复用。网页的“安装”也只补选中的那一项。用 `install --tool` 可以装 pnpm、Yarn 或 uv，前两项需要可用的 Node.js 和 npm，uv 需要带 pip 的 Python。装好后重新盘点，项目依赖命令会带上工具路径。

Windows 版多了专门的**“环境变量”**一页：只读透视系统 `HKLM` 与用户 `HKCU` 两处注册表 `Path` 的真实类型（揪出被写成 `REG_SZ` 导致 `%SystemRoot%` 不再展开的隐患）、字符长度离各条断崖（1024 `setx` 截断、2047 旧面板上限、8192 `cmd` 整条归零、32600 进程启动崩溃）还剩多少、每一条目录是否已删除/重复/被前面的目录或应用商店占位程序抢先，以及 `JAVA_HOME`、`GOROOT`、`PYTHONHOME`、`PATHEXT`、`NODE_OPTIONS`、`cmd AutoRun` 的状态。网页服务只监听本机回环地址 `127.0.0.1`，不弹防火墙提示；关掉网页约 10–20 秒后进程自动结束。

机器在远处、没有桌面也能用：它会打印一行 `ssh -N -L …`，在你自己的电脑上运行，再打开那个网址。不想用网页的话，不带参数运行，就在终端里显示同样的内容。下面都简写成 `codamend`，救援之前终端里还没有这条命令，用 `./codamend-linux-x64` 代替：

```
本机    Node.js 22.24.0（还有 20.20.2、18.20.8） · Python 3.14.11（还有 3.13.5、3.12.16、3.10.22） · Java 21.0.13.1 · Go 1.22.12
        没有 pnpm
包      Python 环境 5 处，954 MB
        node_modules 2 处，388 MB
缺什么  pnpm，1 个项目要用                           npm install -g pnpm
        Node.js 16，1 个项目要用                     codamend install node@16
        3 个项目的依赖没装齐
缓存    351 MB 可以清，最大的是 npm 下载缓存 351 MB  codamend clean
环境    11 个问题，都可以自动修复                    codamend rescue
给 AI   Claude Code、Codex 还不知道本机有什么        codamend agents --write
```

## 告诉 AI

网页上点“写进 AI 工具”，或者：

```bash
codamend agents           # 在项目里看本项目的清单
codamend agents --project ./api --project ./web  # 同时看两个项目
codamend agents --global  # 仍可查看原来的全局清单
codamend have pandas tsc  # 在所有已知环境和项目中查找
codamend agents --write   # 写进本机用过的每个 AI 工具
codamend agents --remove  # 拿掉
```

清单写在各个工具自己的全局规则文件里，夹在两行标记之间，你写的内容一个字不动。你要是在那一段里也加了自己的话，它就不再自动更新。想换成最新的，再运行一次 `--write`。

项目或环境多、清单长时，全局规则只保留查询入口和注意事项。AI 进入项目后用 `codamend agents --project .` 读取对应的运行时、现成的 Python 环境和项目里的 Node.js 依赖。切换项目再查一次就行，不用重写规则。跨项目可以借用其他环境跑一次性脚本，不往里装包。项目自己的依赖仍跟着本项目的声明和锁文件走。

第一次用建议先运行 `codamend scan`。项目查询读取上次盘点的线索和现在的项目文件，最多同时看 4 个项目。没有列出的工具或包，安装前先用 `codamend have` 全局查。

**可选的 Codex 会话启动清单。** 想省掉 AI 第一次查询，可以让本地 Codex 在新会话开始时直接读取当前目录。

```bash
codamend agents --session     # 预览当前目录会注入的正文
codamend agents --codex-hook  # 打印 hooks.json 配置，只输出，不写入
```

1. 先把 codamend 放在固定位置，再生成配置。把输出里的 `hooks.SessionStart` 条目合入 `$CODEX_HOME/hooks.json`，未设置时用用户目录下的 `.codex/hooks.json`。保留其他条目，同一条命令只配置一次。
2. 在 Codex CLI 的 `/hooks` 中核对程序路径并信任这条命令。若 Codex 的全局规则还含有 codamend 清单，`--session` 会留空以免重复。要切换模式，先确认原清单没有手工改动，再用 `codamend agents --remove 文件路径` 仅移除那一处。其他 AI 工具可继续使用原规则。
3. 从项目目录新开会话即可。切换项目后仍可用 `agents --project .`，跨项目照常查 `have`。停用时在 `/hooks` 中禁用该条目。程序移位后需重新生成并审阅配置。详见 [Codex 钩子说明](https://developers.openai.com/codex/hooks/)。

Windows 版会同时查找 `%UserProfile%`、`%AppData%`、系统“文档”目录（兼容 OneDrive 重定向）以及 Qoder CN、Cline / Roo Code / Continue / Augment 等 VS Code 插件的规则位置；生成的清单路径统一用正斜杠 `/` 兼顾 Windows PowerShell 5.1 与 `Git Bash -lc`，写明 Windows 官方命令是 `python` 和 `.venv/Scripts/python.exe`（避免运行 `python3` 触发 `WindowsApps` 应用商店占位程序），并禁止 AI 运行 `setx` 截断 `PATH`。

在一台弄乱的机器上试过：让全新的 AI 对话跑通一个 Node 项目的构建，再用 pandas 画一张图。没有清单的两次里，有一次又建了一个 154 MB 的环境；有清单的四次都直接用了现成的，一个包都没装。

清单不可能列出所有的包，所以还教 AI 装之前先查一下：

```bash
$ codamend have numpy left-pad
numpy
  2.5.5  ~/work/data/.venv，Python 3.12.16   用 ~/work/data/.venv/bin/python 运行
  2.5.5  ~/work/report/.venv，Python 3.13.5  用 ~/work/report/.venv/bin/python 运行
left-pad  本机没有
```

## 环境乱了，救回来

`java -version` 是 21，Maven 编译时用的是另一份；昨天还能跑的虚拟环境今天报错；打开终端先刷几行错误。网页的“环境”那一页列出每个问题，先给你看方案，同意了再动手。用命令也一样：

```bash
codamend doctor           # 诊断，只读
codamend rescue           # 看方案
codamend rescue --apply   # 执行
codamend undo             # 不满意就退回去
```

执行之后，重开终端就能直接用 `codamend`，下载的那份可以删掉。

升级是下载新版，再运行一次 `./codamend-linux-x64 rescue --apply`；没有救援过、只用网页的，运行一次 `open` 就行。选好的默认版本和改动记录都会保留。

下面是在一台故意弄乱的机器上的真实输出（节选）。nvm、fnm、pyenv、conda、uv 都装了，`JAVA_HOME` 是死的，启动脚本里堆着 8 行失效的配置。

救援前：

```
同一条命令在不同入口下的版本
  入口                   node     python3  java       go
  SSH 登录 (bash)        22.24.0  3.14.11  21.0.13.1  1.22.12
  新开终端 (bash)        22.24.0  3.14.11  21.0.13.1  1.22.12
  AI 代理/CI (bash -lc)  —        3.13.5   21.0.13.1  —
  SSH 远程命令 (bash)    —        3.13.5   21.0.13.1  —
```

救援后：

```
救援完成，已重新启动每个入口逐条校验

  入口                   node     python3  java       go
  SSH 登录 (bash)        22.24.0  3.14.11  21.0.13.1  1.22.12
  新开终端 (bash)        22.24.0  3.14.11  21.0.13.1  1.22.12
  AI 代理/CI (bash -lc)  22.24.0  3.14.11  21.0.13.1  1.22.12
  SSH 远程命令 (bash)    22.24.0  3.14.11  21.0.13.1  1.22.12

  诊断    严重 4，警告 8，提示 4  →  严重 0，警告 1，提示 3
  启动报错  2 条  →  0 条
  核对命令  507 条，没有丢失，没有误改
  已复活    ~/work/api/.venv
```

### 它怎么保证不越救越乱

- **版本不变。** 默认版本就是你终端里现在用的那个，修复和升级是两回事。有的入口原来就和终端里不一样，统一之后会变；哪个入口的哪条命令从几变到几，方案里单独列出来，一处不漏，跟着变的 `npm`、`pip` 和 `JAVA_HOME` 也算。
- **不搬动、不下载。** nvm、pyenv、apt 装的东西原地登记，继续用。`nvm use`、`conda activate`、`pyenv shell` 也照常有效，在里面再开一层终端、重新加载 `.bashrc` 都不会变回去。换用别的管理器也一样：fnm、Volta、n、nodenv、pnpm、uv、SDKMAN、jenv、goenv、asdf、mise、proto、Homebrew、direnv 都逐个验收过。
- **以后照旧用它们装和卸。** 你用 nvm 换了默认版本、再把旧的卸掉，codamend 会跟着换过去，并告诉你一声。只卸掉、没有指定新默认时，先用本机最高的版本顶上，命令不会消失，`doctor` 会提醒你选一个。
- **你自己写的包装脚本照旧经过。** `~/.local/bin/node` 这样的脚本可能设了代理或证书，换成别的就丢了，所以这条命令不接管，并告诉你原因。
- **老系统的 `python` 不会被换掉。** 它还是 Python 2 的话，救援后照旧是 Python 2，只在声明了版本的项目里才跟着切换。
- **改完当场验收。** 重新启动每个入口的 shell，把救援前后每一条命令的去向逐条对比。丢了命令、多了报错、版本不对，任何一条都会让它自动全部还原。
- **随时能退。** 每次改动先记账再动手。中途按 Ctrl-C 或关掉终端，会先退回原样再退出；断电了，`doctor` 会告诉你用哪条命令还原。`codamend undo --all` 回到第一次使用之前。
- **来路不明的程序不运行。** 全盘扫描时只看文件内容。跟着仓库、压缩包来的也算来路不明，目录长得和 nvm 一模一样也不运行。自己解压的 JDK 之类会列出来，你点了头才用它。

想知道为什么这样设计，读 [docs/design.md](docs/design.md)。

## 新项目自动共用一套工具

救援之后，`node`、`python3`、`java`、`go` 会按当前目录自动选版本。项目写了要求就满足它，没写就用全局默认，不用再为每个项目装一遍。选版本的开销是每条命令多花 1–2 毫秒。

版本只从大家已经在用的文件里读：`.nvmrc`、`package.json`、`.python-version`、`pyproject.toml`、`.java-version`、`pom.xml`、`build.gradle`、`go.mod`、`.tool-versions`、`mise.toml`、`.prototools` 等。同事不需要装 codamend。

项目的声明默认按“兼容”匹配：写着 `20.11.0`，本机有 `20.19.1` 就直接用，不再多装一份。你在命令里亲手写的版本号则一字不差。完全没有合适的版本时，先用默认版本运行，并提醒你在项目里运行 `codamend install` 补齐。需要一字不差、不满足就报错时，在 `~/.codamend/config.toml` 里写 `match = "exact"`。

## 日常命令

| 命令 | 作用 |
|---|---|
| `codamend open` | 打开网页 |
| `codamend` | 在终端里看有什么、缺什么；在项目目录里还会说会用哪些版本、为什么 |
| `codamend have numpy` | 本机有没有这个包或命令，在哪，怎么用 |
| `codamend scan` | 重新全盘盘点 |
| `codamend which node` | 某条命令会用哪一份、为什么 |
| `codamend use node@20` | 切换全局默认；加 `--project` 只对当前项目生效 |
| `codamend install` | 按当前项目的声明补齐缺的版本 |
| `codamend install java@17` | 本机没有才下载，来自官方源并核对校验和；不改变默认版本 |
| `codamend uninstall node@18` | 删掉 codamend 下载的版本；还有人在用时会拒绝，并列出是谁 |
| `codamend mirror cn` | 改用国内镜像下载 |
| `codamend exec --with node@18 -- npm test` | 只用指定版本跑这一条命令 |
| `codamend adopt ~/jdk/jdk-17` | 用上一份自己解压的安装，不必再下载。`install` 发现本机有这样一份时会先告诉你，仍要另外下载就加 `--fresh` |
| `codamend clean` | 找出重复的副本、没人用的版本和大块缓存 |
| `codamend history` | 看改过什么 |

`scan`、`doctor`、`ls` 都支持 `--json`。`doctor` 发现严重问题时退出码为 2。

> **Windows 第二步**保留原有盘点、诊断、AI 清单、改动记录和撤销功能。支持 `install`、`adopt` 和有边界的清理。环境变量页只读，`rescue` 只能预览。暂不开放 `use`、`exec`、`uninstall`、合并运行时或 `rescue --apply`。

Windows 上运行 `clean` 先看报告。网页的“清理”和 `clean --cache <目录>` 都会重新核对缓存位置及占用。缓存清空后不能撤销。Maven 本地仓库、可能被引用的缓存和用途不明的自定义目录只给提示。

独立虚拟环境只处理 `%USERPROFILE%\.virtualenvs` 下有原项目记录、原项目确已移走且没有发现占用的那部分。确认后用 `clean --orphan <目录>` 移入隔离区，可以用 `undo` 还原。先运行 `clean --purge` 查看清单，确认后再运行 `clean --purge --yes` 永久删除。不能确认的环境留在原位。

Linux 的 `clean` 不带参数时只报告。写上目录才会合并那份重复的副本，`--all` 合并全部：原路径留一个链接，旧脚本照常可用；副本先进隔离区，可以撤销，`codamend clean --purge --yes` 之后才真正删除。内容不完全一样的（例如改过代理设置的 JDK）不合并。

判断有没有人在用时，`clean` 和 `uninstall` 会查：每个入口、项目声明、虚拟环境、指向它的链接、启动脚本、定时任务、系统服务、编辑器和 AI 代理的配置，还有 `~/.local/bin` 这类目录里你自己的脚本。写在别处的它们看不到，所以报告里说的是“没有发现谁在用”，卸载之前请自己再想一想。

## 它会改动什么

只是打开看，除了数据目录（Linux 为 `~/.codamend/`，Windows 为 `%USERPROFILE%\.codamend\`）什么都不动。点了按钮、或者运行带 `--apply`、`--write`、`--pin` 的命令之后，才会改下面这些：

- `~/.codamend/`（Windows 为 `%USERPROFILE%\.codamend\`）：程序本体、登记表、盘点结果、改动记录、下载的版本。
- AI 工具的全局规则文件（`~/.claude/CLAUDE.md`、`~/.codex/AGENTS.md`、`%AppData%\devin\AGENTS.md` 等）：只有你要它写的时候，加一段清单。
- 应用菜单 / 开始菜单快捷方式（`open --pin`）：Linux 写入 `~/.local/share/applications/codamend.desktop`，Windows 写入 `%AppData%\Microsoft\Windows\Start Menu\Programs\codamend.lnk`，均可经 `codamend undo` 撤除。
- 启动脚本（Linux，`.bashrc`、`.profile`、`.zshrc` 等）：加几行接入语句。失效的行变成注释并保留原文。结构看不懂的文件，除了接入语句一行都不动。
- 失效的虚拟环境（Linux）：重新接上小版本相同的 Python，已装的包不动。
- `~/.local/bin` 等目录里已经断掉的链接（Linux）。
- 以 root 运行时（Linux），还包括 `/usr/local/bin` 里断掉的链接，和被改指到别处的 `/usr/bin/python3`。

想让终端打开得更快，可以在救援时停用旧版本管理器的加载语句：`codamend rescue --apply --retire all`。它们装的版本照常使用。

彻底移除：先 `codamend undo --all`，再删掉 `~/.codamend`。用 codamend 下载的版本也在这个目录里，会一起删掉，撤销完成时会列出是哪几个。

## 支持哪些系统

- **Linux**：x64 版在 44 个系统上逐个验收过（Debian、Ubuntu、Kali、Fedora、CentOS、Rocky、Alma、Oracle Linux、Amazon Linux、openEuler、Anolis、openSUSE、Arch、Manjaro、Alpine、Void，最老到 CentOS 7 和 Debian 10；PATH 由镜像给出的开发容器也单独测过）。arm64 版在虚拟机里的 Debian 13 和 Alpine 3.22 上走过完整流程，还没有在真机上跑过。
- **Windows（第二步预览版）**：支持 Windows 10 / Windows 11 x64，已在真机完成只读盘点、环境变量透视、诊断、双 Shell AI 清单与网页服务验收；补装和清理有本机隔离单测。四类真实下载、受限账户及 ARM64 实机运行尚未验收。

## 已知限制

- cron 和 systemd 不读任何 shell 配置，任务里要写绝对路径，例如 `/home/你的用户名/.codamend/shims/node`。
- fish 的 `config.fish` 只会加上接入语句，不分析里面的失效配置。
- 把 `nvm` 写成“用到才加载”的函数时，救援后 `nvm use 18` 照常有效，但 `nvm deactivate` 和 `nvm use system` 不起作用，用的仍是默认版本。
- 终端里用 `nvm use`、`export PATH=…` 临时切换的版本，只在这个终端和它直接启动的程序里有效。自己又加载一遍 `nvm.sh` 的脚本和 git 钩子、`sudo env "PATH=$PATH" …` 里，用的是项目声明的或默认的版本。要固定下来，运行 `codamend use node@18 --project`。
- 脚本、`bash -c` 和 `ssh 主机 '命令'` 里，`nvm use` 到 nvm 自己的默认版本时认不出来，用的是项目声明的或 codamend 的默认版本。改用 `nvm exec 20 命令`，或把 nvm 的默认版本也换掉。终端里敲的不受影响。
- 救援后 `nvm current` 会显示 `system`，想知道实际用哪个，运行 `codamend which node`。
- 启动脚本在加载 nvm 之后，对某些交互式终端提前 `return` 的（例如 `[[ -n $CURSOR_AGENT ]] && return`），那些终端里仍用 nvm 的版本。把这一句挪到加载 nvm 之前就好。
- nushell 等其他 shell 不会自动接入，`doctor` 会说明怎么手动加。
- 只管理 Node.js、Python、Java、Go，不碰 Rust、Ruby、PHP、.NET。
- 放在项目目录里的 Node、JDK 会列出来，但不会自动拿来用：分不清是你放的，还是跟着仓库来的。确实要用，运行 `codamend adopt <目录>`。
- 名字没法原样写出来的目录不会列出来，`scan` 会说跳过了几处：不是 UTF-8 编码的（多半是从旧系统拷来的中文名），和带着换行之类字符的。
- 只认得出声明在 `package.json`、`requirements.txt`、`pyproject.toml`、`Pipfile` 里的依赖缺没缺，Go 和 Java 的依赖用到时会自己下载，不列。
- Cursor 和 Trae 没有可靠的全局规则文件，网页上会提示你把清单复制进它们的设置里。
- Alpine 和 glibc 低于 2.28 的老系统（CentOS 7、Amazon Linux 2 等）上，Node 来自 Node 项目的 [unofficial-builds](https://unofficial-builds.nodejs.org/)，官方版在那里启动不了。
- Node 25 起需要系统里有 `libatomic`，精简过的系统可能没有。安装时会告诉你要补哪个包。
- Java 的版本和校验信息只来自 [Eclipse Adoptium](https://adoptium.net) 的接口，那里不可用时 `codamend install java` 会失败，已装的版本不受影响。

## 开发

```bash
cargo test                      # 单元测试
scripts/build-static.sh         # 构建 Linux 静态发布版，产物在 dist/
tests/e2e/run.sh                # 在容器里真实弄乱、救援、验收、撤销，需要 Docker
tests/e2e/run.sh rescue shells  # 只跑其中几组
tests/e2e/run.sh fedora:43      # 在某个发行版的镜像里走一遍基本流程
tests/e2e/run.sh versions@debian:13-slim  # 逐个版本安装并使用，下载量大
```

Windows 编译设 `AWS_LC_SYS_PREBUILT_NASM=1`，发布版加 `RUSTFLAGS="-C target-feature=+crt-static"` 静态链接 C 运行库。Windows 单元测试通过 `CODAMEND_TEST_REG_ROOT` 将注册表根隔离到 `HKCU\Software\codamend-test\...`，文件实验全部在 `%TEMP%` 临时目录内完成，绝不改动开发机真实 `Environment`；`tests/e2e/windows/` 中的破坏性脚本带有一次性环境哨兵拦截，仅在一次性虚拟机或 CI `windows-latest` 中运行，开发机只读验收用 `tests/e2e/windows/readonly-host-audit.ps1`。

## 许可证

[MIT](LICENSE)。网页的样式取自 Coda，图标取自 [Tabler Icons](https://tabler.io/icons)，也都是 MIT，见 [web/licenses.txt](web/licenses.txt)。
