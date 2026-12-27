#!/bin/bash
# 从首个版本升级：下载新版，再运行一次 rescue --apply，新程序会换掉旧的。只运行 open 也行，环境不受影响。
. "$(dirname "$0")/lib.sh"
OLD=/tmp/codamend-0.1.0
old() { # 版本 校验和
  curl -fsSL --retry 3 -o /tmp/codamend-$1 https://github.com/Waitforw1nd/codamend/releases/download/v$1/codamend-linux-x64
  echo "$2  /tmp/codamend-$1" | sha256sum -c --quiet || { bad "旧版 $1 没有下载完整"; finish; }
  chmod +x /tmp/codamend-$1
}
old 0.1.0 4257acc41ea22e07aa27b115fa1a937b5b032154013f4685b6cf3095af0ea7ff
old 0.1.1 87389ee3c151560c0d858efbb01d1d415fd77c85375ff2f6dbc6c1efff7592b4
new=$($CM --version)
# 自己的命令换了目录不算变。
places() { commands "$1" | sed 's#/shims/bin/#/shims/#'; }
versions() { "$1" 'node -v; npm -v; python3 -V; pip -V; java -version 2>&1 | head -1; go version; codamend which node | head -1'; }

section 旧版接管
before=$(state)
$OLD rescue --apply > /tmp/old 2>&1; same "旧版救援" 0 $? || cat /tmp/old
login 'codamend use node@20' >/dev/null; login 'cd ~/work/legacy && node -v' >/dev/null
for s in login agent term; do versions $s > /tmp/$s.versions; places $s > /tmp/$s.commands; done
same "正在用旧版" "codamend 0.1.0" "$(login 'codamend --version')"
# 升级时还开着的开发服务器。
fresh bash -lc 'exec node -e "setInterval(() => {}, 1000)"' >/dev/null 2>&1 & server=$!
fresh bash -lc 'exec java -version' >/dev/null 2>&1; sleep 1

section 升级
# 用户在已经接入的终端里运行刚下载的文件，这时 PATH 里的 codamend 还是旧版。
cp "$CM" ~/codamend-linux-x64; how=$(login 'cd ~ && ./codamend-linux-x64 rescue' | grep -o '执行：.*--apply')
same "方案里给的是新程序的路径" '执行：~/codamend-linux-x64 rescue --apply' "$how"
login 'codamend scan' >/dev/null # 旧版扫描之后会把 JAVA_HOME 的目录当成一份 JDK
login "${how#执行：}" > /tmp/new; code=$?; same "照抄它，新版救援" 0 $code; [ $code = 0 ] || cat /tmp/new "$ERR"
for s in login agent term; do
  same "$s 换成了新版" "$new" "$($s 'codamend --version')"
  same "$s 的版本都不变" "" "$(diff /tmp/$s.versions <(versions $s))"
  same "$s 的命令都还在原处" "" "$(diff /tmp/$s.commands <(places $s))"
done
same "JAVA_HOME 里的也是新版" 1 "$(sha256sum "$CM" ~/.codamend/bin/codamend ~/.codamend/current/java/bin/java | cut -d' ' -f1 | sort -u | wc -l)"
kill -0 $server && ok "正在运行的程序不受影响" || bad "正在运行的程序被中断了"; kill $server
same "改过的默认版本保留着" v20 "$(login 'node -v' | cut -d. -f1)"
no "JAVA_HOME 的目录不再当成一份 JDK" current/java "$(login 'codamend ls')"
login "codamend adopt ~/jdk/jdk-17* && codamend use java@17" >/dev/null; has "切到 JDK 17" 'version "17' "$(login 'timeout -s KILL 20 java -version 2>&1')"
login "codamend use java@21" >/dev/null; has "再切回 21" 'version "21' "$(login 'timeout -s KILL 20 java -version 2>&1')"
$CM rescue --apply > /tmp/again 2>&1; same "再运行一次" 0 $?
same "版本仍然不变" "" "$(diff /tmp/login.versions <(versions login))"

section 用新版撤销旧版的改动
$CM undo --all > /tmp/undo 2>&1; same "退出码" 0 $?
same "文件与最初一字不差" "" "$(diff <(echo "$before") <(state))"

section 旧版写给 AI 的几条规则
mkdir -p ~/.claude; rules=~/.claude/CLAUDE.md
for v in 0.1.0 0.1.1; do
  echo '# 我的规则' > $rules; /tmp/codamend-$v agents --write $rules >/dev/null 2>&1; same "$v 写过规则" 1 "$(grep -c 统一管理 $rules)"
  $CM scan >/dev/null 2>&1; same "看一眼，就换成了本机的清单" "0 1" "$(grep -c 统一管理 $rules) $(grep -c '^## 这台机器的开发环境' $rules)"
  $CM agents --remove >/dev/null 2>&1; same "拿掉之后和原来一样" '# 我的规则' "$(cat $rules)"
  printf '# 末尾没有换行' > $rules; cp $rules /tmp/was; /tmp/codamend-$v agents --write $rules >/dev/null 2>&1; $CM scan >/dev/null 2>&1; same "又换成了清单" 1 "$(grep -c '^## 这台机器的开发环境' $rules)"
  $CM undo >/dev/null 2>&1; cmp -s /tmp/was $rules && ok "撤销旧版那次写入，一字不差" || bad "撤销之后和原来不一样：$(od -c $rules | tail -3)"; echo '# 我的规则' > $rules
  /tmp/codamend-$v agents --write $rules >/dev/null 2>&1; sed -i 's/^- 固定项目版本/- 绝不要动生产库\n&/' $rules; cp $rules /tmp/was
  $CM scan > /tmp/out 2>&1; same "有人在里面加过话的，不动它" "" "$(diff /tmp/was $rules)"; has "说明原因" "被改过" "$(cat /tmp/out)"
done; rm $rules; $CM undo --all >/dev/null 2>&1

section 旧版登记过仓库里带着的
# 0.1 只看路径像不像，会把它当成 nvm 装的。
V=~/work/vendored/.nvm/versions/node; mkdir -p $V ~/work/vendored/.git; cp -r ~/.nvm/versions/node/v18* $V/; echo 'echo 加载了仓库里的脚本' > ~/work/vendored/.nvm/nvm.sh
/tmp/codamend-0.1.1 scan >/dev/null 2>&1; /tmp/codamend-0.1.1 rescue --apply >/dev/null 2>&1; has "旧版确实登记了" work/vendored "$(login 'codamend ls')"; versions login > /tmp/login.versions
has "新版说明有问题" REGISTERED_IN_PROJECT "$($CM doctor --json 2>/dev/null)"; has "方案里写明不再登记" work/vendored "$($CM rescue 2>/dev/null | sed -n '/不再登记/,/^$/p')"
$CM rescue --apply > /tmp/out 2>&1; same "新版接手" 0 $? || cat /tmp/out; no "不再用它" work/vendored "$(login 'codamend ls') $($CM have node 2>/dev/null)"; no "问题没有了" REGISTERED_IN_PROJECT "$($CM doctor --json 2>/dev/null)"
same "版本都不变" "" "$(diff /tmp/login.versions <(versions login))"; no "不叫人去加载仓库里的脚本" "vendored/.nvm/nvm.sh" "$($CM clean 2>/dev/null)"
$CM undo --all >/dev/null 2>&1; same "照样能撤销" "" "$(diff <(echo "$before") <(state))"; rm -r ~/work/vendored

section 只用新版打开网页
$OLD rescue --apply >/dev/null 2>&1; same "旧版再接管一次" 0 $?
for s in login agent term; do versions $s > /tmp/$s.versions; places $s > /tmp/$s.commands; done
CM=~/codamend-linux-x64 serve; page raw quit >/dev/null; same "看完就关掉" yes "$(gone $SERVER 10)"
for s in login agent term; do
  same "$s 换成了新版" "$new" "$($s 'codamend --version')"
  same "$s 的版本都不变" "" "$(diff /tmp/$s.versions <(versions $s))"
  same "$s 的命令都还在原处" "" "$(diff /tmp/$s.commands <(places $s))"
done
$CM undo --all >/dev/null 2>&1; same "照样能撤销" "" "$(diff <(echo "$before") <(state))"
finish
