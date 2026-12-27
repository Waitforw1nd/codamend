#!/bin/sh
# 在真实的乱环境里验收，每一组用各自的容器，互不影响。
#
# 用法：tests/e2e/run.sh [名字...]     不写就跑默认的几组。带冒号的是镜像名，在那个发行版里走一遍基本流程。
#       另有四组要点名才跑：brew（真实的 Homebrew），versions@镜像名（逐个版本安装并使用），
#       walk（把各种操作随机交错，每次的顺序都不同；用 DOCKER_ARGS="-e SEED=3" 重现某一次），
#       crash（在每一次改文件之前各强制结束一次，全部跑完要两三个小时，可以分几份同时跑）。
# 变量：BIN   要测的可执行文件，默认是 dist/ 里的发布版
#       JOBS  同时跑几个容器，默认 3
#       CPUS  每个容器用几个核，默认 2
#       DOCKER_ARGS  原样传给 docker run 的参数，例如 "--network x -e MIRROR=http://cache"
set -eu
DOCKER_ARGS=${DOCKER_ARGS:-}
cd "$(dirname "$0")/../.."
[ $# -gt 0 ] || set -- rescue overview needs retire commands advice inuse later habits sessions remote container killed uninstall disasters shells managers switchers upgrade \
  alpine:3.22 fedora:43 ubuntu:24.04 archlinux:latest opensuse/tumbleweed:latest
bin=$(realpath "${BIN:-dist/codamend-linux-x64}")
# 一组最多写 5 GB。写满磁盘会连累整台机器，留足了再跑。
room=$(df -Pk "$(docker info -f '{{.DockerRootDir}}')" 2>/dev/null | awk 'NR == 2 { print int($4 / 1048576) }')
need=$((${JOBS:-3} * 5 + 5))
[ "${room:-$need}" -ge "$need" ] || { echo "磁盘只剩 $room GB，同时跑 ${JOBS:-3} 组要留出 $need GB。用 JOBS=1 少跑几组，或者先腾点地方" >&2; exit 1; }
logs=$(mktemp -d)
export bin logs CPUS="${CPUS:-2}" DOCKER_ARGS
for name in "$@"; do
  case "$name" in
    *:*) ;;
    brew) docker build -q -t codamend-brew -f tests/e2e/brew.Dockerfile tests/e2e >/dev/null ;;
    *) docker build -q -t codamend-mess tests/e2e >/dev/null ;;
  esac
done
code=0
printf '%s\n' "$@" | xargs -P "${JOBS:-3}" -I{} sh -c '
  case "$1" in
    versions@*) image=${1#*@} script=versions ;;
    brew) image=codamend-brew script=brew ;;
    *:*) image=$1 script=distro ;;
    *) image=codamend-mess script=$1 ;;
  esac
  # 老版本的 rpm 会逐个关闭文件描述符，容器默认的上限有十亿个，不改小要空转很久。
  docker run --rm --init ${DOCKER_ARGS:-} --cpus "$CPUS" --memory 1500m --ulimit nofile=65536:65536 --tmpfs /small:exec,mode=1777,size=128m \
    -v "$bin:/codamend:ro" -v "$PWD/tests/e2e:/e2e:ro" \
    "$image" "/e2e/$script.sh" > "$logs/$(echo "$1" | tr / -)" 2>&1' _ {} || code=1
for name in "$@"; do cat "$logs/$(echo "$name" | tr / -)"; done
rm -r "$logs"
exit $code
