#!/bin/bash
# 在各个时刻被打断：关掉终端、断电。不管停在哪一步，命令都还在，也都能回到原样。
. "$(dirname "$0")/lib.sh"
names() { for s in login agent; do commands "$s" | sed "s/ .*//; s/^/$s /"; done | sort; }
orig=$(state); had=$(names)
took() { local s; s=$(date +%s%N); "$@" >/dev/null 2>&1; echo $((($(date +%s%N) - s) / 1000000)); }
R=$(took $CM rescue --apply); U=$(took $CM undo --all); same "先完整走一遍，撤销后一字不差" "" "$(diff <(echo "$orig") <(state))"
at() { # 信号 毫秒 命令...
  local sig=$1 ms=$2 pid; shift 2; setsid "$@" > ~/out 2>&1 & pid=$!; sleep "$(printf '%d.%03d' $((ms / 1000)) $((ms % 1000)))"; kill "-$sig" $pid 2>/dev/null; wait $pid 2>/dev/null
}
lost() { comm -23 <(echo "$had") <(names) | grep -vE ' (nvm|fnm|pyenv)$'; }
litter() { find ~ -maxdepth 4 -name '.*.codamend-*' -not -path '*/.codamend/*' 2>/dev/null; }
back() { [ -z "$(litter)" ] || bad "$1，还留下了半成品：$(litter | xargs)"; [ "$(state)" = "$orig" ] || { bad "$1：$(diff <(echo "$orig") <(state) | head -5)"; $CM undo --all >/dev/null 2>&1; }; }
N=${N:-16}

section "关掉终端，$N 个时刻"
hit=0
for i in $(seq "$N"); do
  at HUP $((R * i / N)) $CM rescue --apply; code=$?; ! grep -q 改动已全部还原 ~/out || hit=$((hit + 1))
  [ $code != 0 ] || $CM undo --all >/dev/null; back "第 $i 个时刻之后没有自己退干净"
done
[ "$hit" -gt 0 ] && ok "改到一半时被打断 $hit 次，都自己退回去了" || bad "一次都没有赶上改到一半的时候，测不出来"
no "没有留下做了一半的记录" INTERRUPTED "$($CM doctor --json 2>/dev/null)"

section "断电，$N 个时刻"
hit=0
for i in $(seq "$N"); do
  at KILL $((R * i / N)) $CM rescue --apply; gone=$(lost); [ -z "$gone" ] || bad "第 $i 个时刻，命令少了：$(head -5 <<<"$gone" | xargs)"
  how=$($CM doctor --json 2>/dev/null | grep -A9 INTERRUPTED | grep -o '"how": "[^"]*"' | cut -d'"' -f4)
  if [ -n "$how" ]; then
    hit=$((hit + 1)); $CM rescue > ~/out 2>&1 && bad "第 $i 个时刻，没有做完就让接着救援"
    agent "$how" >/dev/null || bad "第 $i 个时刻，照诊断给出的命令做不成：$(cat "$ERR")"
  elif [ "$(state)" != "$orig" ]; then
    $CM history | grep -q 生效中 || bad "第 $i 个时刻，改了东西却没有说"; $CM undo --all >/dev/null
  fi
  back "第 $i 个时刻之后没能还原"
done
[ "$hit" -gt 0 ] && ok "改到一半时断电 $hit 次，都能照诊断还原" || bad "一次都没有赶上改到一半的时候，测不出来"

section "撤销到一半断电"
for i in $(seq $((N / 2))); do
  $CM rescue --apply >/dev/null 2>&1; at KILL $((U * i * 2 / N)) $CM undo --all; gone=$(lost); [ -z "$gone" ] || bad "第 $i 个时刻，命令少了：$(head -5 <<<"$gone" | xargs)"
  $CM undo --all >/dev/null 2>&1; back "第 $i 个时刻之后没能接着撤销"
done
ok "接着撤销，都回到原样"

section "只能原地覆盖的文件（单独挂载进容器的），写到一半断电"
half() { $CM doctor --json 2>/dev/null | grep -A9 INTERRUPTED | grep -o '"how": "[^"]*"' | cut -d'"' -f4; }
for part in 0 700; do
  $CM rescue --apply >/dev/null 2>&1; sed -i 's/"status": "done"/"status": "applying"/' "$(ls -t ~/.codamend/journal/*.json | head -1)"; truncate -s $part ~/.bashrc
  agent "$(half)" >/dev/null; same "只剩 $part 字节，照诊断做完一字不差" "" "$(diff <(echo "$orig") <(state))"
done
section "安装、卸载到一半断电"
$CM rescue --apply >/dev/null 2>&1; I=~/.codamend/installs
partial() { find $I -mindepth 1 -maxdepth 3 -name '.partial*' 2>/dev/null | xargs; }
works() { login 'codamend exec --with node@12 -- npm -v >/dev/null && codamend exec --with node@12 -- node -v' | cut -d. -f1; }
# 解压出 bin/node 的那一刻：它自己已经能运行，其余的还没有。
setsid $CM install node@12 >/dev/null 2>&1 & pid=$!
until compgen -G "$I/.partial/*/out/*/bin/node" >/dev/null || compgen -G "$I/node/.partial*/out/*/bin/node" >/dev/null || ! kill -0 $pid 2>/dev/null; do :; done
kill -KILL $pid 2>/dev/null; wait $pid 2>/dev/null; has "赶在了装到一半的时候" partial "$(partial)"
$CM scan >/dev/null 2>&1; no "没有把半成品当成安装" partial "$($CM ls --json)"; same "半成品清掉了" "" "$(partial)"
$CM install node@12 >/dev/null 2>&1; same "再装一次就好" v12 "$(works)"
root=$(ls -d $I/node/12*); n=$(find "$root" | wc -l); setsid $CM uninstall node@12 > ~/out 2>&1 & pid=$!
while kill -0 $pid 2>/dev/null && [ "$(find "$root" 2>/dev/null | wc -l)" -ge "$n" ]; do :; done
kill -KILL $pid 2>/dev/null; wait $pid 2>/dev/null; no "赶在了卸到一半的时候" 已卸载 "$(cat ~/out)"
$CM install node@12 >/dev/null 2>&1; same "卸到一半再装回来，是完整的" "v12 $n" "$(works) $(find "$root" | wc -l)"; same "删到一半的也清掉了" "" "$(partial)"
$CM uninstall node@12 >/dev/null 2>&1

find /tmp /dev/shm -maxdepth 1 -name 'codamend-*' -exec touch -d '2 hours ago' {} + 2>/dev/null
$CM rescue --apply > ~/out 2>&1; same "被强制结束时留下的临时目录都清掉了" "" "$(find /tmp /dev/shm -maxdepth 1 -name 'codamend-*' 2>/dev/null | xargs)"; same "折腾完还能正常救援" "0 v22" "$? $(agent 'node -v' | cut -d. -f1)"
finish
