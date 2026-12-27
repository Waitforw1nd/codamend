#!/bin/bash
# 其他版本管理器：按各自官网的写法接入，接管后它们自己的切换命令仍要有效。
# 运行时用本机已有的版本链接过去，不重复下载。
. "$(dirname "$0")/lib.sh"
REAL=$HOME
N18=$(echo "$REAL"/.nvm/versions/node/v18*); N20=$(echo "$REAL"/.nvm/versions/node/v20*); J17=$(echo "$REAL"/jdk/jdk-17*)

home() { export HOME=$REAL/case-$1; ERR=$HOME/err; mkdir -p "$HOME/p" "$HOME/.local/bin"; cp /etc/skel/.profile /etc/skel/.bashrc "$HOME/"; }
apply() { $CM rescue --apply "$@" > "$HOME/apply" 2>&1 || bad "$HOME 救援失败：$(tail -8 "$HOME/apply")"; }
# 在真正的伪终端里逐行输入，提示符钩子会像平时一样执行。输出里的终端控制符要去掉。
typed() {
  printf '%s\n' "$@" exit | fresh script -qec 'bash -li' /dev/null 2>/dev/null |
    sed -E 's/\x1b\[[?0-9;]*[a-z]//g; s/\r//g' | grep -E '^v[0-9]'
}

mise_user() {
  home mise; curl -fsSL https://mise.run | sh >/dev/null 2>&1; local m=~/.local/bin/mise
  $m link node@20 "$N20"; $m link node@18 "$N18"; $m use -g node@20 >/dev/null 2>&1
  echo "eval \"\$($m activate bash)\"" >> ~/.bashrc
  same "[mise] 接管前" v20.20.2 "$(typed 'node -v')"
  apply
  same "[mise] 接管后" v20.20.2 "$(typed 'node -v')"
  same "[mise] 代理入口" v20.20.2 "$(agent 'node -v')"
  same "[mise] mise use 写入项目后生效" v18.20.8 "$(typed 'cd ~/p' "$m use node@18 >/dev/null 2>&1" 'node -v')"
  same "[mise] 代理进入同一项目" v18.20.8 "$(agent 'cd ~/p && node -v')"
}
volta_user() {
  home volta; curl -fsSL https://get.volta.sh | bash >/dev/null 2>&1
  login 'volta install node@20.20.2 >/dev/null 2>&1; volta install semver@7.6.0 >/dev/null 2>&1'
  same "[volta] 接管前" v20.20.2 "$(login 'node -v')"
  apply
  for s in login agent term; do same "[volta] $s" v20.20.2 "$($s 'node -v')"; done
  same "[volta] 全局包命令还在" 1.2.3 "$(login 'semver 1.2.3')"
  echo '{"name":"p"}' > ~/p/package.json; login 'cd ~/p && volta pin node@18.20.8 >/dev/null 2>&1'
  same "[volta] volta pin 生效" v18.20.8 "$(agent 'cd ~/p && node -v')"
}
sdkman_user() {
  home sdkman; curl -fsSL 'https://get.sdkman.io?ci=true' | bash >/dev/null 2>&1
  login "sdk install java 17-local $J17 >/dev/null 2>&1; sdk install java 21-local /usr/lib/jvm/java-21-openjdk-amd64 >/dev/null 2>&1; sdk default java 17-local >/dev/null"
  has "[SDKMAN] 接管前" 'version "17' "$(login 'java -version 2>&1')"
  apply
  has "[SDKMAN] 接管后" 'version "17' "$(login 'java -version 2>&1')"
  has "[SDKMAN] 代理入口" 'version "17' "$(agent 'java -version 2>&1')"
  has "[SDKMAN] sdk use 仍有效" 'version "21' "$(login 'sdk use java 21-local >/dev/null; java -version 2>&1')"
  has "[SDKMAN] sdk use 之后 mvn 一致" 'Java version: 21' "$(login 'sdk use java 21-local >/dev/null; mvn -v')"
}
asdf_user() {
  home asdf; local v=v0.18.0
  curl -fsSL "https://github.com/asdf-vm/asdf/releases/download/$v/asdf-$v-linux-amd64.tar.gz" | tar xz -C ~/.local/bin
  echo 'export PATH="$HOME/.asdf/shims:$PATH"' >> ~/.bashrc
  mkdir -p ~/.asdf/installs/nodejs && cp -r "$N20" ~/.asdf/installs/nodejs/20.20.2 && cp -r "$N18" ~/.asdf/installs/nodejs/18.20.8
  login 'asdf plugin add nodejs https://github.com/asdf-vm/asdf-nodejs.git >/dev/null 2>&1; asdf reshim nodejs; echo "nodejs 20.20.2" > ~/.tool-versions'
  same "[asdf] 接管前" v20.20.2 "$(login 'node -v')"
  apply
  for s in login agent; do same "[asdf] $s" v20.20.2 "$($s 'node -v')"; done
  login 'cd ~/p && asdf set nodejs 18.20.8'; same "[asdf] asdf set 生效" v18.20.8 "$(agent 'cd ~/p && node -v')"
}
moved_user() {
  # 换了位置的：放版本的目录挪到大盘上，原位留个链接；用到时才加载，变量平时看不到；写在 Go 自己的设置里。
  home moved; mkdir -p ~/disk ~/.nvm/versions ~/tools/nvm/versions/node ~/.config/go ~/gopath/pkg/mod/golang.org; cp "$REAL/.nvm/nvm.sh" ~/.nvm/; cp "$REAL/.nvm/nvm.sh" ~/tools/nvm/
  cp -r "$REAL/.nvm/versions/node" ~/disk/nodes; ln -s ~/disk/nodes ~/.nvm/versions/node; cp -r "$N18" ~/tools/nvm/versions/node/
  echo 'nvm() { unset -f nvm; export NVM_DIR="$HOME/tools/nvm"; . "$NVM_DIR/nvm.sh"; nvm "$@"; }' >> ~/.bashrc
  local go; go=$(dirname "$(dirname "$(readlink -f "$(command -v go || echo /usr/local/go/bin/go)")")"); cp -r "$go" ~/gopath/pkg/mod/golang.org/toolchain@v0.0.1-go1.99.9.linux-amd64; echo "GOPATH=$HOME/gopath" > ~/.config/go/env
  $CM scan > ~/scan 2>&1; local at
  for at in disk/nodes/v20 disk/nodes/v18 tools/nvm/versions/node/v18 gopath/pkg/mod/golang.org; do
    has "[换了位置] $at 找得到" "$at" "$(cat ~/scan)"; no "[换了位置] $at 认得出来，运行过" 没有运行过 "$(grep -F "$at" ~/scan)"
  done
  apply; same "[换了位置] 要 18 的项目用得上" v18.20.8 "$(echo 18 > ~/p/.nvmrc; agent 'cd ~/p && node -v')"
}
cloned_user() {
  # 管理器自己在一个 git 仓库里：整个 ~/.config 都进了仓库，dotfiles 里放着 nvm，克隆来的 Homebrew。接管之后它再装的，代理也要看得到。
  local how shelf
  for how in .config/nvm dotfiles/nvm homebrew/Cellar; do
    home "cloned-${how%%/*}"; mkdir -p ~/"${how%%/*}/.git"
    case $how in
      */nvm) shelf=~/$how/versions/node; mkdir -p "$shelf"; cp "$REAL/.nvm/nvm.sh" ~/"$how"/; echo "export NVM_DIR=\"\$HOME/$how\"; . \"\$NVM_DIR/nvm.sh\"" >> ~/.bashrc ;;
      *) shelf=~/$how/node; mkdir -p "$shelf" ~/homebrew/{bin,Library/Homebrew}; printf '#!/bin/sh\n' > ~/homebrew/bin/brew; chmod +x ~/homebrew/bin/brew
        ln -s ../Cellar/node/v18.20.8/bin/node ~/homebrew/bin/node; echo 'export PATH="$HOME/homebrew/bin:$PATH"' >> ~/.bashrc ;;
    esac
    cp -r "$N18" "$shelf/"; apply; same "[$how 在仓库里] 接管后" v18.20.8 "$(agent 'node -v')"
    cp -r "$N20" "$shelf/"; echo 20 > ~/p/.nvmrc; same "[$how 在仓库里] 之后再装的，代理也看得到" v20.20.2 "$(agent 'cd ~/p && node -v')"; rm -rf "$shelf"
  done
}
section 其他版本管理器
pids=()
for f in mise_user volta_user sdkman_user asdf_user moved_user cloned_user; do ( $f; exit "$fails" ) & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; fails=$((fails + $?)); done
finish
