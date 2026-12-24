#!/bin/bash
# 不同的登录 shell、不同的进入方式，以及什么都没装的新机器。
. "$(dirname "$0")/lib.sh"
REAL=$HOME
NVM='export NVM_DIR="$HOME/.nvm"
[ -s "$NVM_DIR/nvm.sh" ] && \. "$NVM_DIR/nvm.sh"'

home() {
  export HOME=$REAL/case-$1; ERR=$HOME/err
  mkdir -p "$HOME/.local/bin" && ln -s "$REAL/.nvm" "$HOME/.nvm"; cp /etc/skel/.profile /etc/skel/.bashrc "$HOME/"
}
# run 登录shell 命令...
as() { local sh=$1; shift; env -i HOME="$HOME" USER="$USER" SHELL="$sh" TERM=xterm LANG=C.UTF-8 PATH=/usr/bin:/bin "$@" 2>"$ERR" </dev/null; }
rescue_as() { as "$1" $CM rescue --apply > "$HOME/apply" || bad "$1 救援失败：$(tail -5 "$HOME/apply" "$ERR")"; }

zsh_user() {
  home zsh; echo "$NVM" > ~/.zshrc; cp ~/.zshrc ~/orig; rescue_as /bin/zsh
  for f in -lic -ic -lc -c; do same "[zsh $f]" v20.20.2 "$(as /bin/zsh zsh $f 'node -v')"; done
  same "[zsh] nvm use 仍有效" v18 "$(as /bin/zsh zsh -lic 'nvm use 18 >/dev/null; node -v' | cut -d. -f1)"
  same "[zsh] 切换后的子 shell 一致" v18 "$(as /bin/zsh zsh -lic 'nvm use 18 >/dev/null; zsh -c "node -v"' | cut -d. -f1)"
  same "[zsh 用户] AI 代理用 bash 也一致" v20.20.2 "$(as /bin/zsh bash -lc 'node -v')"
  as /bin/zsh $CM undo >/dev/null
  same "[zsh] 撤销后不留新文件" "" "$(diff ~/orig ~/.zshrc; ls ~/.zshenv ~/.zprofile 2>/dev/null)"
}
fish_user() {
  home fish; mkdir -p ~/.config/fish; echo 'set -gx FOO 1' > ~/.config/fish/config.fish; rescue_as /usr/bin/fish
  for f in -lic -ic -lc -c; do same "[fish $f]" v20.20.2 "$(as /usr/bin/fish fish $f 'node -v')"; done
  same "[fish] 激活虚拟环境" "$HOME/v" "$(python3 -m venv --without-pip ~/v; as /usr/bin/fish fish -lic 'source ~/v/bin/activate.fish; python -c "import sys;print(sys.prefix)"')"
}
sh_user() {
  home sh; rescue_as /bin/sh
  same "[sh 登录]" v20.20.2 "$(as /bin/sh sh -lc 'node -v')"
  same "[sh 登录] AI 代理" v20.20.2 "$(as /bin/sh bash -lc 'node -v')"
}
ssh_command() {
  home ssh; echo "$NVM" >> ~/.bashrc; rescue_as /bin/bash
  # Debian 的 bash 发现自己由 sshd 启动时，即使非交互也会读 .bashrc。
  same "[ssh 主机 命令]" v20.20.2 "$(env -i HOME="$HOME" SSH_CLIENT='1.1.1.1 1 22' PATH=/usr/bin:/bin bash -c 'node -v' 2>"$ERR")"
}
twice() {
  home twice; echo "$NVM" >> ~/.bashrc; cp ~/.bashrc ~/orig; rescue_as /bin/bash
  as /bin/bash $CM rescue --apply --retire nvm > ~/retire; same "[先救援再停用 nvm]" 0 $?
  no "[先救援再停用 nvm] nvm 不再加载" function "$(as /bin/bash bash -lic 'type -t nvm')"
  same "[先救援再停用 nvm] 版本不变" v20.20.2 "$(as /bin/bash bash -lic 'node -v')"
  as /bin/bash $CM undo --all >/dev/null; same "[undo --all] 回到最初" "" "$(diff ~/orig ~/.bashrc)"
}
unloved() {
  home nushell; rescue_as /bin/false
  has "[不认识的 shell] 说明怎么办" SHELL_UNSUPPORTED "$(as /bin/false $CM doctor --json)"
}

section 登录方式
pids=()
for f in zsh_user fish_user sh_user ssh_command twice unloved; do ( $f; exit "$fails" ) & pids+=($!); done
for p in "${pids[@]}"; do wait "$p"; fails=$((fails + $?)); done
finish
