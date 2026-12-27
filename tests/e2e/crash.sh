#!/bin/bash
# 穷举断点：在每一次改文件的系统调用之前，各强制结束一次。不管停在哪里：命令一条不少；
# 要么还没有变，要么已经做完，要么诊断给出还原的命令，照做就能还原；再运行一次都能做完。
# killed 是按时间随便打断，这里一个不漏，但每个断点要十来秒，所以点名才跑。
# 变量：MODES 测哪几种情形；PART、PARTS 分几份同时跑，例如 DOCKER_ARGS="-e MODES=fresh -e PART=0 -e PARTS=4"。
. "$(dirname "$0")/lib.sh"
command -v strace >/dev/null || { sudo apt-get update -qq; sudo apt-get install -y -qq strace; } >/dev/null 2>&1
PART=${PART:-0} PARTS=${PARTS:-1} T=~/work/twin
calls=rename,renameat,renameat2,symlink,symlinkat,link,linkat,unlink,unlinkat,mkdir,mkdirat,rmdir,truncate,ftruncate,chmod,fchmod,fchmodat
cm() { $CM "$@" >/dev/null 2>&1 </dev/null; }
names() { for s in login agent; do commands "$s" | sed "s/ .*//; s/^/$s /"; done | sort; }
look() {
  state; ls ~/.codamend/installs/* 2>/dev/null; readlink $T; find $T/ 2>/dev/null | wc -l; head ~/.claude/CLAUDE.md ~/.codex/AGENTS.md 2>/dev/null
  for s in login agent; do $s 'node -v; python3 -V; go version; java --version' | xargs > /tmp/$s & done; wait; cat /tmp/login /tmp/agent
}
joined() { grep -q 'codamend >>>' ~/.bashrc || cm rescue --apply; }
# 每种情形：要打断的命令、怎样回到它之前、照诊断还原之后应该是 before 还是 after。
twin() { rm -rf $T; cp -a ~/.nvm/versions/node/v18.20.8 $T; }
# 还没有接入时，垫片目录里的变化谁也看不到。
unseen="/[.]codamend/(shims|extras|current|bin|env)"
mode() {
  heal=before quiet="(/tmp|/dev/shm)/[.]?codamend-|/installs/[.]partial/"; back() { :; }
  case $1 in
    rescue) cmd="rescue --apply" quiet="$quiet|$unseen"; back() { cm undo --all; } ;;
    fresh) cmd="rescue --apply" quiet="$quiet|$unseen"; back() { cm undo --all; rm -rf ~/.codamend; } ;;
    undo) cmd="undo --all" heal=after; back() { joined; } ;;
    again) cmd="rescue --apply --default node@18"; back() { joined; cm use node@22; } ;;
    use) cmd="use node@18"; back() { joined; cm use node@22; } ;;
    install) cmd="install node@12"; back() { joined; cm uninstall node@12; } ;;
    uninstall) cmd="uninstall node@12"; back() { joined; cm install node@12; } ;;
    clean) cmd="clean $T"; back() { joined; [ ! -L $T ] || cm undo; [ -d $T ] || twin; } ;;
    purge) cmd="clean --purge --yes"; back() { joined; twin; cm clean $T; } ;;
    tell) cmd="agents --write" quiet="$quiet|$unseen"; back() { cm agents --remove; }
      mkdir ~/.claude ~/.codex && made=(~/.claude ~/.codex); echo '# 我的规则' > ~/.claude/CLAUDE.md; touch ~/.codex/config.toml ;;
  esac
}
made=()
trace() { strace -y -qq -e signal=none -e trace=$calls "$@" >/dev/null 2>&1 </dev/null; }
broken() { bad "$1（第 $i 个断点，$call 第 $k 次）：$2：$(tail -2 /tmp/one | head -1 | cut -c1-160)"; }
start=$(look)
for m in ${MODES:-rescue undo again use install uninstall clean purge tell}; do
  section "打断 $m"
  # 先走一遍：第一次会多建一些目录，断点的次序和后面几轮对不上。
  # shellcheck disable=SC2086
  mode "$m"; back; cm $cmd; back; before=$(look) had=$(names)
  # shellcheck disable=SC2086
  trace -o /tmp/all $CM $cmd || { bad "$m：不打断也做不成"; continue; }
  # 撤销会收走救援新增的命令，前后都有的才不能少。
  after=$(look) had=$(comm -12 <(echo "$had") <(names))
  # strace 按系统调用的种类分别计数。临时目录、半成品里的连续操作不影响用户，一段里只打断头尾两处。
  awk -F'(' -v quiet="$quiet" '/^\+\+\+/ { next } { k = ++n[$1]; t = $0 ~ quiet
    if (t && was) { last = $1 " " k; next } if (last) print last; last = ""; print $1, k; was = t } END { if (last) print last }' /tmp/all > /tmp/points
  i=0 ran=0 same=0 done=0 mid=0
  while read -r call k <&3; do
    i=$((i + 1)); [ $((i % PARTS)) = "$PART" ] || continue
    back; [ "$(look)" = "$before" ] || { broken "$m" "没能回到起点：$(diff <(echo "$before") <(look) | head -4)"; before=$(look); }
    # shellcheck disable=SC2086
    trace -e "inject=$call:signal=SIGKILL:when=$k" -o /tmp/one $CM $cmd; code=$?; ran=$((ran + 1))
    [ $code = 137 ] || { broken "$m" "没有打断，退出码 $code"; continue; }
    gone=$(comm -23 <(echo "$had") <(names) | grep -vE ' (nvm|fnm|pyenv)$'); [ -z "$gone" ] || broken "$m" "命令少了 $(head -5 <<<"$gone" | xargs)"
    how=$($CM doctor --json 2>/dev/null </dev/null | grep -A9 INTERRUPTED | grep -o '"how": "[^"]*"' | cut -d'"' -f4)
    if [ -n "$how" ]; then
      mid=$((mid + 1)); agent "$how" >/dev/null || broken "$m" "照诊断做不成：$(cat "$ERR")"
      now=$(look); [ "$now" = "${!heal}" ] || broken "$m" "照诊断做完不对：$(diff <(echo "${!heal}") <(echo "$now") | head -4)"
    else
      now=$(look)
      if [ "$now" = "$before" ]; then same=$((same + 1)); elif [ "$now" = "$after" ]; then done=$((done + 1)); else broken "$m" "停在半路却没有诊断：$(diff <(echo "$before") <(echo "$now") | head -4)"; fi
    fi
    litter=$(find ~ -name '.*.codamend-*' -not -path '*/.codamend/*' 2>/dev/null | xargs); [ -z "$litter" ] || broken "$m" "留下了半成品 $litter"
    [ "$now" != "$after" ] || [ "$m" = install ] || [ "$m" = use ] || continue
    # shellcheck disable=SC2086
    $CM $cmd > ~/out 2>&1 </dev/null || broken "$m" "再运行一次做不完：$(tail -2 ~/out)"
    [ "$(look)" = "$after" ] || broken "$m" "再运行一次，结果不对：$(diff <(echo "$after") <(look) | head -4)"
  done 3< /tmp/points
  [ $ran -gt 0 ] && ok "$m：$(wc -l < /tmp/points) 个断点里打断了 $ran 个：还没变 $same，半路 $mid，已做完 $done" || bad "$m：一个断点都没有"
done
# 撤销不删装好的版本，先卸掉。
cm uninstall node@12; cm undo --all; rm -rf $T "${made[@]}"; same "最后全部撤销，回到起点" "" "$(diff <(echo "$start" | grep -v installs) <(look | grep -v installs) | grep -v '^[0-9,acd]*$' | head -5)"
finish
