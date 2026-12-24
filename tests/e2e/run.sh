#!/bin/sh
# 在真实的乱环境里验收，每一组用各自的容器，互不影响。
#
# 用法：tests/e2e/run.sh [名字...]     不写就全部跑。带冒号的是镜像名，在那个发行版里走一遍基本流程。
# 变量：BIN   要测的可执行文件，默认是 dist/ 里的发布版
#       JOBS  同时跑几个容器，默认 3
#       CPUS  每个容器用几个核，默认 2
set -eu
cd "$(dirname "$0")/../.."
[ $# -gt 0 ] || set -- rescue retire commands disasters shells managers \
  alpine:3.22 fedora:43 ubuntu:24.04 archlinux:latest opensuse/tumbleweed:latest
bin=$(realpath "${BIN:-dist/codamend-linux-x64}")
logs=$(mktemp -d)
export bin logs CPUS="${CPUS:-2}"
case " $* " in *" rescue "* | *" retire "* | *" commands "* | *" disasters "* | *" shells "* | *" managers "*)
  docker build -q -t codamend-mess tests/e2e >/dev/null ;;
esac
code=0
printf '%s\n' "$@" | xargs -P "${JOBS:-3}" -I{} sh -c '
  case "$1" in *:*) image=$1 script=distro ;; *) image=codamend-mess script=$1 ;; esac
  docker run --rm --init --cpus "$CPUS" --memory 1500m --tmpfs /small:exec,mode=1777,size=128m \
    -v "$bin:/codamend:ro" -v "$PWD/tests/e2e:/e2e:ro" \
    "$image" "/e2e/$script.sh" > "$logs/$(echo "$1" | tr / -)" 2>&1' _ {} || code=1
for name in "$@"; do cat "$logs/$(echo "$name" | tr / -)"; done
rm -r "$logs"
exit $code
