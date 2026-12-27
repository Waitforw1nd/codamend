#!/bin/bash
# 清理说没人用的那一份，把给出的命令原样交给 AI 代理执行：删掉的就是它，别的不受影响。
# 每个用例一个 Linux 账户，互相看不见；运行时用本机已有的版本复制过去，管理器都是真的。
. "$(dirname "$0")/lib.sh"
N18=$(echo ~/.nvm/versions/node/v18*); N20=$(echo ~/.nvm/versions/node/v20*); V18=${N18##*/v}; V20=${N20##*/v}
clone() { git clone -q --depth 1 "$@" 2>/dev/null; }
shelve() { mkdir -p "$1"; cp -r "$N20" "$1/$V20"; cp -r "$N18" "$1/$V18"; } # 把两个 Node 放进 nodenv、asdf 那样的目录
spare() { # 名字 没人用的目录 命令里要有的字 看版本的命令 期望
  local out how; same "[$1] 之前" "$5" "$(login "$4")"; apply; out=$(login 'codamend clean 2>/dev/null')
  how=$(sed -n '/没有发现谁在用/,/^$/p' <<<"$out" | grep -F "  ${2/#$HOME/\~}  " | awk -F'  +' '{ print $5 }')
  has "[$1] 建议卸载没人用的那份" "$3" "$how"; [ -e "$2" ] || bad "[$1] 目录本来就不在，测不出来"
  same "[$1] AI 代理照抄就能卸掉" "0 不在" "$(agent "$how" >~/uninstall.log 2>&1; echo $?) $([ -e "$2" ] && echo "还在 $(cat ~/uninstall.log "$ERR" | tail -n 4)" || echo 不在)"
  same "[$1] 各个入口的版本不变" "$5 $5" "$(login "$4") $(agent "$4")"
}
node='node -v'

fnm_user() {
  curl -fsSL https://fnm.vercel.app/install | bash >/dev/null 2>&1; local d=~/.local/share/fnm; local e="export PATH=$d:\$PATH; eval \"\$(fnm env)\""
  for v in "$N18" "$N20"; do mkdir -p "$d/node-versions/${v##*/}"; cp -r "$v" "$d/node-versions/${v##*/}/installation"; done; rm -r ~/.nvm; rc <<<"$e"; login "fnm default $V20" >/dev/null
  spare fnm "$d/node-versions/v$V18/installation" "fnm uninstall $V18" "$node" "v$V20"
}
n_user() {
  curl -fsSL https://raw.githubusercontent.com/tj/n/master/bin/n -o ~/n.sh; mkdir -p ~/.local/bin; install -m 755 ~/n.sh ~/.local/bin/n; shelve ~/n/n/versions/node; rm -r ~/.nvm
  rc <<<$'export N_PREFIX="$HOME/n"\nexport PATH="$N_PREFIX/bin:$HOME/.local/bin:$PATH"'; login "n $V20" >/dev/null; spare n ~/n/n/versions/node/"$V18" "n rm $V18" "$node" "v$V20"
}
nodenv_user() {
  clone https://github.com/nodenv/nodenv ~/.nodenv; clone https://github.com/nodenv/node-build ~/.nodenv/plugins/node-build; shelve ~/.nodenv/versions; rm -r ~/.nvm
  rc <<<'eval "$(~/.nodenv/bin/nodenv init - bash)"'; login "nodenv global $V20; nodenv rehash"; spare nodenv ~/.nodenv/versions/"$V18" "nodenv uninstall -f $V18" "$node" "v$V20"
}
asdf_old() {
  clone --branch v0.15.0 https://github.com/asdf-vm/asdf.git ~/.asdf; shelve ~/.asdf/installs/nodejs; rm -r ~/.nvm; rc <<<'. "$HOME/.asdf/asdf.sh"'
  login "asdf plugin add nodejs https://github.com/asdf-vm/asdf-nodejs.git; asdf reshim nodejs; asdf global nodejs $V20" >/dev/null 2>&1; spare "asdf 0.15" ~/.asdf/installs/nodejs/"$V18" "asdf uninstall nodejs $V18" "$node" "v$V20"
}
asdf_new() {
  mkdir -p ~/.local/bin; curl -fsSL https://github.com/asdf-vm/asdf/releases/download/v0.18.0/asdf-v0.18.0-linux-amd64.tar.gz | tar xz -C ~/.local/bin; shelve ~/.asdf/installs/nodejs; rm -r ~/.nvm
  rc <<<'export PATH="$HOME/.asdf/shims:$HOME/.local/bin:$PATH"'; login "asdf plugin add nodejs https://github.com/asdf-vm/asdf-nodejs.git; asdf reshim nodejs; echo 'nodejs $V20' > ~/.tool-versions" >/dev/null 2>&1
  spare "asdf 0.18" ~/.asdf/installs/nodejs/"$V18" "asdf uninstall nodejs $V18" "$node" "v$V20"
}
mise_user() {
  curl -fsSL https://mise.run | sh >/dev/null 2>&1; shelve ~/.local/share/mise/installs/node; rm -r ~/.nvm; rc <<<'eval "$(~/.local/bin/mise activate bash --shims)"'
  ~/.local/bin/mise use -g "node@$V20" >/dev/null 2>&1; spare mise ~/.local/share/mise/installs/node/"$V18" "mise uninstall node@$V18" "$node" "v$V20"
}
proto_user() {
  curl -fsSL https://moonrepo.dev/install/proto.sh | bash -s -- --yes >/dev/null 2>&1; rm -r ~/.nvm; login "proto install node $V20 --pin global; proto install node $V18" >/dev/null 2>&1
  spare proto ~/.proto/tools/node/"$V18" "proto uninstall node $V18" "$node" "v$V20"
}
pnpm_user() {
  # 新版只有一个全局的 Node，没有多余的可卸；旧版把每个版本各放一个目录。
  curl -fsSL https://get.pnpm.io/install.sh | PNPM_VERSION=10.20.0 SHELL=/bin/bash bash - >/dev/null 2>&1; rm -r ~/.nvm; login 'pnpm env add --global 18 20; pnpm env use --global 20' >/dev/null 2>&1
  local d; d=$(find ~/.local/share/pnpm/nodejs -mindepth 1 -maxdepth 1 -name '18.*'); spare pnpm "$d" "pnpm env remove --global ${d##*/}" "$node" "$(login 'node -v')"
}
goenv_user() {
  clone https://github.com/go-nv/goenv ~/.goenv; mkdir -p ~/.goenv/versions; cp -r /usr/local/go ~/.goenv/versions/1.22.12; cp -r /usr/local/go ~/.goenv/versions/1.21.9; sed -i 's/^go1.22.12/go1.21.9/' ~/.goenv/versions/1.21.9/VERSION
  rc <<<$'export PATH="$HOME/.goenv/bin:$PATH"\neval "$(goenv init -)"'; login 'goenv global 1.22.12; goenv rehash'; spare goenv ~/.goenv/versions/1.21.9 "goenv uninstall -f 1.21.9" "go version | cut -d' ' -f3" go1.22.12
}
sdkman_user() {
  curl -fsSL 'https://get.sdkman.io?ci=true' | bash >/dev/null 2>&1; mkdir -p ~/.sdkman/candidates/java; cp -rL /usr/lib/jvm/java-21-openjdk-amd64 ~/.sdkman/candidates/java/21-open 2>/dev/null; mv ~/jdk/jdk-17* ~/.sdkman/candidates/java/17-tem
  login 'sdk default java 21-open' >/dev/null; spare SDKMAN ~/.sdkman/candidates/java/17-tem "sdk uninstall java 17-tem" 'java -version 2>&1 | grep -o "version \"[0-9]*"' 'version "21'
}
jabba_user() {
  curl -fsSL https://github.com/shyiko/jabba/raw/master/install.sh | bash >/dev/null 2>&1; mkdir -p ~/.jabba/jdk; cp -rL /usr/lib/jvm/java-21-openjdk-amd64 ~/.jabba/jdk/openjdk@1.21.0 2>/dev/null; mv ~/jdk/jdk-17* ~/.jabba/jdk/temurin@1.17.0
  login 'jabba alias default openjdk@1.21.0'; echo 'jabba use default' >> ~/.bashrc; spare jabba ~/.jabba/jdk/temurin@1.17.0 "jabba uninstall temurin@1.17.0" 'java -version 2>&1 | grep -o "version \"[0-9]*"' 'version "21'
}
before_gvm_user() { sudo apt-get update -qq >/dev/null 2>&1; sudo apt-get install -y -qq make bison gcc bsdmainutils >/dev/null 2>&1; }
gvm_user() {
  curl -fsSL https://raw.githubusercontent.com/moovweb/gvm/master/binscripts/gvm-installer | bash >/dev/null 2>&1; mkdir -p ~/.gvm/gos
  for v in 1.22.12 1.21.9; do cp -r /usr/local/go ~/.gvm/gos/go$v; mkdir -p ~/.gvm/pkgsets/go$v/global; printf 'export gvm_go_name; gvm_go_name="go%s"\nexport GOROOT; GOROOT="$GVM_ROOT/gos/go%s"\nexport PATH; PATH="$GVM_ROOT/gos/go%s/bin:$GVM_ROOT/bin:$PATH"\n' $v $v $v > ~/.gvm/environments/go$v; done
  sed -i 's/^go1.22.12/go1.21.9/' ~/.gvm/gos/go1.21.9/VERSION; cp ~/.gvm/environments/go1.22.12 ~/.gvm/environments/default; spare gvm ~/.gvm/gos/go1.21.9 "gvm uninstall go1.21.9" "go version | cut -d' ' -f3" go1.22.12
}
before_pyenv_user() { sudo cp -r ~/.pyenv "$H/"; }
pyenv_user() {
  local v; v=$(basename ~/.pyenv/versions/3.10*); cp -r ~/.pyenv/versions/"$v" ~/.pyenv/versions/3.10.1; rc <<<'export PATH="$HOME/.pyenv/bin:$PATH"; eval "$(pyenv init - bash)"'; echo "$v" > ~/.pyenv/version
  mv ~/.pyenv/versions/3.10.1 ~/.pyenv/versions/backup; spare pyenv ~/.pyenv/versions/backup "pyenv uninstall -f backup" 'python3 -V' "Python $v"
}
before_nvm_moved() { sudo mv "$H/.nvm" /opt/node; sudo chown -R "$u:" /opt/node; }
nvm_moved() { V18=$(basename /opt/node/versions/node/v18*); V18=${V18#v}; V20=$(basename /opt/node/versions/node/v20*); V20=${V20#v}; rc <<<"${NVM/\$HOME\/.nvm//opt/node}"; spare "nvm 装在 /opt/node" "/opt/node/versions/node/v$V18" "NVM_DIR=/opt/node" "$node" "v$V20"; }

as_account "$@"
section 照抄各个管理器的卸载命令
accounts fnm_user n_user nodenv_user asdf_old asdf_new mise_user proto_user pnpm_user goenv_user gvm_user sdkman_user jabba_user pyenv_user nvm_moved
finish
