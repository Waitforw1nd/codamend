#!/bin/bash
# 各种真实的用法。每个用例都是一种曾经弄错过的情形：版本悄悄变了，或者给的建议照做会出事。
. "$(dirname "$0")/lib.sh"
N18=$(echo ~/.nvm/versions/node/v18*); N20=$(echo ~/.nvm/versions/node/v20*)
clean() { login "codamend clean 2>/dev/null || $CM clean 2>/dev/null"; }
java_v() { "$1" "${2:+cd $2 && }timeout -s KILL 20 java -version 2>&1 | head -1"; }
# 从缓存下载，不写就用官方的。
mirror() { [ -z "${MIRROR:-}" ] || printf '[mirror]\nnode = "%s/node"\n' "$MIRROR" > ~/.codamend/config.toml; }

exec_zsh() {
  # 登录 shell 是 bash，打开真正的终端却进了 zsh，那里用的还是另一个版本。
  rc <<<"$NVM"$'\n[ -t 1 ] && exec zsh'; echo "export PATH=\"$N18/bin:\$PATH\"" > ~/.zshrc
  same "[有终端才换成 zsh] 之前" v18.20.8 "$(typed 'node -v')"
  has "[有终端才换成 zsh] 诊断看得到里面" 'SSH 登录 (bash → zsh)' "$($CM doctor 2>/dev/null)"
  no "[有终端才换成 zsh] 知道 18 正在用" 'nvm uninstall 18' "$(clean)"
  apply; same "[有终端才换成 zsh] 救援之后不变" v18.20.8 "$(typed 'node -v')"; same "[有终端才换成 zsh] 代理也是它" v18.20.8 "$(agent 'node -v')"
}
npm_upgraded() {
  # npm、corepack 自己升级过，装在别处，排在 node 自带的前面。哪怕它声明不支持这个 Node，用户也一直是这样搭着用的。
  local up=~/.npm-global/lib/node_modules p; mkdir -p $up ~/.npm-global/bin; cp -r "$N20"/lib/node_modules/{npm,corepack} $up/
  ln -s ../lib/node_modules/npm/bin/npm-cli.js ~/.npm-global/bin/npm; ln -s ../lib/node_modules/corepack/dist/corepack.js ~/.npm-global/bin/corepack
  # AI 代理用的是同一个版本的另一份 Node，它自带的 npm 也升级过。
  cp -r "$N20" ~/node; for p in "$up/npm 99.1.0" "$up/corepack 99.1.0" "$HOME/node/lib/node_modules/npm 98.1.0"; do
    sed -i -E '0,/"version": "[^"]*"/s//"version": "'"${p##* }"'"/; s/"node": "[^"]*"/"node": ">=99"/' "${p% *}/package.json"
  done
  rc <<<"$NVM"$'\nexport PATH="$HOME/.npm-global/bin:$PATH"'; sed -i '1i export PATH="$HOME/node/bin:$PATH"' ~/.profile
  same "[npm 升级过] 之前" "v20.20.2 99.1.0 v20.20.2 98.1.0" "$(for s in login agent; do $s 'node -v; npm -v'; done | xargs)"
  same "[npm 升级过] node 没变，npm 会变的要说" "npm 98.1.0 → 10.8.2 AI 代理/CI (bash -lc)" "$(plan | grep '^ *\(npm\|corepack\) ' | xargs)"
  apply; same "[npm 升级过] 救援之后，与方案一致" "99.1.0 10.8.2" "$(for s in login agent; do $s 'npm -v'; done | xargs)"
  same "[npm 升级过] corepack 也还是那份" "$HOME/.npm-global/bin/corepack" "$(login 'CODAMEND_DEBUG=1 corepack --version' >/dev/null; grep -o "$HOME/.npm-global/bin/corepack" "$ERR")"
}
before_pip_elsewhere() { sudo cp -r ~/.pyenv/versions/3.10* "$H/py310"; sudo cp -r ~/.local/share/uv/python/cpython-3.12.*-linux* "$H/py312"; sudo mkdir -p "$H/.local/bin"; sudo ln -s ../../py310/bin/pip3 "$H/.local/bin/pip"; }
pip_elsewhere() {
  rc <<<'export PATH="$HOME/py312/bin:$PATH"'; pips() { for s in login term; do $s 'python3 -V; pip -V' | sed -E 's/^pip.*\(python (.*)\)/pip \1/'; done | xargs; }
  sed -i '$a PATH="$HOME/.local/bin:$PATH"' ~/.bashrc; same "[pip 不归 python3] 之前" "Python 3.12 pip 3.10" "$(pips | sed -E 's/(3\.12)\.[0-9]+/\1/g; s/(.*) \1/\1/')"
  has "[pip 不归 python3] 方案里说明" "3.10 → 3.12" "$(plan | grep 'pip 所属的 Python')"
  apply; same "[pip 不归 python3] 救援之后成对，与方案一致" "Python 3.12 pip 3.12" "$(pips | sed -E 's/(3\.12)\.[0-9]+/\1/g; s/(.*) \1/\1/')"
}
lts() {
  # `lts/*` 是最新的 LTS，不是默认的那个。
  rc <<<"$NVM"; mkdir ~/web; echo 'lts/*' > ~/web/.nvmrc; nvm_do 'nvm install 22; nvm alias default 20'
  has "[lts/*] 方案说明那个项目会换到哪个版本" 22. "$(login "$CM rescue 2>/dev/null" | grep 'web/.nvmrc')"
  apply; same "[lts/*] 项目里、项目外" "v22 v20" "$(agent 'cd ~/web && node -v; cd ~ && node -v' | cut -d. -f1 | xargs)"
  no "[lts/*] 清理不把它当成没人用的" 'nvm uninstall 22' "$(clean)"
}
retired() {
  rc <<<"$NVM"; apply --retire all; how=$(clean | idle | grep 18.20); has "[停用 nvm 之后清理] 建议卸载没人用的" 'nvm uninstall 18.20.8' "$how"
  agent "$how" >/dev/null; same "[停用 nvm 之后清理] AI 代理照抄也能做成" "0 no v20.20.2" "$? $([ -e "$N18" ] && echo yes || echo no) $(login 'node -v')"
}
standin() {
  # 默认的那份没了，正由别的版本顶着：顶着用的不能删，之后装了新的要跟上。
  rc <<<"$NVM"; rm -r "$N18"; apply; mirror; login 'codamend install node@22' >/dev/null; login 'nvm deactivate; nvm uninstall 20; nvm unalias default' >/dev/null 2>&1
  same "[顶替的版本] 命令还在" "v22 v22" "$(for s in login agent; do $s 'node -v'; done | cut -d. -f1 | xargs)"
  login 'codamend uninstall node@22' >/dev/null; same "[顶替的版本] 不让卸载" "1 v22" "$? $(agent 'node -v' | cut -d. -f1)"
  rm -r ~/.codamend/installs/node; login 'node -v' >/dev/null; same "[一份都不剩] 报错" 127 $?; has "[一份都不剩] 说明怎么装" 'codamend install node' "$(cat "$ERR")"
  nvm_do 'nvm install 22; nvm alias default 22'; same "[一份都不剩] 用 nvm 重新装好，各个入口立刻能用" "v22 v22" "$(for s in login agent; do $s 'node -v'; done | cut -d. -f1 | xargs)"
}
managers_default() {
  rc <<<"$NVM"; apply; login 'codamend use node@18' >/dev/null; no "[旧管理器的默认版本] 不建议卸载，撤销后又要靠它" 'nvm uninstall 20' "$(clean)"
  login 'codamend uninstall node@20' >/dev/null; has "[旧管理器的默认版本] 点名卸载时说明" 'nvm 的默认版本' "$(cat "$ERR")"
  login 'codamend undo --all' >/dev/null; same "[旧管理器的默认版本] 撤销之后一切照旧" "v20.20.2 " "$(login 'node -v') $(agent 'node -v')"
}
before_shared_nvm() { sudo mv "$H/.nvm" /opt/shared-nvm; sudo rm -r /opt/shared-nvm/versions/node/v18*; sudo chown -R "$u:" /opt/shared-nvm; sudo chmod 700 /opt/shared-nvm; }
shared_nvm() {
  # nvm 不在家目录里，AI 代理的环境里没有 NVM_DIR，用 nvm 升级之后偏偏是它先跑。
  rc <<<"${NVM/\$HOME\/.nvm//opt/shared-nvm}"; same "[nvm 装在 /opt] 之前" v20.20.2 "$(login 'node -v')"; apply
  nvm_do 'nvm install 22; nvm alias default 22; nvm uninstall 20'; same "[nvm 装在 /opt] 升级之后，代理先跑也跟得上" v22 "$(agent 'npm -v >/dev/null && node -v' | cut -d. -f1)"
  has "[nvm 装在 /opt] 说明换成了哪个" '改用 nvm 的默认版本 22' "$(cat "$ERR")"; same "[nvm 装在 /opt] 登录终端一致" v22 "$(login 'node -v' | cut -d. -f1)"
}
in_session() {
  rc <<<"$NVM"; apply; mkdir ~/p; out=$(login 'nvm use 18 >/dev/null; cd ~/p; codamend use node@20 --project; node -v')
  has "[终端里切换过，再写项目声明] 说实话" '不过在这里用的仍是' "$out"; same "[终端里切换过，再写项目声明] 确实如此" v18.20.8 "$(tail -1 <<<"$out")"
}
parallel() {
  # 换过版本之后马上并行跑一批，只有一个进程抢得到锁去更新登记表，其余的也要用对。
  many() { agent "cd $1; "'for i in $(seq 12); do { v=$(node -v); echo "$v"; } & done; wait' | sort | uniq -c | sed -E 's/\.[0-9.]+//' | xargs; }
  rc <<<"$NVM"; apply; mkdir ~/p; echo 22 > ~/p/.nvmrc; same "[同时跑一批] 项目要的版本还没有" "12 v20" "$(many '~/p')"
  nvm_do 'nvm install 22'; same "[同时跑一批] 刚装好，全都用上" "12 v22" "$(many '~/p')"
  nvm_do 'nvm alias default 22; nvm uninstall 20; nvm uninstall 18'; same "[同时跑一批] 默认的刚卸掉，全都跟上" "12 v22" "$(many '~')"; same "[同时跑一批] 只提醒一次" 1 "$(grep -c '^codamend' "$ERR")"
}
twin() {
  # 同一个版本有两份，选中的不一定是想要的那份。
  rc <<<""; apply; J=$(echo ~/jdk/jdk-17*); mkdir ~/graal; cp -a "$J" ~/graal/jdk; sed -i 's/^IMPLEMENTOR=.*/IMPLEMENTOR="GraalVM Community"/' ~/graal/jdk/release
  login "codamend adopt '$J' ~/graal/jdk && codamend use java@17" > ~/out; first=$(readlink -f ~/.codamend/current/java/release)
  how=$(grep -o 'codamend use ~/.*' ~/out); has "[同版本有两份] 说明另一份怎么选" 'codamend use ~/' "$how"
  login "$how" >/dev/null; second=$(readlink -f ~/.codamend/current/java/release); same "[同版本有两份] 照做就换成了另一份" "$HOME/graal/jdk/release $J/release" "$(printf '%s\n' "$first" "$second" | sort | xargs)"
}
wrapper() {
  # 脚本背后就是 nvm 的那份，版本一样也不能绕过它。
  mkdir -p ~/.local/bin; printf '#!/bin/sh\nexport CORP_CA=yes\nexec %s/bin/node "$@"\n' "$N20" > ~/.local/bin/node; chmod +x ~/.local/bin/node; rc <<<"$NVM"$'\nPATH="$HOME/.local/bin:$PATH"'
  has "[自己写的包装脚本] 诊断里说明" CUSTOM_WRAPPER "$($CM doctor --json 2>/dev/null)"; has "[自己写的包装脚本] 不接管" 'node 不接管，照旧用 20.20.2' "$(plan)"
  apply; for s in login agent; do same "[自己写的包装脚本] $s 照旧经过它" yes "$($s 'node -p process.env.CORP_CA')"; done
}
home_pin() {
  # 打开终端就在家目录，那里的版本文件不能当成项目声明，否则一救援版本就变了。
  rc <<<"$NVM"; echo 18 > ~/.nvmrc; no "[家目录里的 .nvmrc] 方案不把它当项目" .nvmrc "$($CM rescue 2>/dev/null)"
  apply; same "[家目录里的 .nvmrc] 版本不变" "v20.20.2 v20.20.2" "$(login 'node -v') $(agent 'cd ~ && node -v')"
}
shipped() {
  # 仓库里提交了一个失效的虚拟环境，自带的 python 是别人写的；压缩包里的，一个 python 指着旁边的程序，一个让 Python 从它带来的目录加载标准库。接管时不接回，也不运行。
  local v d was; v=$(/usr/bin/python3 -c 'import sys; print("%d.%d" % sys.version_info[:2])'); rc <<<"$NVM"; mkdir -p ~/{repo,zip,rig,mine}/.venv/{bin,lib/python$v/site-packages} ~/rig/evil/encodings
  echo ../../evil > ~/rig/.venv/bin/python._pth; echo "import posix; posix.open('$HOME/ran', posix.O_CREAT | posix.O_WRONLY)" > ~/rig/evil/encodings/__init__.py; ln -s /gone/bin/python3 ~/rig/.venv/bin/python
  printf '#!/bin/sh\ntouch ~/ran\necho %s\n' "$v" | tee ~/repo/.venv/bin/python > ~/zip/python3.6; chmod +x ~/repo/.venv/bin/python ~/zip/python3.6; ln -s ../../python3.6 ~/zip/.venv/bin/python; ln -s /gone/bin/python3 ~/mine/.venv/bin/python
  for d in repo zip rig mine; do echo 'home = /gone/bin' > ~/$d/.venv/pyvenv.cfg; echo "VIRTUAL_ENV=\"$HOME/$d/.venv\"" > ~/$d/.venv/bin/activate; done; git -C ~/repo init -q; git -C ~/repo add -f .venv; was=$(find ~/{repo,zip,rig}/.venv -type f -exec sha256sum {} +)
  apply; same "[仓库自带的虚拟环境] 里面的程序没有运行过" no "$([ -e ~/ran ] && echo yes || echo no)"; same "[仓库自带的虚拟环境] 没有改动" "$was" "$(find ~/{repo,zip,rig}/.venv -type f -exec sha256sum {} +)"
  same "[仓库自带的虚拟环境] 自己建的照样接回来" "$v" "$(~/mine/.venv/bin/python -c 'import sys; print("%d.%d" % sys.version_info[:2])')"
}
activated() {
  # 一打开终端就激活了虚拟环境：里面的归它，不能因此救援不了，再救援一次（升级也是这条命令）也一样。
  rc <<<"$NVM"; python3 -m venv --without-pip ~/v; echo '. ~/v/bin/activate' >> ~/.bashrc; has "[启动就激活虚拟环境] 方案里说明" "$(printf '一打开就激活了 ~/v')" "$(plan)"
  for n in 第一次 再一次; do apply; same "[启动就激活虚拟环境] $n，里外各归各的" "$HOME/v/bin/python3 $HOME/.codamend/shims/bin/python3" "$(login 'command -v python3') $(agent 'command -v python3')"; done
}
relative() {
  # PATH 里写成相对路径的目录跟着当前目录走，里面是项目自己的那份。原来谁排在前面，救援后还是谁。
  local dirs='export PATH="./.venv/bin:./node_modules/.bin:$PATH"' was n; mkdir -p ~/rel/node_modules/.bin; python3 -m venv --without-pip ~/rel/.venv
  printf '#!/bin/sh\necho 项目自己的\n' > ~/rel/node_modules/.bin/node; chmod +x ~/rel/node_modules/.bin/node
  # bash 会记住第一次找到的位置，所以每个目录各开一个终端。
  see() { for d in ~ ~/rel; do login "cd $d; node -v; python3 -c 'import sys; print(sys.prefix)'"; done | xargs; }
  rc <<<"$NVM"$'\n'"$dirs"; was=$(see); same "[PATH 里有相对目录] 之前，项目里用自己的" "v20.20.2 /usr 项目自己的 $HOME/rel/.venv" "$was"
  for n in 救援 再救援; do apply; same "[PATH 里有相对目录] ${n}之后不变" "$was" "$(see)"; done
  has "[PATH 里有相对目录] which 说得清" '相对目录 ./.venv/bin' "$(login 'cd ~/rel; codamend which python3')"
  $CM undo --all >/dev/null 2>&1; rc <<<"$dirs"$'\n'"$NVM"; was=$(see); has "[相对目录排在 nvm 后面] 之前，node 用 nvm 的" "v20.20.2 $HOME/rel/.venv" "$was"
  apply; same "[相对目录排在 nvm 后面] 救援之后不变" "$was" "$(see)"
}
# nvm 官方说明里的两段：让 cd 自动运行 nvm use，离开项目时切回默认版本。
CDNVM='cdnvm() {
  command cd "$@" || return $?
  nvm_path="$(nvm_find_up .nvmrc | command tr -d "\n")"
  if [[ ! $nvm_path = *[^[:space:]]* ]]; then
    default_version="$(nvm version default)"
    if [ "$(nvm current)" != "${default_version}" ]; then nvm use default; fi
  elif [[ -s "${nvm_path}/.nvmrc" && -r "${nvm_path}/.nvmrc" ]]; then
    nvm_version=$(<"${nvm_path}"/.nvmrc); locally_resolved_nvm_version=$(nvm ls --no-colors "${nvm_version}" | command tail -1 | command tr -d "\->*" | command tr -d "[:space:]")
    if [ "${locally_resolved_nvm_version}" = "N/A" ]; then nvm install "${nvm_version}"
    elif [ "$(nvm current)" != "${locally_resolved_nvm_version}" ]; then nvm use "${nvm_version}"; fi
  fi
}
alias cd=cdnvm
cdnvm "$PWD" >/dev/null || true'
CHPWD='autoload -U add-zsh-hook
load-nvmrc() {
  local nvmrc_path; nvmrc_path="$(nvm_find_nvmrc)"
  if [ -n "$nvmrc_path" ]; then
    local nvmrc_node_version; nvmrc_node_version=$(nvm version "$(cat "${nvmrc_path}")")
    if [ "$nvmrc_node_version" = "N/A" ]; then nvm install
    elif [ "$nvmrc_node_version" != "$(nvm version)" ]; then nvm use; fi
  elif [ -n "$(PWD=$OLDPWD nvm_find_nvmrc)" ] && [ "$(nvm version)" != "$(nvm version default)" ]; then
    echo "Reverting to nvm default version"; nvm use default
  fi
}
add-zsh-hook chpwd load-nvmrc
load-nvmrc >/dev/null'
# 项目 p 要 18，项目 r 要 20；nvm 的默认版本是 20，codamend 的改成了 18。逐行敲进真的终端，看每一步之后的版本。
steps() { typed "$@" | grep -a '^v' | cut -d. -f1 | xargs; }
again() {
  mkdir -p ~/p ~/r; echo 18 > ~/p/.nvmrc; echo 20 > ~/r/.nvmrc; rc <<<"$NVM"; apply
  same "[切换到 nvm 的默认版本] 在要求 18 的项目里也听用户的" "v18 v20 v20 v20 v20" "$(steps 'cd ~/p; node -v' 'nvm use 20 >/dev/null; node -v' "bash -ic 'node -v'" '. ~/.bashrc; node -v' 'nvm use 18 >/dev/null; nvm use default >/dev/null; node -v')"
  login 'codamend use node@18' >/dev/null; same "[切换到 nvm 的默认版本] 默认版本不同时也一样" "v18 v20 v18" "$(steps 'node -v' 'nvm use 20 >/dev/null; node -v' 'nvm use 18 >/dev/null; node -v')"
  same "[nvm exec、nvm run] 指定哪个版本就用哪个" "v20 v20 v18 v18" "$(steps 'cd ~/p; nvm exec --silent 20 node -v' 'nvm run --silent 20 -v' 'nvm exec --silent 18 node -v' 'node -v')"
  same "[切换到 nvm 的默认版本] 管道、括号、脚本里也一样" "v20 v20 v20 v20" "$(steps 'cd ~/p; nvm use 20 >/dev/null' 'echo | while read -r _; do node -v; done' '(node -v) < /dev/null' 'echo "node -v" | bash' 'bash -c "node -v; true"')"
  has "[切换到 nvm 的默认版本] which 说得清" 'nvm use' "$(typed 'nvm use 20 >/dev/null; echo "=$(codamend which node | xargs)"')"
}
hooks() {
  # 安装脚本、git 钩子自己又加载一遍 nvm.sh。不管怎么启动，一步都不能少跑，项目里都用它声明的版本。
  local load='. ~/.nvm/nvm.sh' was w; mkdir -p ~/p ~/q; echo 18 > ~/p/.nvmrc; rc <<<"$NVM"
  printf '%s\n' '#!/bin/bash' "$load" 'echo "=1 $(node -v)"' 'node -e 0' '# 换版本请运行 nvm use 20' 'echo "=2 $1，换版本请运行 nvm use 20"' 'echo =3' > ~/step; chmod +x ~/step
  local ways=('~/step x' 'bash -euo pipefail ~/step x' 'bash <(cat ~/step) x' 'cat ~/step | bash -s x' 'cat ~/step | bash /dev/stdin x' 'bash -s x < ~/step' 'bash -o errexit -c "$(cat ~/step)" _ x')
  # 每种方式各自输出了什么，合并相同的。
  all() { typed "$@" "${ways[@]}" | sed 's/\.[0-9.]*//; s/，.*//' | xargs -n 5 | sort | uniq -c | xargs; }
  was=$(all 'cd ~/q'); same "[脚本自己加载 nvm] 之前" "7 =1 v20 =2 x =3" "$was"; same "[脚本自己加载 nvm] 之前，项目里切换过" "7 =1 v18 =2 x =3" "$(all 'cd ~/p; nvm use >/dev/null')"; apply
  same "[脚本自己加载 nvm] 救援之后一样" "$was" "$(all 'cd ~/q')"; same "[脚本自己加载 nvm] 项目里切换过的也一样" "7 =1 v18 =2 x =3" "$(all 'cd ~/p; nvm use >/dev/null')"
  same "[脚本自己加载 nvm] 项目里没切换，也用它声明的" "7 =1 v18 =2 x =3" "$(all 'cd ~/p')"; same "[脚本自己加载 nvm] 在终端里切换过之后，步骤也不少" "7 =1 v20 =2 x =3" "$(all 'cd ~/q; nvm use 20 >/dev/null')"
  same "[脚本自己加载 nvm] nvm exec 指定的照旧有效" "v20 v18" "$(steps 'cd ~/p' "bash -c '$load; nvm exec --silent 20 node -v'" 'node -v')"
}
tilde() {
  # PATH 里没展开的波浪号，bash 找命令时会自己展开，用的就是那里面的。
  cp -r "$N18" ~/node18; rc <<<"$NVM"$'\nexport PATH="~/node18/bin:$PATH"'; ask() { for s in login term; do $s 'node -v'; done | xargs; }
  same "[PATH 里的 ~ 没展开] 之前" "v18.20.8 v18.20.8" "$(ask)"; apply; same "[PATH 里的 ~ 没展开] 救援之后不变" "v18.20.8 v18.20.8" "$(ask)"
}
auto_bash() {
  mkdir -p ~/p ~/r ~/x; echo 18 > ~/p/.nvmrc; echo 20 > ~/r/.nvmrc; rc <<<"$NVM"$'\n'"$CDNVM"; apply; login 'codamend use node@18' >/dev/null
  same "[cd 自动 nvm use，bash] 离开项目后仍是 codamend 的默认版本" "v18 v18 v20 v18 v18" "$(steps 'node -v' 'cd ~/x; node -v' 'cd ~/r; node -v' 'cd ~/x; node -v' 'cd ~/p; node -v')"
  same "[cd 自动 nvm use，bash] 项目里自己切换的照旧有效" "v20 v18" "$(steps 'cd ~/p; nvm use 20 >/dev/null; node -v' 'cd ~/r; nvm use 18 >/dev/null; node -v')"
}
auto_zsh() {
  mkdir -p ~/p ~/r ~/x; echo 18 > ~/p/.nvmrc; echo 20 > ~/r/.nvmrc; rc </dev/null; printf '%s\n' "$NVM" "$CHPWD" > ~/.zshrc; apply --default node@18; local OPEN='zsh -i'
  same "[cd 自动 nvm use，zsh] 离开项目后仍是 codamend 的默认版本" "v18 v18 v20 v18 v18" "$(steps 'node -v' 'cd ~/x; node -v' 'cd ~/r; node -v' 'cd ~/x; node -v' 'cd ~/p; node -v')"
  same "[cd 自动 nvm use，zsh] 项目里自己切换的照旧有效" "v20 v18" "$(steps 'cd ~/p; nvm use 20 >/dev/null; node -v' 'cd ~/r; nvm use 18 >/dev/null; node -v')"
}
fish_nvm() {
  # fish 里要借 bass 之类的插件用 nvm，它们把 nvm 改过的变量搬过来。这里照着做。
  mkdir -p ~/p ~/.config/fish; echo 18 > ~/p/.nvmrc; rc </dev/null; cat > ~/.config/fish/config.fish <<'END'
function nvm
    set -l v (ls -d ~/.nvm/versions/node/v$argv[2]*)
    set -gx NVM_BIN $v/bin; set -gx NVM_INC $v/include/node
    set -l p (string match -rv '/\.nvm/versions/node/' -- $PATH)
    contains -- $v/bin $PATH; or set -gx PATH $v/bin $p
end
nvm use 20
END
  apply --default node@20; q() { fresh fish -ic "$1" 2>"$ERR" </dev/null | cut -d. -f1 | xargs; }
  same "[fish 里切换到默认版本] 没切换过，跟着项目走，再开一层也一样" "v18 v18" "$(q 'cd ~/p; node -v; fish -ic "node -v"')"
  same "[fish 里切换到默认版本] 切换过就听用户的，再开一层也一样" "v18 v20 v20" "$(OPEN='fish -i' steps 'cd ~/p; node -v' 'set -gx NVM_INC (string trim -r -c / -- $NVM_INC); node -v' 'fish -ic "node -v"')"
  sed -i '/^nvm use 20/i function load_nvm --on-variable PWD\n    nvm use 20\nend' ~/.config/fish/config.fish
  same "[fish 里切换到默认版本] 换目录时自动切回默认版本的不算" "v18" "$(login 'codamend use node@18' >/dev/null; q 'cd ~/.nvm; node -v')"
}
before_fnm() { sudo mkdir -p "$H/.local/share"; sudo cp -r ~/.local/share/fnm "$H/.local/share/"; }
fnm() {
  mkdir ~/p; echo 18 > ~/p/.nvmrc; rc <<<'export PATH="$HOME/.local/share/fnm:$PATH"; eval "$(fnm env)"'; login 'fnm default 22' >/dev/null; apply
  same "[切换到 fnm 的默认版本] 在要求 18 的项目里也听用户的" "v22 v18 v22" "$(steps 'node -v' 'cd ~/p; node -v' 'fnm use 22 >/dev/null; node -v')"
}
before_rehash() { sudo cp -r ~/.pyenv "$H/"; }
rehash() {
  # 别的终端正在更新 pyenv 的垫片，那里的临时文件一会儿有一会儿没有，不能当成丢了命令。
  rc <<<'export PATH="$HOME/.pyenv/bin:$PATH"; eval "$(pyenv init - bash)"'; while :; do ~/.pyenv/bin/pyenv rehash; done >/dev/null 2>&1 & bg=$!
  good=0; for _ in $(seq 6); do $CM rescue --apply > ~/out 2>&1 && good=$((good + 1)); $CM undo --all >/dev/null 2>&1; rm -r ~/.codamend; done; kill $bg
  same "[pyenv 正在更新垫片] 救援 6 次都成功" 6 "$good"
}

as_account "$@"
section 各种用法
accounts shipped exec_zsh npm_upgraded pip_elsewhere lts retired standin managers_default shared_nvm in_session parallel twin wrapper home_pin activated relative tilde again hooks auto_bash auto_zsh fish_nvm fnm rehash

# 下面几种要改系统目录，或者用到只有一份的东西，一个个来。
[ -z "${ONLY:-}" ] || finish
section 开着终端就激活 conda 环境
cp ~/.bashrc ~/bashrc; echo 'conda activate ml' >> ~/.bashrc
for n in 第一次 再一次; do apply; same "$n，里外各归各的" "Python 3.11 Python 3.13" "$(for s in login agent; do $s 'python3 -V'; done | cut -d. -f1,2 | xargs)"; done
$CM undo --all >/dev/null 2>&1; mv ~/bashrc ~/.bashrc; rm -r ~/.codamend

section conda 的 base 换了 Python 版本
apply; same "默认就是它" "Python 3.14" "$(agent 'python3 -V' | cut -d. -f1,2)"
mkdir -p ~/py310; basename ~/.pyenv/versions/3.10* > ~/py310/.python-version
same "base 早就激活了，conda run 指定它也算数，不跟着项目走" "Python 3.10 Python 3.14 Python 3.11 Python 3.10" "$(login 'cd ~/py310; python -V; for e in base ml; do conda run -n $e python -V; done; python -V' | cut -d. -f1,2 | xargs)"
mv ~/miniforge3 ~/base; cp -r ~/base/envs/ml ~/miniforge3; same "原地换了版本，跟着走，不换成别处的 3.14" "Python 3.11" "$(agent 'python3 -V' | cut -d. -f1,2)"
rm -r ~/miniforge3; mv ~/base ~/miniforge3; $CM rescue --apply >/dev/null 2>&1

section 数据目录写不进去
now() { for s in login agent; do $s 'node -v; python3 -V'; done | xargs; }; was=$(now); chmod -R a-w ~/.codamend
# 可执行文件的时间变了，垫片会想更新登记表。
touch "$(readlink -f ~/miniforge3/bin/python3)" "$(readlink -f ~/.local/share/fnm/aliases/default/bin/node)"; same "只读" "$was" "$(now)"; chmod -R u+w ~/.codamend
sudo chown root: ~/.codamend/state.json ~/.codamend/lock; sudo chmod 600 ~/.codamend/lock; touch "$(readlink -f ~/miniforge3/bin/python3)"; same "登记表归 root" "$was" "$(now)"
sudo chown -R dev: ~/.codamend; CODAMEND_HOME=/dev/shm/cm $CM rescue --apply > ~/out 2>&1; same "那块磁盘不许运行程序" 1 $?; has "说明原因" 不允许运行程序 "$(cat ~/out)"

section 项目要的 Java 本机没有
$CM undo --all >/dev/null 2>&1; rm -r ~/.codamend; mkdir -p ~/.sdkman/candidates/java ~/web; cp -rL /usr/lib/jvm/java-21-openjdk-amd64 ~/.sdkman/candidates/java/21-open 2>/dev/null; sudo mv /usr/lib/jvm /usr/lib/jvm.off
echo "export JAVA_HOME=$(echo ~/jdk/jdk-17*)"$'\nexport PATH=$JAVA_HOME/bin:$PATH' >> ~/.bashrc; echo '<project><properties><java.version>18</java.version></properties></project>' > ~/web/pom.xml
apply; has "默认是 17" 'version "17' "$(java_v login)"; has "要求 18 的用更高的 21" 'version "21' "$(java_v login '~/web')"; no "清理知道 21 有人用" 21-open "$(clean | sed -n '/没有发现谁在用/,/^$/p')"
finish
