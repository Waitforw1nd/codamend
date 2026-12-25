#!/bin/bash
# 在终端里切换过版本之后：再开一层、换一种 shell、重新加载启动脚本，结果都要和接管之前一样。
. "$(dirname "$0")/lib.sh"
REAL=$HOME; J17=$(echo ~/jdk/jdk-17*); P310=$(basename ~/.pyenv/versions/3.10*)
# 系统里另有一份 Node，`nvm deactivate` 之后用的就是它。
sudo cp -r ~/.nvm/versions/node/v18*/. /usr/local/
cat > /tmp/show <<'END'
jdk() { "$1" -version 2>&1 | head -1 | cut -d'"' -f2; }
echo "node $(node -v) $(python3 -V) java $(jdk java) JAVA_HOME $(jdk "${JAVA_HOME:+$JAVA_HOME/bin/}java")"
END
show='sh /tmp/show'

# 三种常见的配置：都装在 .bashrc 和 .zshrc 里的，懒加载 nvm 的，conda 一打开就激活 base 的。
setup() {
  # 几组同时跑，而 pyenv 每开一个终端就更新一次自己的垫片，所以垫片各用各的。
  mkdir -p ~/.config/fish ~/.pyenv; ln -s "$REAL"/{.nvm,miniforge3} ~/; ln -s "$REAL"/.pyenv/* ~/.pyenv/; rm ~/.pyenv/shims; cp -r "$REAL/.pyenv/shims" ~/.pyenv/; cp /etc/skel/.profile ~/; echo 'set -gx FOO 1' > ~/.config/fish/config.fish
  local pyenv='export PYENV_ROOT="$HOME/.pyenv"; export PATH="$PYENV_ROOT/bin:$PATH"' conda='. ~/miniforge3/etc/profile.d/conda.sh'
  local nvm='export NVM_DIR="$HOME/.nvm"; [ -s "$NVM_DIR/nvm.sh" ] && \. "$NVM_DIR/nvm.sh"' sh
  [ "$1" != lazy ] || nvm='nvm() { unset -f nvm; export NVM_DIR="$HOME/.nvm"; . "$NVM_DIR/nvm.sh"; nvm "$@"; }; export PATH="$HOME/.nvm/versions/node/v20.20.2/bin:$PATH"'
  [ "$1" != conda ] || conda+=$'\nconda activate base'
  cp /etc/skel/.bashrc ~/; for sh in bash zsh; do printf '%s\n' "$nvm" "$pyenv" "eval \"\$(pyenv init - $sh)\"" "$conda" >> ~/.${sh}rc; done
}
# 先切换，再从里到外换各种方式看一遍。前面几种不影响外层，最后两种会。
look() { # 外层的 shell，切换用的命令
  fresh SHELL="/bin/$1" "$1" -ic "$2
$show; for sh in bash zsh fish; do \$sh -ic '$show'; done; bash -c '$show'; bash -lic '$show'
. ~/.$1rc; $show; $2
exec $1 -ic '$show'" 2>/dev/null </dev/null
}
ways=(当前终端 "再开 bash" "再开 zsh" "再开 fish" "运行脚本" "再开登录终端" "重新加载启动脚本" "切换后 exec 自己")
switches() { # 配置名
  printf '%s\n' true
  [ "$1" = conda ] || printf '%s\n' "nvm use 18 >/dev/null"
  [ "$1" != plain ] || printf '%s\n' "nvm deactivate >/dev/null" "pyenv shell $P310" "pyenv shell system" "export JAVA_HOME=$J17 PATH=$J17/bin:\$PATH"
  [ "$1" = lazy ] || printf '%s\n' "conda activate" "conda activate ml" "conda deactivate"
}
compare() { # 配置名
  export HOME=$REAL/case-$1; mkdir -p "$HOME"; setup "$1"
  local sh switch i before after rows=0 switches; mapfile -t switches < <(switches "$1")
  all() { for sh in bash zsh; do for i in "${!switches[@]}"; do look "$sh" "${switches[$i]}" > ~/"$1-$sh-$i"; done; done; }
  all before; $CM rescue --apply > ~/apply 2>&1 || bad "[$1] 救援失败：$(tail -5 ~/apply)"; all after
  for sh in bash zsh; do for i in "${!switches[@]}"; do
    switch="$sh 里 ${switches[$i]% >/dev/null}"; mapfile -t before < ~/"before-$sh-$i"; mapfile -t after < ~/"after-$sh-$i"
    # 只改 JAVA_HOME、再登录一次：原来 java 和 JAVA_HOME 各是各的，接管之后 java 跟着 JAVA_HOME。
    case "$switch" in *JAVA_HOME*) before[5]=${after[5]}; has "[$1] $switch，再开登录终端，java 跟着 JAVA_HOME" "java 17." "${after[5]}" ;; esac
    if [ "${#before[@]}" = "${#ways[@]}" ] && [ "${before[*]}" = "${after[*]}" ]; then rows=$((rows + 1)); continue; fi
    for n in "${!ways[@]}"; do same "[$1] $switch，${ways[$n]}" "${before[$n]:-}" "${after[$n]:-}"; done
  done; done
  same "[$1] 每种切换、每种方式都一样" $((2 * ${#switches[@]})) "$rows"
}

section 切换过版本的终端
pids=()
for f in ${ONLY:-plain lazy conda}; do ( compare "$f"; exit "$fails" ) & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; fails=$((fails + $?)); done
finish
