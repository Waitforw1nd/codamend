#!/bin/bash
# 从首个版本升级：下载新版，再运行一次 rescue --apply，新程序会换掉旧的。
. "$(dirname "$0")/lib.sh"
OLD=/tmp/codamend-0.1.0
curl -fsSL --retry 3 -o $OLD https://github.com/Waitforw1nd/codamend/releases/download/v0.1.0/codamend-linux-x64
echo "4257acc41ea22e07aa27b115fa1a937b5b032154013f4685b6cf3095af0ea7ff  $OLD" | sha256sum -c --quiet || { bad "旧版没有下载完整"; finish; }
chmod +x $OLD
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
finish
