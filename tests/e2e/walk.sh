#!/bin/bash
# 随机走一段：安装、切换、卸载、救援、撤销、合并副本、照做诊断的命令、用 nvm 换掉默认版本、改启动脚本，任意交错。
# 每一步之后都重新打开终端核对：版本只能因为用户自己选了才变，撤销后回到最初；
# 能用的虚拟环境，除非撤销，不会又变得不能用。
# 变量：SEED 随机种子，出了问题用同一个种子能重现；STEPS 走多少步。
. "$(dirname "$0")/lib.sh"
SEED=${SEED:-$((RANDOM % 1000))} STEPS=${STEPS:-24}
RANDOM=$SEED
section "随机走 $STEPS 步，种子 $SEED"

RTS="node python go java"
probe='for c in "node -v" "python3 -V" "go version" "timeout -s KILL 20 java --version"; do $c 2>/dev/null | grep -oE "[0-9]+(\.[0-9]+)+" | head -1 | grep . || echo 无; done'
seen() { "$1" "$probe" | tail -4 | paste -sd' '; }
alive() { for v in ~/work/*/.venv; do "$v/bin/python" -c 'import json' 2>/dev/null && echo "$v"; done; }
declare -A want pick
attached=
first=$(seen login) first_agent=$(seen agent) first_venvs=$(alive)
reset() { read -r "want[node]" "want[python]" "want[go]" "want[java]" <<<"$first"; pick=(); venvs=$first_venvs; }
reset
cp ~/.bashrc ~/orig.bashrc; added=()
tar cf ~/spare.tar -C ~/.nvm/versions/node . # 卸掉之后再装回来时用，省得重新下载
# 起点的 go 因为 GOROOT 失效而跑不起来，救援后就该好了。
go=$(env -i /usr/local/go/bin/go version | grep -oE '1\.[0-9]+(\.[0-9]+)?' | head -1)
echo "  起点：终端 $first，AI 代理 $first_agent；救援后 go 应为 $go"

check() {
  local now agent_want dead
  now="${want[node]} ${want[python]} ${want[go]} ${want[java]}"; agent_want=${attached:+$now}
  dead=$(comm -23 <(echo "$venvs") <(alive)); venvs=$(alive)
  same "$1" "终端 $now，AI 代理 ${agent_want:-$first_agent}" "终端 $(seen login)，AI 代理 $(seen agent)${dead:+，虚拟环境 $dead 不能用了}"
}
run() { login "$1" > /tmp/out 2>&1 || bad "执行失败：$1：$(tail -3 /tmp/out "$ERR")"; }
# 登记过的版本里随便挑一个。参数是由谁安装的，不写就不限。
any() { $CM ls --json 2>/dev/null | /usr/bin/python3 -c '
import json, random, sys
seed, owner, *runtimes = sys.argv[1:]; random.seed(int(seed))
fits = lambda i: i["runtime"] in runtimes and owner in ("", i["owner"])
print(random.choice([i["runtime"] + "@" + i["version"] for i in json.load(sys.stdin) if fits(i)] or [""]))' $RANDOM "${1:-}" $RTS; }
chosen() { # 运行时@版本：已接入的立刻生效，没接入的等救援
  if [ -n "$attached" ]; then want[${1%@*}]=${1#*@}; else pick[${1%@*}]=${1#*@}; fi
}
rescued() {
  [ -n "$attached" ] || want[go]=$go
  attached=1; for rt in "${!pick[@]}"; do want[$rt]=${pick[$rt]}; done; pick=()
}
undone() { # 撤掉了接入，才回到起点，选过的也不再算数。撤销的只是合并、或没有可撤销的，都不影响选择
  [ -z "$attached" ] || grep -q 'codamend >>>' ~/.bashrc || { attached=; reset; }
  venvs=$first_venvs # 接回来的虚拟环境也可能一起退回去了
}

wants=(node@16 node@24 python@3.9 python@3.11 go@1.21 go@1.24)
run "$CM adopt ~/jdk/jdk-17*"
mkdir -p ~/walk/{a,b} && echo 14 > ~/walk/a/.nvmrc && echo 3.10 > ~/walk/a/.python-version && echo 1.23 > ~/walk/b/.go-version
for n in $(seq "$STEPS"); do
  case $((RANDOM % 20)) in
    0 | 1 | 2) spec=${wants[RANDOM % ${#wants[@]}]}; run "$CM install $spec"; check "$n 安装 $spec" ;;
    3) dir=$([ $((RANDOM % 2)) = 0 ] && echo a || echo b); run "cd ~/walk/$dir && $CM install"; check "$n 在项目 $dir 里补齐" ;;
    4 | 5) spec=$(any); [ -n "$spec" ] || continue; run "$CM use $spec"; chosen "$spec"; check "$n 切换到 $spec$([ -n "$attached" ] || echo '（还没接入）')" ;;
    6 | 7) run "$CM rescue --apply"; rescued; check "$n 救援" ;;
    8) $CM undo --all > /tmp/out 2>&1; undone; check "$n 全部撤销" ;;
    9) $CM clean --all > /tmp/out 2>&1; check "$n 合并副本" ;;
    10) $CM undo > /tmp/out 2>&1; undone; check "$n 撤销最近一次$([ -n "$attached" ] && echo '（仍然接入）')" ;;
    11 | 12) # 是默认版本，或还有虚拟环境在用时会拒绝
      spec=$(any codamend); [ -n "$spec" ] || continue
      login "$CM uninstall $spec" > /tmp/out; check "$n 卸载 $spec：$(grep -hm1 '已卸载\|失败：' /tmp/out "$ERR" | cut -c1-60)" ;;
    13)
      $CM doctor --json 2>/dev/null | /usr/bin/python3 -c '
import json, sys
print(*[f["fix"]["how"] for f in json.load(sys.stdin)["findings"] if f["fix"]["kind"] == "command" and "sudo" not in f["fix"]["how"]], sep="\n")' > /tmp/commands
      while read -r c; do [ -z "$c" ] || run "$c"; done < /tmp/commands
      check "$n 照做诊断的 $(grep -c . /tmp/commands) 条命令" ;;
    14 | 15)
      mapfile -t have < <(ls ~/.nvm/versions/node)
      if [ ${#have[@]} = 1 ]; then
        tar xf ~/spare.tar -C ~/.nvm/versions/node --skip-old-files; check "$n 用 nvm 装回另一个版本"
      else # 默认的那份没了，应当跟着 nvm 的新默认走；不是默认的，什么都不变
        gone=${have[RANDOM % 2]}; for v in "${have[@]}"; do [ "$v" = "$gone" ] || keep=$v; done
        run "nvm use $keep; nvm alias default $keep; nvm uninstall $gone"; gone=${gone#v} keep=${keep#v}
        [ "${want[node]}" != "$gone" ] || want[node]=$keep
        [ "${pick[node]:-}" != "$gone" ] || unset 'pick[node]'
        check "$n nvm 的默认改成 $keep，卸掉 $gone"
      fi ;;
    16) run "$CM scan"; check "$n 重新盘点" ;;
    17) # 说没人用的，随便挑一个照着卸掉，应当谁都不受影响
      login "$CM clean" | sed -n '/没有发现谁在用/,/^$/p' | awk -F'  +' '$5 ~ / uninstall / { print $5 }' | shuf -n1 --random-source=<(yes $RANDOM) > /tmp/idle
      c=$(sed "s#^codamend#$CM#" /tmp/idle); [ -z "$c" ] || login "yes | $c" > /tmp/out || bad "执行失败：$c：$(tail -2 "$ERR")"
      check "$n 照做清理的建议：${c:-没有可卸的}" ;;
    18 | 19) # 用户或安装程序往启动脚本里加一行，有好的，也有指向不存在的文件的
      line="export WALK_$n=1"; [ $((RANDOM % 2)) = 0 ] || line=". ~/.gone/env-$n"
      echo "$line" >> ~/.bashrc; added+=("$line"); check "$n 启动脚本里多了一行 $line" ;;
  esac
done
$CM undo --all > /tmp/out 2>&1; no "全部撤销没有遇到冲突" 手动处理 "$(cat /tmp/out)"; undone; check "最后全部撤销，回到起点"
same "启动脚本里只多出后来加的 ${#added[@]} 行" "" "$(diff <(cat ~/orig.bashrc; [ ${#added[@]} = 0 ] || printf '%s\n' "${added[@]}") ~/.bashrc)"
finish
