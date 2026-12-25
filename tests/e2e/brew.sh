#!/bin/bash
# Linux 上的 Homebrew。在 brew.Dockerfile 建出的镜像里运行，装的都是真实的包。
#
# brew upgrade 会删掉旧版本所在的目录，记住的路径随之失效，这是它和其他管理器最大的不同。
. "$(dirname "$0")/lib.sh"
P=/home/linuxbrew/.linuxbrew
# 官方安装脚本给出的接入方式。
echo "eval \"\$($P/bin/brew shellenv)\"" >> ~/.bashrc

section 接管前
versions() { "$1" 'node -v; python3 -V; java -version 2>&1 | head -1; go version'; }
was=$(versions login); echo "$was" | sed 's/^/  /'
same "四种运行时都能用" 4 "$(grep -cE '^(v22[.]|Python 3[.]|openjdk version|go version)' <<<"$was")"

section 接管
$CM rescue --apply > /tmp/apply 2>&1; same "救援" 0 $?; grep -q 救援完成 /tmp/apply || cat /tmp/apply
for s in login agent term; do same "$s 的版本都不变" "$was" "$(versions $s)"; done
has "认得出是谁装的" Homebrew "$($CM ls)"
has "npm 能用" . "$(login 'npm -v')"
has "brew 自己不受影响" node@22 "$(login 'brew list')"

section "升级后旧目录被删"
old=$(basename "$(readlink -f $P/opt/node@22)")
# 与 brew upgrade 的结果一样：新目录、改指链接、删掉旧目录。
mv "$P/Cellar/node@22/$old" "$P/Cellar/node@22/22.99.0"
for l in $(find $P/bin $P/opt $P/lib $P/include $P/share -maxdepth 2 -type l -lname "*Cellar/node@22/$old*"); do
  ln -sfn "$(readlink "$l" | sed "s#node@22/$old#node@22/22.99.0#")" "$l"
done
for s in login agent; do has "$s 的 node 照常能用" v22. "$($s 'node -v')"; done
has "npm 照常能用" . "$(login 'npm -v')"
$P/bin/brew uninstall -q --ignore-dependencies go >/dev/null 2>&1
no "卸载后不会报奇怪的错" "panicked" "$(login 'go version' 2>&1)"

section 撤销
$CM undo --all >/dev/null 2>&1; same "撤销" 0 $?
no "启动脚本里没有残留" codamend "$(cat ~/.bashrc ~/.profile)"
finish
