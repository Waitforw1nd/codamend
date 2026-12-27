# 给 AI 代理的说明

codamend 用 Rust 写成，让人点开就看到本机的 Node.js、Python、Java、Go 和各处的包有什么、缺什么，一键告诉 AI 代理去哪里用，再把乱掉的环境修好。做取舍时以这句话为准：能让人更快看清、让 AI 少重复安装的优先。动手前先读 [docs/design.md](docs/design.md)；做 Windows 或 macOS 版先读 [docs/porting.md](docs/porting.md)；Windows 版有现成的提示词 [docs/windows-prompt.md](docs/windows-prompt.md)。

## 不能破坏的约定

- 三条不变量：不丢命令、不越界、说到做到。`rescue.rs` 的 `verify` 是最后一道防线，不能为了让救援“成功”而放宽它。
- 默认版本只来自用户的 `use` 和救援时各个入口实际在用的。`install` 不能换掉用户正在用的版本，机器上一份都没有时才用刚装的。默认的那份被卸掉后，命令不能消失，也不能悄悄换成别的大版本。
- 救援会让哪个入口的哪条命令换版本，方案里必须写出来，包括跟着变的 `python` 和 `JAVA_HOME`。
- 改用户的文件只走 `journal.rs`，先记账再动手。能撤销才算做完；要验收的，验收通过才能 `finish`。唯一的例外是 `agents::refresh`：它只换掉两行标记之间、和我们写时一字不差的清单（结束标记里带着校验值），撤销时整段去掉。有人改过、标记对不上、文件只读或不是 UTF-8 的，一律不动，说明原因。
- 看只是看：`open`、不带参数的 `codamend`、`have`、`scan`、`doctor` 除了数据目录什么都不动。
- 说缺比不说更糟，AI 会照着去装。`needs.rs` 里拿不准的一律不算缺。
- 写给 AI 的清单每个新对话都要读一遍：只写用得上的，长度有上限（`agents/render.rs` 的 `PACKAGES`、`ENVS`）。里面的每条命令、每个路径都要照抄能用，在用户的终端和 `bash -lc` 里都一样。包名、路径、版本声明来自别人的文件，会夹带话，一律经 `pkgs::plain`、`project::plain`、`agents::clean` 过滤。
- 停在任何一步都要能回到原样：改动期间用 `sys::hold` 接住 Ctrl-C，先退回去再退出。登记表里的默认版本一换就生效，也算改动，同样要先记账。
- 整个目录先改名再删，先在 `installs/.partial` 里备好再放过去：断在中间，剩下的不能被当成还能用的。
- 不删除别人安装的东西，只给出对应的卸载命令。
- 诊断和清理给出的办法，用户和 AI 代理会原样照做，所以照做之后不能造成损害：
  - 会丢东西、会换版本的只能是 `Fix::Advice`，`Fix::Command` 留给可以放心执行的修复，里面不能有 `rescue --apply`。
  - 只有没有主人、又独占一个目录的安装，才能建议删目录。
  - 卸载命令一律经 `Install::uninstaller` 取得，新增一种管理器就在 `tests/e2e/uninstall.sh` 里照抄执行一遍；正在用的、同一个版本不止一份的，都不建议卸载。“谁在用”以 `clean::Used` 为准，有入口看不到时就不下结论。
  - 几条办法先后照做、中间夹着救援或撤销，结果也不能变。
  - 写进命令里的路径用 `ctx.arg` / `ui::CommandDialect`，有空格也能照抄；要管理员权限的用 `sys::sudo`，不能需要回答问题。Windows 网页与命令行的命令面向 Windows PowerShell 5.1（区分命令位 `& '...'` 与参数位 `'...'`，禁 `&&` 改用 `; if ($?) { ... }`，装 Python 包直调 `python.exe -m pip` 禁走 `.cmd`，严禁输出 `setx`）；写给 AI 的清单用正斜杠路径兼顾 PowerShell 5.1 与 `Git Bash -lc`。
  - 新增一条办法，就在 `tests/e2e/advice.sh` 里照做一遍；“缺什么”给出的命令在 `needs.sh` 里，清缓存的在 `overview.sh` 里。
- 不执行来路不明的程序，**跟着项目来的一律算来路不明**。克隆来的仓库、解压的压缩包里什么都可以有：自称是 Node 的程序，和 nvm 一模一样的目录，提交进去的虚拟环境。
  - 信得过的只有这几种：各家管理器真正放东西的地方（惯用的位置，用户用变量、启动脚本、`go env -w` 指定的，PATH 里那条命令背后的，见 `owner::grounds`、`owner::behind`、`probe::written`）和它们自己列着的版本（`owner::listed`），管理员放程序的目录，用户放进 PATH 的，用户点过头的。给 `owner::classify` 加新的识别规则时，也要经过 `genuine` 这一道。
  - 在不在项目里看 `owner::stray`；是不是提交在仓库里看 `git::tracks`，它直接读索引，不运行 git；登记过的还要问 `Ctx::vouched`，0.1 把仓库里的也登记过。
  - 登记时，用户点了名的用 `Ctx::pick`，只认那一份；盘点认出来的用 `Ctx::adopt`，记的是那个管理器的目录，它以后再装的也认得。
  - 虚拟环境看它是在哪里建的（`pkgs::born`）：python 链接到本机的那份还不够，里面的 `.pth` 一启动就会执行。自己带着解释器的（`venv::carries`）从不启动，坏了就给重建的命令；有 `python._pth` 之类会改变启动方式的（`venv::is_rigged`）也不启动，`-I -S` 挡不住它。conda 环境只认它自己的 base（`owner::maker`），仓库里建过一个环境，仓库里别的程序不能跟着算数。
  - 文件里写着的位置（`VIRTUAL_ENV=`、`.project`）一律经 `sys::noted_path`。`/proc/self/cwd` 谁来读就是谁所在的目录，压缩包里这样写，解到哪里都对得上。
  - `/usr` 不都是发行版的，见 `owner::packaged`：网站常部署在 `/usr/share/nginx/html`、`/usr/app`。
  - 不光是不运行：也不推荐用户登记，不写进清单，不叫人去加载它旁边的 `nvm.sh`。没有运行过的，清单里只写版本，不写位置：目录名是压缩包起的，可以是一句冒充用户的话。
  - 收得太紧也是错：nvm、pyenv 自己就是克隆来的，放版本的目录会被挪到大盘上、原位留个链接。整个 `~/.config` 会被放进仓库，Homebrew 也会克隆到家目录里。两头都有用例，在 `overview.sh`（`wary`）、`needs.sh`（`shipped`）和 `managers.sh`（`moved_user`、`cloned_user`）里。
  - 本机有、但没有运行过的，要用户点头才用；清单里写明让 AI 先问，不能替用户点头。
- 要用系统里的命令，经 `sys::tool` 取得；读 PATH 用 `sys::path_dirs`。PATH 里的相对路径和空的一段指的是当前目录，那里可能就是别人的仓库；Windows 上的 UNC 网络共享路径同样由 `sys::path_dirs` 过滤，避免在不可达地址上阻塞数十秒。
- 只删自己留下的：临时目录的名字要经 `sys::is_scratch` 认过，数据目录要经 `state::root_of` 认过。别的程序也会有 `state.json`，用户也会有 `/tmp/codamend-备份`。
- 扫描时什么都会遇到：读别人的文件用 `sys::read_text`、`sys::read_file`，打开管道会永远等下去；名字没法原样写出来的路径（不是 UTF-8，或者带着换行、控制码、改变文字方向的字符）跳过，说明有几处，见 `scan::readable`。
- 登记的、比较的都是真实路径（`ctx.home`、`Layout::owns`），家目录可能是链接。
- 垫片不改子进程的 PATH，也不能因为自己的文件损坏而让用户的命令失效。
- 诊断代号（`SCENE_SPLIT` 等）是对外接口，可以新增，不要改名。

## 网页

- 源文件在 `web/`，没有框架、没有构建步骤，编译时嵌进程序。服务在 `src/web.rs`，只听本机，每个请求都要带令牌。命令行连过去之前，要对方先证明自己知道令牌（`/proof/`），端口可能已经被别的账户占去。
- 网页只显示和转达。要动手的事都由 `web.rs` 的 `act` 去运行命令行版的自己，检查、记账、撤销只有一套；参数必须是盘点结果里已有的，不接受别的。能一键运行的外部命令只有 `needs::SIMPLE` 和 `clean::CACHES` 里那些。
- 页面不联网，也不执行写在页面里的代码（见 `reply` 里的 CSP）：图标、样式、脚本都要放进 `web/`，不能写 `onclick`、`style=`。
- 样子沿用 Coda 的设计规范：卡片和控件不加描边和阴影，靠底色区分；蓝色只给最重要的那一个按钮和正在进行的事；红色只表示危险，总是配图标和文字；不用 emoji；窄屏上能点的至少 44 px；尊重系统的深浅色和“减少动态效果”。
- 数字和文字在 `web.rs` 的 `view`（及 Windows 只读“环境变量”页的 `env_vars_view`）里写好，和命令行说的一样；页面不自己算第二遍。Windows 第二步只开放补装、登记、核准的缓存清理和虚拟环境隔离。`web.rs` 的 `act` 同步拒绝自动修复、合并和永久清空。工具只传 `needs::simple_tool` 返回的白名单名称，缓存只传盘点中的路径，不能执行缓存数据中的命令。
- 发布版里不能崩溃（`panic = "abort"`），服务里不要用 `unwrap`。

## 开发

- **不要在真实机器上试 `rescue --apply`、`clean`、`undo`，只在容器或一次性虚拟机里试。** 换掉 `HOME` 也不够：Linux 上以 root 运行时，它还会修 `/usr/local/bin` 里的断链和被改指的系统 Python；Windows 上严禁在开发机改真实 `HKLM`/`HKCU\Environment`、装卸软件或直接运行破坏性脚本（单测强制通过 `CODAMEND_TEST_REG_ROOT` 把注册表根换到 `HKCU\Software\codamend-test\...`，文件实验限在 `%TEMP%`；`tests/e2e/windows/` 破坏性脚本只在一次性虚拟机或 `windows-latest` 运行，真机只读对账用 `tests/e2e/windows/readonly-host-audit.ps1`）。`tests/e2e/` 里的 Linux 脚本也一样，只经 `run.sh` 跑，直接运行会被拦下。`open`、`scan`、`doctor` 和不带 `--apply` 的 `rescue` 不改动环境，可以放心跑，网页上的按钮不要点。
- 提交前：`cargo fmt`、`cargo clippy --all-targets`、`cargo test`。改了救援、垫片、启动脚本相关的代码，还要跑 `tests/e2e/run.sh`；改了总览、清单、网页，至少跑 `overview`、`needs` 和 `advice`。
- Windows 补缺端到端验收用 `tests/e2e/windows/supplement.ps1`，只在一次性环境运行。区分预装复用和真实下载，检查重新打开终端后的命令、实际落点、清理前后与注册表原文。
- 单元测试直接把目录交给 `needs::survey`，看不出盘点时漏掉了哪种项目，所以 `needs` 要先核对每个项目都看到了，再说补没补齐。
- `overview` 用 `tests/e2e/page.py` 点按钮，不看页面长什么样。改了 `web/` 要自己在浏览器里打开看一遍：深色、浅色、手机宽度、没有数据、服务关掉。
- `run.sh` 默认测 `dist/` 里的发布版，改完代码先运行 `scripts/build-static.sh`；想快一点就用 `BIN=target/debug/codamend tests/e2e/run.sh`。构建期间不要改 `src/`。
- 改了记账、撤销，或者动手的先后顺序，要跑 `killed` 和 `crash`。前者在随便哪个时刻强制结束程序，后者把每一次改文件之前都试一遍，慢，但只有它找出了“先换默认版本、后记账”这类问题。
- 改了接入块、`env.sh` 或者切换的识别，要跑 `sessions`、`habits` 和 `remote`。
- 改了入口探测（`probe.rs`、`sys::given_env`），要跑 `container`、`sessions` 和 `remote`。容器和 tmux 里看到的环境可能已经被启动脚本改过，拿它当起点，每个入口看上去都一样，方案会说“版本都不变”，结果却变了。
- 改了识别、版本选择或下载，再加跑 `tests/e2e/run.sh brew versions@debian:13-slim versions@alpine:3.22` 和几个老系统（`centos:7`、`amazonlinux:2`、`rockylinux:8`）。
- 改了默认版本、安装、救援、撤销的先后关系，再跑几次 `tests/e2e/run.sh walk`：它把各种操作随机交错，核对版本只会因为用户自己选了才变。
- Adoptium 的接口下线时，加上 `DOCKER_ARGS="-e SKIP_JAVA=1"`（`versions` 那组是 `-e JAVAS=`）跳过下载 Java 的检查。
- 验收脚本的判断必须来自重新启动的 shell，不能只看 codamend 自己的输出。
- 平台相关的代码尽量收在 `sys/` 和 `win/`。

## 写法

- 界面文字、注释、文档、提交信息都用中文，简短直接。
- 注释写原因，不复述代码。
- 提交信息形如 `fix(shim): 登记表损坏时退回系统命令`。
