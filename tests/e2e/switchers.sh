#!/bin/bash
# 更多版本管理器和常见的 shell 配置：接管后版本不变，它们自己的切换方式仍然有效。
# 运行时用本机已有的版本复制过去，不重复下载。
. "$(dirname "$0")/lib.sh"
REAL=$HOME
N18=$(echo "$REAL"/.nvm/versions/node/v18*); N20=$(echo "$REAL"/.nvm/versions/node/v20*); J17=$(echo "$REAL"/jdk/jdk-17*)
J21=/usr/lib/jvm/java-21-openjdk-amd64
V18=$(basename "$N18"); V20=$(basename "$N20"); V18=${V18#v}; V20=${V20#v}

home() { export HOME=$REAL/case-$1; ERR=$HOME/err; mkdir -p "$HOME/p" "$HOME/.local/bin"; cp /etc/skel/.profile /etc/skel/.bashrc "$HOME/"; }
# 全盘扫描看得到别的用例装的东西，所以等所有用例都准备好了再一起开始接管。
ready() {
  touch "$REAL/ready-$BASHPID"
  until [ "$(find "$REAL" -maxdepth 1 -name 'ready-*' | wc -l)" -ge "${#cases[@]}" ]; do sleep 0.1; done
}
apply() { ready; $CM rescue --apply "$@" > "$HOME/apply" 2>&1 || bad "$HOME 救援失败：$(tail -8 "$HOME/apply")"; }
rc() { cat >> ~/.bashrc; }
clone() { git clone -q --depth 1 "$@" 2>/dev/null; }
# 连同旧管理器的加载语句一起停用：版本仍然不变，它的垫片目录不再进 PATH。
retired() { # 名字 命令 期望
  $CM undo --all >/dev/null 2>&1; apply --retire all
  for s in login agent; do has "[$1] 停用它之后 $s 的版本不变" "$3" "$($s "$2")"; done
  no "[$1] 停用后不再加载" "$1/shims" "$(login 'echo $PATH')"
}
zlogin() { fresh SHELL=/bin/zsh zsh -lic "$1" 2>"$ERR" </dev/null; }

n_user() {
  home n; curl -fsSL https://raw.githubusercontent.com/tj/n/master/bin/n -o ~/.local/bin/n; chmod +x ~/.local/bin/n
  mkdir -p ~/n/n/versions/node; cp -r "$N20" ~/n/n/versions/node/"$V20"; cp -r "$N18" ~/n/n/versions/node/"$V18"
  rc <<< $'export N_PREFIX="$HOME/n"\nexport PATH="$N_PREFIX/bin:$PATH"'
  login "n $V20" >/dev/null
  same "[n] 接管前" "v$V20" "$(login 'node -v')"
  apply
  for s in login agent; do same "[n] 接管后 $s" "v$V20" "$($s 'node -v')"; done
  login "n $V18" >/dev/null
  for s in login agent; do same "[n] 用 n 切换后 $s" "v$V18" "$($s 'node -v')"; done
  echo 20 > ~/p/.nvmrc; same "[n] 切换后，声明了 20 的项目仍是 20" "v$V20" "$(agent 'cd ~/p && node -v')"
}
nodenv_user() {
  home nodenv; clone https://github.com/nodenv/nodenv ~/.nodenv
  mkdir -p ~/.nodenv/versions; cp -r "$N20" ~/.nodenv/versions/"$V20"; cp -r "$N18" ~/.nodenv/versions/"$V18"
  rc <<< 'eval "$(~/.nodenv/bin/nodenv init - bash)"'
  login "nodenv global $V20; nodenv rehash"
  same "[nodenv] 接管前" "v$V20" "$(login 'node -v')"
  apply
  for s in login agent; do same "[nodenv] 接管后 $s" "v$V20" "$($s 'node -v')"; done
  has "[nodenv] 认得出是谁装的" nodenv "$($CM ls)"
  login "cd ~/p && nodenv local $V18"; same "[nodenv] nodenv local 生效" "v$V18" "$(agent 'cd ~/p && node -v')"
  # 接管之后才装的版本，不用告诉 codamend 也要能用。
  local new; new=$(echo "$REAL"/.local/share/fnm/node-versions/v22*/installation); cp -r "$new" ~/.nodenv/versions/22.0.1
  echo 22 > ~/p/.node-version; has "[nodenv] 之后新装的版本也认得" v22. "$(agent 'cd ~/p && node -v')"
  same "[nodenv] nodenv shell 生效" "v$V18" "$(login "nodenv shell $V18; node -v")"
  retired nodenv 'node -v' "v$V20"
}
asdf_old() {
  home asdf-old; clone --branch v0.15.0 https://github.com/asdf-vm/asdf.git ~/.asdf
  mkdir -p ~/.asdf/installs/nodejs; cp -r "$N20" ~/.asdf/installs/nodejs/"$V20"; cp -r "$N18" ~/.asdf/installs/nodejs/"$V18"
  rc <<< $'. "$HOME/.asdf/asdf.sh"\n. "$HOME/.asdf/completions/asdf.bash"'
  login "asdf plugin add nodejs https://github.com/asdf-vm/asdf-nodejs.git; asdf reshim nodejs; asdf global nodejs $V20" >/dev/null 2>&1
  same "[asdf 0.15] 接管前" "v$V20" "$(login 'node -v')"
  apply
  for s in login agent; do same "[asdf 0.15] 接管后 $s" "v$V20" "$($s 'node -v')"; done
  same "[asdf 0.15] asdf shell 生效" "v$V18" "$(login "asdf shell nodejs $V18; node -v")"
  login "cd ~/p && asdf local nodejs $V18"; same "[asdf 0.15] asdf local 生效" "v$V18" "$(agent 'cd ~/p && node -v')"
  has "[asdf 0.15] asdf 自己没有受影响" "$V18" "$(login 'asdf list nodejs')"
}
jenv_user() {
  # 17 是自己解压的，没有放进 PATH，只在 jenv 里登记过。
  home jenv; clone https://github.com/jenv/jenv ~/.jenv
  rc <<< $'export PATH="$HOME/.jenv/bin:$PATH"\neval "$(jenv init -)"'
  login "jenv add $J17; jenv add $J21; jenv global 17; jenv enable-plugin export" >/dev/null 2>&1
  has "[jenv] 接管前" 'version "17' "$(login 'java -version 2>&1')"
  apply
  for s in login agent; do has "[jenv] 接管后 $s" 'version "17' "$($s 'java -version 2>&1')"; done
  has "[jenv] jenv shell 生效" 'version "21' "$(login 'jenv shell 21; java -version 2>&1')"
  login 'cd ~/p && jenv local 21'; has "[jenv] jenv local 生效" 'version "21' "$(agent 'cd ~/p && java -version 2>&1')"
  retired jenv 'java -version 2>&1' 'version "17'
}
goenv_user() {
  home goenv; clone https://github.com/go-nv/goenv ~/.goenv
  mkdir -p ~/.goenv/versions; cp -r /usr/local/go ~/.goenv/versions/1.22.12
  curl -fsSL "${MIRROR:-https://go.dev/dl}${MIRROR:+/go}/go1.24.4.linux-amd64.tar.gz" | tar xz -C ~/.goenv/versions
  mv ~/.goenv/versions/go ~/.goenv/versions/1.24.4
  rc <<< $'export GOENV_ROOT="$HOME/.goenv"\nexport PATH="$GOENV_ROOT/bin:$PATH"\neval "$(goenv init -)"'
  login 'goenv global 1.22.12; goenv rehash'
  has "[goenv] 接管前" go1.22.12 "$(login 'go version')"
  apply
  for s in login agent; do has "[goenv] 接管后 $s" go1.22.12 "$($s 'go version')"; done
  echo 'package main; func main() { println("built") }' > ~/p/main.go
  login 'cd ~/p && goenv local 1.24.4'; has "[goenv] goenv local 生效" go1.24.4 "$(agent 'cd ~/p && go version')"
  has "[goenv] 换了版本仍能编译" built "$(login 'cd ~/p && go run main.go 2>&1')"
  has "[goenv] goenv shell 生效" go1.24.4 "$(login 'goenv shell 1.24.4; go version')"
  retired goenv 'go version' go1.22.12
}
pnpm_user() {
  home pnpm; ln -s "$REAL/.nvm" ~/.nvm; curl -fsSL https://get.pnpm.io/install.sh | SHELL=/bin/bash bash - >/dev/null 2>&1
  login 'pnpm env use --global 20' > ~/pnpm-env 2>&1; local v; v=$(login 'node -v')
  has "[pnpm] 接管前" v20. "$v$(tail -3 ~/pnpm-env)"
  apply
  for s in login agent; do same "[pnpm] 接管后 $s" "$v" "$($s 'node -v')"; done
  has "[pnpm] pnpm 还能用" . "$(login 'pnpm --version')"
  # 新版 pnpm 的 node 是它自己的垫片，换了版本文件也不变。
  login 'pnpm runtime set node 18 -g' > ~/pnpm-env 2>&1; for s in login agent; do has "[pnpm] 用 pnpm 切换后 $s" v18. "$($s 'node -v')"; done
  echo 'nodejs 20.1.0' > ~/p/.tool-versions; has "[pnpm] 切换后，要 20 的项目用的是别处的 20" v20. "$(agent 'cd ~/p && node -v')"; has "[pnpm] 认得出是谁装的" pnpm "$(login 'codamend ls')"
}
proto_user() {
  home proto; curl -fsSL https://moonrepo.dev/install/proto.sh | bash -s -- --yes >/dev/null 2>&1
  login "proto install node $V20 --pin global; proto install node $V18" > ~/proto-log 2>&1
  same "[proto] 接管前" "v$V20" "$(login 'node -v')"
  apply
  for s in login agent; do same "[proto] 接管后 $s" "v$V20" "$($s 'node -v')"; done
  has "[proto] 认得出是谁装的" proto "$($CM ls)"
  login "cd ~/p && proto pin node $V18" >/dev/null 2>&1; same "[proto] proto pin 生效" "v$V18" "$(agent 'cd ~/p && node -v')"
}
direnv_user() {
  home direnv; curl -fsSL -o ~/.local/bin/direnv https://github.com/direnv/direnv/releases/latest/download/direnv.linux-amd64; chmod +x ~/.local/bin/direnv
  mkdir -p ~/.nvm/versions/node; cp -r "$N20" "$N18" ~/.nvm/versions/node/
  rc <<< $'export PATH="$HOME/.nvm/versions/node/v'"$V20"$'/bin:$HOME/.local/bin:$PATH"\neval "$(direnv hook bash)"'
  echo "PATH_add $HOME/.nvm/versions/node/v$V18/bin" > ~/p/.envrc; login 'direnv allow ~/p'
  same "[direnv] 接管前" "v$V20 v$V18" "$(typed 'node -v' 'cd ~/p' 'node -v' | xargs)"
  apply
  same "[direnv] 接管后，进出目录照常切换" "v$V20 v$V18 v$V20" "$(typed 'node -v' 'cd ~/p' 'node -v' 'cd ~' 'node -v' | xargs)"
}
omz_user() {
  home omz; ln -s "$REAL/.nvm" ~/.nvm
  sh -c "$(curl -fsSL https://raw.githubusercontent.com/ohmyzsh/ohmyzsh/master/tools/install.sh)" "" --unattended >/dev/null 2>&1
  sed -i 's/^plugins=.*/plugins=(git nvm node npm python golang docker)/' ~/.zshrc
  local v; v=$(zlogin 'node -v'); same "[oh-my-zsh] 接管前" "v$V20" "$v"
  apply
  same "[oh-my-zsh] 接管后" "$v" "$(zlogin 'node -v')"
  same "[oh-my-zsh] zsh -c 也一样" "$v" "$(fresh SHELL=/bin/zsh zsh -c 'node -v' 2>&1)"
  same "[oh-my-zsh] nvm use 仍有效" "v$V18" "$(zlogin 'nvm use 18 >/dev/null; node -v')"
  has "[oh-my-zsh] 插件还在" "git status" "$(zlogin 'alias gst; alias gss')"
  same "[oh-my-zsh] 启动没有报错" 0 "$(zlogin true; grep -vc 'gitstatus\|no job control' "$ERR")"
}

section 更多版本管理器
pids=()
read -ra cases <<< "${ONLY:-n_user nodenv_user asdf_old jenv_user goenv_user pnpm_user proto_user direnv_user omz_user}"
for f in "${cases[@]}"; do ( $f; exit "$fails" ) & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; fails=$((fails + $?)); done
finish
