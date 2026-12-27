#!/bin/sh
# 在各种发行版的最小镜像里走一遍：诊断、救援、下载各运行时、撤销。以 root 启动，自己建普通用户。
# 只用 POSIX 语法：Alpine 里没有 bash。
# 变量 MIRROR 可以指定一个本地缓存，免得每个镜像都去外网下载。
# 变量 REPO_SED 是一条 sed 表达式，用来把系统自己的 yum 源换成更快的镜像。
# 变量 SKIP_JAVA 不为空时不下载 Java：它的版本信息只来自 Adoptium 的接口，那里下线时用。
set -u
# 见 lib.sh。
[ ! -e "$(dirname "$0")/../../Cargo.toml" ] || { echo "它会改动整台机器，不要直接运行。用 tests/e2e/run.sh，在容器里跑" >&2; exit 1; }
CM=/codamend
# 借容器来模拟普通的机器：去掉 docker 留的标记，否则会按容器的规则诊断。
rm -f /.dockerenv
fails=0
ok() { echo "  ok    [$NAME] $1"; }
bad() { echo "  FAIL  [$NAME] $1"; fails=$((fails + 1)); }
same() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1：期望 [$2]，实际 [$3]"; fi; }
has() { case "$3" in *"$2"*) ok "$1" ;; *) bad "$1：没有找到 [$2]，输出是：$(echo "$3" | head -c 600)" ;; esac; }
. /etc/os-release
NAME="$ID ${VERSION_ID:-}"
there() { command -v "$1" >/dev/null 2>&1; }

# 停止维护的系统，软件源已经搬到归档站。
case "$ID ${VERSION_ID:-}" in
  "centos 7") sed -i 's/^mirrorlist/#mirrorlist/; s|^#baseurl=http://mirror.centos.org|baseurl=http://vault.centos.org|' /etc/yum.repos.d/*.repo ;;
  "debian 10") echo 'deb http://archive.debian.org/debian buster main' > /etc/apt/sources.list ;;
  "debian 11") echo 'deb http://archive.debian.org/debian bullseye main' > /etc/apt/sources.list; rm -f /etc/apt/sources.list.d/* ;;
esac
[ -z "${REPO_SED:-}" ] || sed -i "$REPO_SED" /etc/yum.repos.d/*.repo
if there apk; then
  get() { apk add -q --no-cache "$1"; }
elif there apt-get; then
  apt-get update -qq >/dev/null 2>&1; get() { apt-get install -yqq "$1"; }
elif there dnf; then
  get() { dnf install -yq "$1"; }
elif there yum; then
  get() { yum install -yq "$1"; }
elif there zypper; then
  get() { zypper -nq install "$1"; }
elif there pacman; then
  pacman -Syq --noconfirm >/dev/null 2>&1; get() { pacman -Sq --noconfirm "$1"; }
elif there xbps-install; then
  xbps-install -Syu xbps >/dev/null 2>&1; get() { xbps-install -y "$1"; }
fi
# 每组装第一个有的；这个系统没有就算了。
pkg() { for p in "$@"; do get "$p" >/dev/null 2>&1 && return; done; }
there useradd || there adduser || { pkg shadow-utils shadow; }
there su || pkg util-linux
pkg ca-certificates
pkg nodejs nodejs-default nodejs22 nodejs20
pkg python3 python python311
pkg java-21-openjdk-headless java-17-openjdk-headless openjdk17-jre-headless openjdk-17-jre-headless openjdk-21-jre-headless openjdk-11-jre-headless \
  java-latest-openjdk-headless java-17-amazon-corretto-headless jre-openjdk-headless java-1.8.0-openjdk-headless openjdk17-jre
shell=/bin/bash; [ -x $shell ] || shell=/bin/sh
if there useradd; then useradd -m -s $shell dev; else adduser -D dev; fi

# 每次都像重新登录一样，从干净的环境开始。
as() { su dev -s /bin/sh -c "cd ~ && exec env -i HOME=/home/dev USER=dev SHELL=$shell TERM=xterm LANG=C.UTF-8 PATH=/usr/local/bin:/usr/bin:/bin $1" 2>&1 </dev/null; }
login() { as "$shell -lc '$1'"; }
# 系统自带的命令各是什么版本。参数是要看的命令名，不写就列出全部有的。
versions() {
  for c in "node -v" "python3 -V" "python -V" "pip3 -V" "npm -v" "java -version"; do
    case " ${1-${c% *}} " in *" ${c% *} "*) login "command -v ${c% *} >/dev/null && $c" | head -1 | sed "s/^/${c% *} /" ;; esac
  done
}

home=/home/dev
# 有的精简镜像里没有 find 和 xargs，用了就等于没查。
files() { (cd $home && for f in .[!.]* *; do case $f in .*history) ;; *) [ ! -f "$f" ] || [ -L "$f" ] || sha256sum "$f" ;; esac; done); }
before=$(files); was=$(versions); had=$(echo "$was" | cut -d' ' -f1 | tr '\n' ' ')
echo "  现场：$(echo "$was" | cut -c1-60 | tr '\n' '|')"
as "$CM doctor" > /tmp/doctor; has "诊断能跑完" 同一条命令在不同入口下的版本 "$(cat /tmp/doctor)"
# `ssh 主机 '命令'` 读不读 .bashrc 是编译 bash 时定的，各家不同。诊断里列不列这个入口，要和实际一致。
remote() { as "env SSH_CLIENT=127.0.0.1 ${2:-} $shell -c '$1'"; }
mkdir $home/t; echo 'echo read' > $home/t/.bashrc; reads=no; case $(remote : HOME=$home/t) in *read*) reads=yes ;; esac; rm -r $home/t
listed=no; grep -q 'SSH 远程命令' /tmp/doctor && listed=yes; same "ssh 远程命令读不读启动脚本，诊断得对" $reads $listed
# 只有 requirements.txt 的项目：给出的命令照抄就能装上。Debian 要先用 root 装一个包，最小镜像里没有 sudo，直接用 root 做。
if there python3; then
  mkdir $home/need; echo cowsay > $home/need/requirements.txt; chown -R dev $home/need
  fix=$(login "cd need && $CM" | sed -n 's/^本项目 .*个依赖没装[^ ]*  *//p'); echo "  命令：$fix"
  case $fix in "sudo "*) root=${fix%% && *}; sh -c "${root#sudo }" >/dev/null 2>&1; fix=${fix#* && } ;; esac
  as "$shell -lc 'cd need && $fix'" > /tmp/out; has "装依赖的命令照抄能用" yes "$(as "need/.venv/bin/python -c 'import cowsay; print(\"yes\")'"; tail -3 /tmp/out)"
  rm -r $home/need
fi
as "$CM rescue --apply" > /tmp/apply; same "救援" 0 $?; grep -q 救援完成 /tmp/apply || cat /tmp/apply
same "原来有的命令，版本都不变" "$was" "$(versions "$had")"
for cmd in node python3 java; do
  # 系统自带的那份本来就启动不了时（Anolis 23 的 nodejs），没有能接管的版本。
  flag=--version; [ $cmd = java ] && flag=-version
  if there $cmd && login "$cmd $flag" >/dev/null; then
    has "$cmd 已由垫片接管" ".codamend/shims/bin/$cmd" "$(login "command -v $cmd")"
    [ $reads = no ] || has "ssh 远程命令里的 $cmd 也是" ".codamend/shims/bin/$cmd" "$(remote "command -v $cmd")"
  fi
done

if [ -n "${MIRROR:-}" ]; then
  # musl 和 glibc 低于 2.28 的系统，Node 来自另一处源。
  node=node; glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | sed -n 's/^glibc 2[.]//p')
  [ "${glibc:-0}" -ge 28 ] || node=node-musl
  printf '[mirror]\nnode = "%s"\npython = "%s"\njava = "%s"\ngo = "%s"\n' \
    "$MIRROR/$node" "$MIRROR/python" "$MIRROR/java" "$MIRROR/go" > $home/.codamend/config.toml
  chown dev $home/.codamend/config.toml
else
  login 'codamend mirror cn' >/dev/null
fi
java=java@21; [ -z "${SKIP_JAVA:-}" ] || { java=; echo "  跳过  下载 Java"; }
for spec in node node@20 python@3.11 $java go@1.24; do
  login "codamend install $spec" > /tmp/out; code=$?
  # 精简系统可能缺库，这时应当说清缺什么，照它给的命令做就能装上。
  hint=$(sed -n 's/.*重新运行刚才的命令：sudo [^ ]* \([^ ]* \)*//p' /tmp/out)
  if [ -n "$hint" ]; then
    get "$hint" >/dev/null 2>&1; ok "提示了缺少的系统库：$hint"; login "codamend install $spec" > /tmp/out; code=$?
  fi
  same "安装 $spec" 0 $code; grep -qE '已就绪|本机已有' /tmp/out || cat /tmp/out
done
with() { as "env $1 $home/.codamend/shims/$2"; }
has "最新 LTS 的 node 能运行" v2 "$(with CODAMEND_NODE=lts 'node -v')"
has "node 20 能运行" v20. "$(with CODAMEND_NODE=20 'node -v')"
has "npm 能运行" 10. "$(with CODAMEND_NODE=20 'npm -v')"
has "python 3.11 能运行，ssl 可用" "3.11." "$(with CODAMEND_PYTHON=3.11 "python3 -c 'import ssl,sys;print(sys.version)'")"
mkdir $home/p && echo 3.11 > $home/p/.python-version && chown -R dev $home/p
has "声明了 3.11 的项目里，python 也是 3.11" "Python 3.11" "$(login 'cd p && python -V')"
pip=$(login 'pip3 -V'); at=$(login 'python3 -c "import sys; print(sys.prefix)"')
case "$pip" in *"不带 pip"* | *"$at"*) ok "pip3 与 python3 是同一份" ;; *) bad "pip3 与 python3 不是同一份：$pip，$at" ;; esac
has "用它建虚拟环境" "pip " "$(with CODAMEND_PYTHON=3.11 'python3 -m venv v'; as 'v/bin/pip --version')"
[ -z "$java" ] || has "java 21 能运行" 'version "21' "$(with CODAMEND_JAVA=21 'java -version')"
has "go 1.24 能运行" go1.24 "$(with CODAMEND_GO=1.24 'go version')"
rm -rf $home/v $home/p
as "$home/.codamend/bin/codamend undo --all" >/dev/null; same "撤销" 0 $?
same "文件与之前一字不差" "$before" "$(files)"
echo; [ $fails = 0 ] && echo "$NAME：全部通过" || echo "$NAME：失败 $fails 项"
[ $fails = 0 ]
