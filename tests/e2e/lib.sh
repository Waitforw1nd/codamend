#!/bin/bash
# 验收脚本共用的断言。所有判断都来自重新启动的 shell，不看 codamend 自己怎么说。
set -uo pipefail
CM=${CM:-/codamend}
# 这些脚本借容器来模拟普通的机器：去掉 docker 留的标记，否则会按容器的规则诊断。container.sh 测的就是容器，留着它。
[ -n "${CONTAINER:-}" ] || sudo -n rm -f /.dockerenv 2>/dev/null
fails=0
ok() { printf '  ok    %s\n' "$1"; }
bad() { printf '  FAIL  %s\n' "$1"; fails=$((fails + 1)); }
# same 说明 期望 实际
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1：期望 [$2]，实际 [$3]"; fi; }
has() { if grep -qF -- "$2" <<<"$3"; then ok "$1"; else bad "$1：没有找到 [$2]，输出是：$(head -c 900 <<<"$3")"; fi; }
no() { if grep -qF -- "$2" <<<"$3"; then bad "$1：不该出现 [$2]"; else ok "$1"; fi; }
section() { printf '\n== %s\n' "$1"; }
finish() { printf '\n%s：%s\n' "$(basename "$0")" "$([ $fails = 0 ] && echo 全部通过 || echo "失败 $fails 项")"; [ "$fails" = 0 ]; exit; }

# 三个入口，都从最干净的环境开始。错误输出存到 $ERR。
ERR=$(mktemp)
fresh() { env -i HOME="$HOME" USER="$USER" SHELL=/bin/bash TERM=xterm LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin "$@"; }
login() { fresh bash -lic "$1" 2>"$ERR" </dev/null; }
agent() { fresh bash -lc "$1" 2>"$ERR" </dev/null; }
# ssh 主机 '命令'：sshd 启动的就是这样一个 bash。Debian 的 bash 看到 SSH_CLIENT，不交互也会读 .bashrc。
remote() { fresh SSH_CLIENT='127.0.0.1 50000 22' bash -c "$1" 2>"$ERR" </dev/null; }
# 桌面终端：继承登录会话的环境，再读一遍交互配置。
term() { fresh bash -lc "exec bash -ic '$1'" 2>"$ERR" </dev/null; }
# 真的打开一个终端，把命令逐行敲进去，只留下版本号和以 = 开头的行。OPEN 是打开终端的命令。
typed() {
  printf '%s\n' "$@" exit | fresh script -qec "${OPEN:-bash -li}" /dev/null 2>/dev/null |
    sed -E 's/\x1b\][^\x07]*\x07//g; s/\x1b\[[?>=0-9;]*[a-zA-Z]//g; s/\x1b([=>]|\(B)//g; s/\r//g' | grep -aE '^(=|v[0-9]|Python [0-9])'
}
# nvm 的安装脚本往启动脚本里加的那几行。
NVM='export NVM_DIR="$HOME/.nvm"
[ -s "$NVM_DIR/nvm.sh" ] && \. "$NVM_DIR/nvm.sh"'
errors() { grep -vcE 'no job control|terminal process group' "$ERR"; }
# 每个用例用一个单独的账户，各有一份自己的 nvm 和 JDK 17：别人家里的安装看不见，也不算自己的。
# 脚本以 `case 用例名` 重新进入自己；要用 root 先准备的，写成函数 before_用例名。
accounts() {
  local pids=() f p
  for f in ${ONLY:-$*}; do
    (
      u=u-$f; export H=/home/$u; sudo useradd -m -s /bin/bash "$u"; sudo cp -r ~/.nvm ~/jdk "$H/"
      ! declare -F "before_$f" >/dev/null || "before_$f"
      sudo chown -R "$u:" "$H"; sudo chmod 700 "$H"
      sudo -u "$u" env -i HOME="$H" USER="$u" LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin CM="$CM" MIRROR="${MIRROR:-}" bash "$0" case "$f"
    ) & pids+=($!)
  done
  for p in "${pids[@]}"; do wait "$p"; fails=$((fails + $?)); done
}
as_account() { [ "${1:-}" != case ] || { cd ~ && "$2"; exit "$fails"; }; }
# 写好 .bashrc：系统自带的内容，加上标准输入里的。
rc() { cp /etc/skel/.profile ~/; cat /etc/skel/.bashrc - > ~/.bashrc; }
apply() { $CM rescue --apply "$@" > ~/apply 2>&1 || bad "$USER 救援失败：$(tail -5 ~/apply)"; }
plan() { login "codamend rescue 2>/dev/null || $CM rescue 2>/dev/null" | sed -n '/默认版本/,/启动脚本/p'; }
# 用 nvm 做点什么，下载走缓存。
nvm_do() { login "${MIRROR:+export NVM_NODEJS_ORG_MIRROR=$MIRROR/node; }$1" >/dev/null 2>&1; }
# 清理说没人用的那些版本，每行一条卸载命令，可以照抄执行。
idle() { sed -n '/没有发现谁在用/,/^$/p' | awk -F'  +' 'NF >= 5 { print $5 }'; }
# 救援会碰的全部内容：启动脚本原文、虚拟环境配置、每个链接的指向。
state() {
  for f in ~/.bashrc ~/.profile ~/.bash_profile ~/.zshenv ~/.zprofile ~/.zshrc ~/work/*/.venv/pyvenv.cfg; do
    [ -e "$f" ] && echo "$f $(sha256sum < "$f") $(stat -c '%a %U' "$f")" || echo "$f 不存在"
  done
  find ~/.local/bin ~/work/*/.venv/bin -printf '%p %y %l\n' 2>/dev/null | sort
}
# 每个命令最终落到哪个文件。fnm 每开一个 shell 都新建随机目录，统一掉。
commands() {
  "$1" 'IFS=:; for d in $PATH; do for f in "$d"/*; do [ -x "$f" ] && [ -f "$f" ] && echo "${f##*/} $f"; done; done' |
    sed -E 's#fnm_multishells/[^/]*#fnm_multishells/X#' | awk '!s[$1]++' | sort
}
