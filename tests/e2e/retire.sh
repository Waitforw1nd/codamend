#!/bin/bash
# 接管的同时停用全部旧版本管理器。
. "$(dirname "$0")/lib.sh"

before=$(state); was_node=$(login 'node -v'); was_py=$(login 'python3 -V')
commands login > /tmp/before
ms() { local t; t=$(date +%s%N); login true; echo $((($(date +%s%N) - t) / 1000000)); }

section 停用旧管理器
old=$(ms)
$CM rescue --apply --retire all > /tmp/retire 2>&1; code=$?
same "退出码" 0 $code; [ $code = 0 ] || { cat /tmp/retire; exit 1; }
new=$(ms); printf '  打开终端：%s 毫秒 → %s 毫秒\n' "$old" "$new"
[ "$new" -lt "$old" ] && ok "终端打开得更快" || bad "终端没有变快"
no "nvm 不再加载" nvm "$(login 'type nvm')"
for scene in login agent term; do
  same "$scene 的 node 版本不变" "$was_node" "$($scene 'node -v')"
  same "$scene 的 python3 版本不变" "$was_py" "$($scene 'python3 -V')"
done
has "别的版本里的全局工具还在" hi "$(login 'cowsay hi')"
has "conda 环境不受影响" 'Python 3.11' "$(login 'conda activate ml; python -V')"
lost=$(join -v1 <(cut -d' ' -f1 /tmp/before | sort) <(commands login | cut -d' ' -f1 | sort) | tr '\n' ' ')
same "没有丢失任何命令" "" "$lost"

section 撤销
$CM undo >/dev/null 2>&1; same "退出码" 0 $?
same "文件与之前一字不差" "" "$(diff <(echo "$before") <(state))"
finish
