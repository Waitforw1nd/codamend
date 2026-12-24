#!/bin/sh
# 在其他发行版的最小镜像里走一遍：诊断、救援、下载各运行时、撤销。以 root 启动，自己建普通用户。
# 只用 POSIX 语法：Alpine 里没有 bash。
set -u
CM=/codamend
fails=0
ok() { echo "  ok    [$ID] $1"; }
bad() { echo "  FAIL  [$ID] $1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1：期望 [$2]，实际 [$3]"; fi; }
has() { case "$3" in *"$2"*) ok "$1" ;; *) bad "$1：没有找到 [$2]，输出是：$(echo "$3" | head -c 600)" ;; esac; }
. /etc/os-release

case "$ID" in
  alpine) apk add -q --no-cache nodejs npm python3 openjdk17-jre-headless; adduser -D dev; shell=/bin/sh ;;
  fedora) dnf install -yq nodejs java-latest-openjdk-headless python3 util-linux >/dev/null 2>&1; useradd -m dev; shell=/bin/bash ;;
  ubuntu | debian) apt-get update -qq && apt-get install -yqq nodejs python3 ca-certificates >/dev/null 2>&1; useradd -m -s /bin/bash dev; shell=/bin/bash ;;
  arch) pacman -Syq --noconfirm nodejs npm python jre-openjdk-headless >/dev/null 2>&1; useradd -m dev; shell=/bin/bash ;;
  opensuse*) zypper -nq install nodejs-default python3 java-21-openjdk-headless util-linux shadow >/dev/null 2>&1; useradd -m dev; shell=/bin/bash ;;
esac
# 每次都像重新登录一样，从干净的环境开始。
as() { su dev -s /bin/sh -c "cd ~ && exec env -i HOME=/home/dev USER=dev SHELL=$shell TERM=xterm LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin $1" 2>&1 </dev/null; }
login() { as "$shell -lc '$1'"; }

home=/home/dev
files() { (cd $home && find . -maxdepth 1 -type f ! -name '.*history' | sort | xargs sha256sum); }
before=$(files)
node=$(login 'node -v'); py=$(login 'python3 -V'); has "现场：系统自带 Node" v "$node"
as "$CM doctor" > /tmp/doctor; has "诊断能跑完" 警告 "$(cat /tmp/doctor)"
as "$CM rescue --apply" > /tmp/apply; same "救援" 0 $?; grep -q 救援完成 /tmp/apply || cat /tmp/apply
same "node 版本不变" "$node" "$(login 'node -v')"
same "python3 版本不变" "$py" "$(login 'python3 -V')"
for cmd in node python3; do has "$cmd 已由垫片接管" ".codamend/shims/$cmd" "$(login "command -v $cmd")"; done
login 'codamend mirror cn' >/dev/null
for spec in node@20 python@3.11 java@21 go@1.24; do
  login "codamend install $spec" > /tmp/out; same "从国内镜像安装 $spec" 0 $?; grep -q 已就绪 /tmp/out || cat /tmp/out
done
has "node 20 能运行" v20. "$(as "env CODAMEND_NODE=20 $home/.codamend/shims/node -v")"
has "python 3.11 能运行，ssl 可用" "3.11" "$(as "env CODAMEND_PYTHON=3.11 $home/.codamend/shims/python3 -c 'import ssl,sys;print(sys.version)'")"
has "java 21 能运行" 'version "21' "$(as "env CODAMEND_JAVA=21 $home/.codamend/shims/java -version")"
has "go 1.24 能运行" go1.24 "$(as "env CODAMEND_GO=1.24 $home/.codamend/shims/go version")"
as "$home/.codamend/bin/codamend undo --all" >/dev/null; same "撤销" 0 $?
same "文件与之前一字不差" "$before" "$(files)"
echo; [ $fails = 0 ] && echo "$ID $VERSION_ID：全部通过" || echo "$ID ${VERSION_ID:-}：失败 $fails 项"
[ $fails = 0 ]
