#!/bin/bash
# 验收脚本共用的断言。所有判断都来自重新启动的 shell，不看 codamend 自己怎么说。
set -uo pipefail
CM=${CM:-/codamend}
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
# 桌面终端：继承登录会话的环境，再读一遍交互配置。
term() { fresh bash -lc "exec bash -ic '$1'" 2>"$ERR" </dev/null; }
errors() { grep -vcE 'no job control|terminal process group' "$ERR"; }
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
