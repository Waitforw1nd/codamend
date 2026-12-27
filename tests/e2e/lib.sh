#!/bin/bash
# 验收脚本共用的断言。所有判断都来自重新启动的 shell，不看 codamend 自己怎么说。
set -uo pipefail
# 这些脚本会改启动脚本、装卸版本、删文件，绝不能在真实的机器上跑。容器里只有脚本，没有整个仓库。
[ ! -e "$(dirname "$0")/../../Cargo.toml" ] || { echo "它会改动整台机器，不要直接运行。用 tests/e2e/run.sh，在容器里跑" >&2; exit 1; }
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
# 陷阱：一个小程序，运行一下就会留下记号 $2。like 目录 [主版本]：把它摆成一份 Node 的样子。
snare() {
  /usr/bin/python3 - "$1" "$2" <<'PY'
import struct, sys
code = lambda at: b"\xb8\2\0\0\0\xbf" + struct.pack("<I", at) + b"\xbe\x41\0\0\0\xba\xa4\1\0\0\x0f\5\xb8\x3c\0\0\0\x31\xff\x0f\5"
base = 0x400000; body = code(base + 120 + len(code(0))) + sys.argv[2].encode() + b"\0"; size = 120 + len(body)
head = struct.pack("<HHIQQQIHHHHHH", 2, 62, 1, base + 120, 64, 0, 0, 64, 56, 1, 0, 0, 0)
load = struct.pack("<IIQQQQQQ", 1, 5, 0, base, base, size, size, 4096)
open(sys.argv[1], "wb").write(b"\x7fELF\2\1\1" + bytes(9) + head + load + body)
PY
  chmod +x "$1"
}
like() { mkdir -p "$1"/{bin,include/node}; cp "${TRAP:-$HOME/trap}" "$1/bin/node"; printf '#define NODE_%s_VERSION %s\n' MAJOR "${2:-50}" MINOR 50 PATCH 50 > "$1/include/node/node_version.h"; }
# 每个用例用一个单独的账户，各有一份自己的 nvm 和 JDK 17：别人家里的安装看不见，也不算自己的。
# 脚本以 `case 用例名` 重新进入自己；要用 root 先准备的，写成函数 before_用例名。
# 每个账户要 700 MB，一次只开几个，做完就删，不然一组能写掉十几个 GB。
accounts() {
  local pids=() f p
  for f in ${ONLY:-$*}; do
    while [ "$(jobs -rp | wc -l)" -ge 5 ]; do sleep 0.2; done
    (
      u=u-$f; export H=/home/$u; sudo useradd -m -s /bin/bash "$u"; sudo cp -r ~/.nvm ~/jdk "$H/"
      ! declare -F "before_$f" >/dev/null || "before_$f"
      sudo chown -R "$u:" "$H"; sudo chmod 700 "$H"
      sudo -u "$u" env -i HOME="$H" USER="$u" LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin CM="$CM" MIRROR="${MIRROR:-}" bash "$0" case "$f"
      code=$?; sudo rm -rf "$H"; exit $code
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

# 下面几个和网页打交道。
HERE=$(cd "$(dirname "$0")" && pwd)
page() { /usr/bin/python3 "$HERE/page.py" "$@"; }
until_() { same "$1" yes "$(page until "$2")"; }
# 打开网页，等它能用；网址存到 $URL，进程号存到 $SERVER。把 QUIET 设成空的，就会弹出浏览器。
serve() {
  $CM open ${QUIET---no-browser} > ~/open.log 2>&1 & SERVER=$!
  for _ in $(seq 100); do URL=$(grep -o 'http://127[^ ]*' ~/open.log) && return; sleep 0.1; done
  bad "网页没有开起来：$(cat ~/open.log)"; finish
}
# 等那个进程自己结束，最多这么多秒。
gone() { for _ in $(seq "$(($2 * 5))"); do kill -0 "$1" 2>/dev/null || { echo yes; return; }; sleep 0.2; done; echo no; }
# 重新扫描，等结果出来。
rescan() {
  local at; at=$(page get 'o["at"]'); [ "$at" != None ] || { page until 'o["at"]' >/dev/null; return; }
  page raw scan >/dev/null; page until "o['at'] > '$at'" >/dev/null
}
