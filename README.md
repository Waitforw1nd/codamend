# codamend

盘点、收编并修复本机的开发工具链：Node.js、Python、Java、Go。

AI 编程让每个项目都可能顺手装一套工具链。时间一长，终端里是 Node 22，AI 代理里却找不到 `node`；`java -version` 是 21，Maven 编译时用的是另一份；昨天还能跑的虚拟环境今天报错；打开终端先刷几行错误。codamend 把这些救回来，并让以后的项目都共用同一套工具。

目前支持 **Linux**。x64 版在 44 个系统上逐个验收过：Debian、Ubuntu、Kali、Fedora、CentOS、Rocky、Alma、Oracle Linux、Amazon Linux、openEuler、Anolis、openSUSE、Arch、Manjaro、Alpine、Void，最老到 CentOS 7 和 Debian 10。PATH 由镜像给出的开发容器也单独测过。arm64 版在虚拟机里的 Debian 13 和 Alpine 3.22 上走过完整流程，还没有在真机上跑过。

Windows 和 macOS 版还没做，移植要点见 [docs/porting.md](docs/porting.md)。

## 安装

单个静态文件，不依赖 glibc 版本，也不需要先装好 Node 或 Python。arm64 的机器把下面的 `x64` 换成 `arm64`。

```bash
url=https://github.com/Waitforw1nd/codamend/releases/latest/download/codamend-linux-x64
curl -fLO $url && curl -fLO $url.sha256 && sha256sum -c codamend-linux-x64.sha256
chmod +x codamend-linux-x64
./codamend-linux-x64 rescue
```

不带 `--apply` 时什么都不改。第一次使用时还没有 `codamend` 这个命令，下文的例子先用 `./codamend-linux-x64` 代替。执行救援后，程序会把自己放进 `~/.codamend/bin`，重开终端就能直接用 `codamend`，下载的那份可以删掉。

升级也是这几步：下载新版，再运行一次 `./codamend-linux-x64 rescue --apply`。选好的默认版本和改动记录都会保留。

## 三步救回来

```bash
codamend scan             # 全盘盘点，通常几秒
codamend doctor           # 诊断，只读
codamend rescue           # 看方案
codamend rescue --apply   # 执行
codamend undo             # 不满意就退回去
```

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
- **来路不明的程序不运行。** 全盘扫描时只看文件内容，要登记得由你确认。

想知道为什么这样设计，读 [docs/design.md](docs/design.md)。

## 新项目自动共用一套工具

救援之后，`node`、`python3`、`java`、`go` 会按当前目录自动选版本。项目写了要求就满足它，没写就用全局默认，不用再为每个项目装一遍。选版本的开销是每条命令多花 1–2 毫秒。

版本只从大家已经在用的文件里读：`.nvmrc`、`package.json`、`.python-version`、`pyproject.toml`、`.java-version`、`pom.xml`、`build.gradle`、`go.mod`、`.tool-versions`、`mise.toml`、`.prototools` 等。同事不需要装 codamend。

项目的声明默认按“兼容”匹配：写着 `20.11.0`，本机有 `20.19.1` 就直接用，不再多装一份。你在命令里亲手写的版本号则一字不差。完全没有合适的版本时，先用默认版本运行，并提醒你在项目里运行 `codamend install` 补齐。需要一字不差、不满足就报错时，在 `~/.codamend/config.toml` 里写 `match = "exact"`。

再把规则交给 AI 代理，让它们不再自己装工具链：

```bash
codamend agents --write ~/.claude/CLAUDE.md
codamend agents --write ~/.codex/AGENTS.md
```

## 日常命令

| 命令 | 作用 |
|---|---|
| `codamend` | 当前目录会用哪些版本、为什么 |
| `codamend which node` | 某条命令会用哪一份、为什么 |
| `codamend use node@20` | 切换全局默认；加 `--project` 只对当前项目生效 |
| `codamend install` | 按当前项目的声明补齐缺的版本 |
| `codamend install java@17` | 本机没有才下载，来自官方源并核对校验和；不改变默认版本 |
| `codamend uninstall node@18` | 删掉 codamend 下载的版本；还有人在用时会拒绝，并列出是谁 |
| `codamend mirror cn` | 改用国内镜像下载 |
| `codamend exec --with node@18 -- npm test` | 只用指定版本跑这一条命令 |
| `codamend adopt ~/jdk/jdk-17` | 登记一份自己解压的安装 |
| `codamend clean` | 找出重复的副本、没人用的版本和大块缓存 |
| `codamend history` | 看改过什么 |

`scan`、`doctor`、`ls` 都支持 `--json`。`doctor` 发现严重问题时退出码为 2。

`clean` 不带参数时只报告。写上目录才会合并那份重复的副本，`--all` 合并全部：原路径留一个链接，旧脚本照常可用；副本先进隔离区，可以撤销，`codamend clean --purge --yes` 之后才真正删除。内容不完全一样的（例如改过代理设置的 JDK）不合并。

判断有没有人在用时，`clean` 和 `uninstall` 会查：每个入口、项目声明、虚拟环境、指向它的链接、启动脚本、定时任务、系统服务、编辑器和 AI 代理的配置，还有 `~/.local/bin` 这类目录里你自己的脚本。写在别处的它们看不到，所以报告里说的是“没有发现谁在用”，卸载之前请自己再想一想。

## 它会改动什么

- `~/.codamend/`：程序本体、登记表、改动记录、下载的版本。
- 启动脚本（`.bashrc`、`.profile`、`.zshrc` 等）：加几行接入语句。失效的行变成注释并保留原文。结构看不懂的文件，除了接入语句一行都不动。
- 失效的虚拟环境：重新接上小版本相同的 Python，已装的包不动。
- `~/.local/bin` 等目录里已经断掉的链接。
- 以 root 运行时，还包括 `/usr/local/bin` 里断掉的链接，和被改指到别处的 `/usr/bin/python3`。

想让终端打开得更快，可以在救援时停用旧版本管理器的加载语句：`codamend rescue --apply --retire all`。它们装的版本照常使用。

彻底移除：先 `codamend undo --all`，再删掉 `~/.codamend`。用 codamend 下载的版本也在这个目录里，会一起删掉，撤销完成时会列出是哪几个。

## 已知限制

- cron 和 systemd 不读任何 shell 配置，任务里要写绝对路径，例如 `/home/你的用户名/.codamend/shims/node`。
- fish 的 `config.fish` 只会加上接入语句，不分析里面的失效配置。
- 把 `nvm` 写成“用到才加载”的函数时，救援后 `nvm use 18` 照常有效，但 `nvm deactivate` 和 `nvm use system` 不起作用，用的仍是默认版本。
- 终端里用 `nvm use`、`export PATH=…` 临时切换的版本，只在这个终端和它直接启动的程序里有效。自己又加载一遍 `nvm.sh` 的脚本和 git 钩子、`sudo env "PATH=$PATH" …` 里，用的是项目声明的或默认的版本。要固定下来，运行 `codamend use node@18 --project`。
- 脚本、`bash -c` 和 `ssh 主机 '命令'` 里，`nvm use` 到 nvm 自己的默认版本时认不出来，用的是项目声明的或 codamend 的默认版本。改用 `nvm exec 20 命令`，或把 nvm 的默认版本也换掉。终端里敲的不受影响。
- 救援后 `nvm current` 会显示 `system`，想知道实际用哪个，运行 `codamend which node`。
- 启动脚本在加载 nvm 之后，对某些交互式终端提前 `return` 的（例如 `[[ -n $CURSOR_AGENT ]] && return`），那些终端里仍用 nvm 的版本。把这一句挪到加载 nvm 之前就好。
- nushell 等其他 shell 不会自动接入，`doctor` 会说明怎么手动加。
- 只管理上面四种运行时，不碰 Rust、Ruby、PHP、.NET。
- Alpine 和 glibc 低于 2.28 的老系统（CentOS 7、Amazon Linux 2 等）上，Node 来自 Node 项目的 [unofficial-builds](https://unofficial-builds.nodejs.org/)，官方版在那里启动不了。
- Node 25 起需要系统里有 `libatomic`，精简过的系统可能没有。安装时会告诉你要补哪个包。
- Java 的版本和校验信息只来自 [Eclipse Adoptium](https://adoptium.net) 的接口，那里不可用时 `codamend install java` 会失败，已装的版本不受影响。

## 开发

```bash
cargo test                      # 单元测试
scripts/build-static.sh         # 构建静态发布版，产物在 dist/
tests/e2e/run.sh                # 在容器里真实弄乱、救援、验收、撤销，需要 Docker
tests/e2e/run.sh rescue shells  # 只跑其中几组
tests/e2e/run.sh fedora:43      # 在某个发行版的镜像里走一遍基本流程
tests/e2e/run.sh versions@debian:13-slim  # 逐个版本安装并使用，下载量大
```
