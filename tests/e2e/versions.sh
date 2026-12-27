#!/bin/sh
# 逐个版本装一遍，再真的用一遍：能识别、能跟着项目声明走、自带工具都能用。
# 在任意 glibc 或 musl 系统里以 root 启动，自己建普通用户。变量 MIRROR 见 distro.sh。
# 四种运行时互不依赖，用 NODES、PYTHONS、JAVAS、GOS 指定版本，设为空就跳过，可以分开同时跑。
set -u
# 见 lib.sh。
[ ! -e "$(dirname "$0")/../../Cargo.toml" ] || { echo "它会改动整台机器，不要直接运行。用 tests/e2e/run.sh，在容器里跑" >&2; exit 1; }
CM=/codamend
fails=0
ok() { echo "  ok    $1"; }
bad() { echo "  FAIL  $1"; fails=$((fails + 1)); }
has() { case "$3" in *"$2"*) ok "$1" ;; *) bad "$1：没有找到 [$2]，输出是：$(echo "$3" | head -c 500)" ;; esac; }
if command -v apk >/dev/null; then
  apk add -q --no-cache ca-certificates; adduser -D dev; node=node-musl oldest=3.9
else
  apt-get update -qq >/dev/null 2>&1; apt-get install -yqq ca-certificates >/dev/null 2>&1; useradd -m dev; node=node oldest=3.8
fi
home=/home/dev; cd $home || exit 1
as() { su dev -s /bin/sh -c "cd ~ && export HOME=/home/dev USER=dev PATH=/home/dev/.codamend/shims:/usr/local/bin:/usr/bin:/bin && $1" 2>&1 </dev/null; }
if [ -n "${MIRROR:-}" ]; then
  mkdir -p .codamend; printf '[mirror]\nnode = "%s"\npython = "%s"\njava = "%s"\ngo = "%s"\n' \
    "$MIRROR/$node" "$MIRROR/python" "$MIRROR/java" "$MIRROR/go" > .codamend/config.toml; chown -R dev .codamend
fi
# 缺系统库时，照它提示的命令去装。
follow() {
  hint=$(echo "$1" | sed -n 's/.*重新运行刚才的命令：sudo //p'); [ -n "$hint" ] || return 1
  case "$hint" in apk*) $hint ;; *) $hint -y ;; esac >/dev/null 2>&1 && ok "照提示补上了系统库：$hint"
}
# 装上，再建一个用标准文件声明了这个版本的项目。
project() { # 运行时 版本 声明文件
  out=$(as "$CM install $1@$2"); follow "$out" && out=$(as "$CM install $1@$2")
  case "$out" in *已就绪*) ;; *) bad "安装 $1 $2：$out"; return 1 ;; esac
  as "mkdir -p p/$1-$2 && echo $2 > p/$1-$2/$3"
}

for v in ${NODES-12 14 16 18 20 22 24 25 26}; do
  project node $v .nvmrc || continue
  as "echo 'const t=require(\"tls\"),c=require(\"crypto\");console.log(process.version,typeof t.connect,c.createHash(\"sha256\").update(\"x\").digest(\"hex\").slice(0,6))' > p/node-$v/a.js"
  has "node $v 按 .nvmrc 运行" "v$v." "$(as "cd p/node-$v && node a.js")"
  has "node $v 的 npm 可用，脚本里还是同一个 node" "v$v." \
    "$(as "cd p/node-$v && echo '{\"scripts\":{\"t\":\"node -v\"}}' > package.json && npm run --silent t")"
done
for v in ${PYTHONS-3.8 3.9 3.10 3.11 3.12 3.13 3.14 3.15}; do
  if [ $v = 3.8 ] && [ $oldest = 3.9 ]; then
    has "musl 上没有能用的 3.8，说清有哪些可装" "可以下载的有：3." "$(as "$CM install python@3.8")"; continue
  fi
  project python $v .python-version || continue
  has "python $v 按 .python-version 运行，标准库完整" "$v. ok" \
    "$(as "cd p/python-$v && python3 -c 'import ssl,sqlite3,zlib,ctypes,lzma,bz2,sys;print(sys.version.split()[0]+\" ok\")'" | sed -E 's/([0-9]+\.[0-9]+)\.[^ ]*/\1./')"
  has "python $v 能建虚拟环境" "python $v" "$(as "cd p/python-$v && python3 -m venv .venv && .venv/bin/pip --version")"
done
for v in ${JAVAS-8 11 17 21 25 26}; do
  project java $v .java-version || continue
  as "echo 'public class A{public static void main(String[] a){System.out.println(\"java \"+System.getProperty(\"java.specification.version\"));}}' > p/java-$v/A.java"
  has "java $v 能编译并运行" "java $([ $v = 8 ] && echo 1.8 || echo $v)" "$(as "cd p/java-$v && javac A.java && java A")"
done
for v in ${GOS-1.19 1.20 1.21 1.22 1.23 1.24 1.25 1.26 1.27}; do
  if [ ${v#1.} -lt 21 ] && [ $oldest = 3.9 ]; then
    has "musl 上启动不了的 go $v，说清原因" "要 Go 1.21 及以后" "$(as "$CM install go@$v")"; continue
  fi
  project go $v .go-version || continue
  has "go $v 按 .go-version 运行，GOROOT 正确" "go$v ok" \
    "$(as "cd p/go-$v && r=\$(go env GOROOT) && [ -x \$r/bin/go ] && go version | cut -d' ' -f3 | cut -d. -f1,2 | sed 's/\$/ ok/'")"
done
if [ -d .codamend/installs/go ]; then
  echo 'package main; func main() { println("built") }' > p/main.go; chown dev p/main.go
  has "用最新的 go 编译并运行" built "$(as "cd p && go run main.go")"
fi

# 系统里原来就有的不算。
[ "$(as "$CM ls --json" | grep -c '"exe": ".*/\.codamend/installs/')" = "$(ls -d .codamend/installs/*/*/ | wc -l)" ] && ok "登记的数量与装的一致" ||
  bad "登记的数量与装的不一致：$(as "$CM ls")"
echo; echo "$(. /etc/os-release; echo "$ID")：$([ $fails = 0 ] && echo 各版本全部通过 || echo "失败 $fails 项")"
[ $fails = 0 ]
