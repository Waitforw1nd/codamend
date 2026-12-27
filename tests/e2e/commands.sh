#!/bin/bash
# 日常命令：安装、切换、查询、清理、AI 代理规则。
. "$(dirname "$0")/lib.sh"
$CM rescue --apply >/tmp/apply 2>&1 || { cat /tmp/apply; exit 1; }

section 安装与切换
agent 'cd ~/work/missing && codamend install' > /tmp/out; same "按项目声明补齐" 0 $?
same "补齐后项目可用" v16 "$(agent 'cd ~/work/missing && node -v' | cut -d. -f1)"
agent 'codamend install go@1.23' > /tmp/out || cat "$ERR"
has "安装 Go 1.23" go1.23 "$(agent 'CODAMEND_GO=1.23 go version')"
agent 'codamend use node@20' > /tmp/out; has "切换默认版本" '22.24.0 → 20.20.2' "$(cat /tmp/out)"
same "切换后新终端生效" v20.20.2 "$(login 'node -v')"
agent 'codamend use java@17' >/dev/null; same "没有登记的版本不能切换" 1 $?
has "本机有一份没登记过的，说在哪，不急着下载" "codamend adopt ~/jdk/jdk-17" "$(agent 'codamend scan >/dev/null 2>&1; codamend install java@17 2>&1')"
agent 'codamend adopt ~/jdk/jdk-17* && codamend use java@17' >/dev/null; same "登记之后就能切换" 0 $?
has "JAVA_HOME 跟着切换" 'version "17' "$(agent '"$JAVA_HOME/bin/java" -version 2>&1')"
same "JAVA_HOME 的内容也换了" 17 "$(agent '. "$JAVA_HOME/release"; echo "${JAVA_VERSION%%.*}"')"
agent 'codamend use java@21' >/dev/null; has "JAVA_HOME 也能换回来" 'version "21' "$(agent '"$JAVA_HOME/bin/java" -version 2>&1')"
agent 'cd ~/work/legacy && codamend use node@20 --project' >/dev/null; same "写入 .nvmrc" 20 "$(cat ~/work/legacy/.nvmrc)"
agent 'codamend uninstall node@20' >/dev/null; has "它是默认版本时提醒先切换" '先切换' "$(cat "$ERR")"
agent 'codamend uninstall python@3.10' >/dev/null; has "不替别的工具卸载，给出它的命令" '~/.pyenv/bin/pyenv uninstall -f 3.10' "$(cat "$ERR")"
agent 'codamend uninstall node@22' >/dev/null; has "旧管理器的默认版本，撤销接管之后又要靠它" 'fnm 的默认版本' "$(cat "$ERR")"; no "不提 fnm 给每个终端建的临时链接" fnm_multishells "$(cat "$ERR")"
agent 'codamend use go@1.23 && codamend uninstall go@1.23' >/dev/null; has "不卸载正在用的默认版本" '先切换' "$(cat "$ERR")"
agent 'codamend use go@1.22 && codamend uninstall go@1.23' >/dev/null; same "切走之后可以卸载" 0 $?
has "本机已有的不重复下载" 本机已有 "$(agent 'codamend install node@18 python@3.12')"
agent 'codamend exec --with node@20.11.0 -- node -v'; same "点名的版本没有就报错，不用相近的顶替" 1 $?
agent 'CODAMEND_NODE=20.11.0 node -v'; has "环境变量点名也一样，并给出安装命令" 'codamend install node@20.11.0' "$(cat "$ERR")"
agent 'codamend install node@20.11.0' >/dev/null || cat "$ERR"
same "点名的版本一字不差" v20.11.0 "$(agent 'codamend exec --with node@20.11.0 -- node -v')"
mkdir -p ~/.codamend/installs/node/20.11.0/lib/node_modules/mytool; echo '{"version":"1.2.3"}' > ~/.codamend/installs/node/20.11.0/lib/node_modules/mytool/package.json
agent 'codamend uninstall node@20.11.0' > /tmp/out; same "自己下载的可以卸载" 0 $?
has "说明哪些包跟着一起没了" mytool@1.2.3 "$(cat /tmp/out)"
agent 'codamend install python@3.9 && export CODAMEND_PYTHON=3.9 && python3 -m venv ~/linked && python3 -m venv --copies ~/copied' >/dev/null || cat "$ERR"
agent 'codamend uninstall python@3.9' >/dev/null; same "还有虚拟环境靠它启动，就不卸载" 1 $?
has "说明是哪几个" '~/linked' "$(cat "$ERR")"; has "复制了解释器的也算" '~/copied' "$(cat "$ERR")"
has "虚拟环境还能用" "Python 3.9" "$(~/linked/bin/python -c 'import ssl,sys; print("Python", sys.version)' 2>&1)"
rm -r ~/linked ~/copied; agent 'codamend uninstall python@3.9' >/dev/null; same "删掉它们之后可以卸载" 0 $?
agent 'codamend use python' >/dev/null; same "不写版本时切到最高的完整版本" 0 $?
agent 'corepack enable; codamend use node@18; codamend use node@20' >/dev/null; same "corepack enable 装的 yarn、pnpm 不会被清掉" "yes yes" "$(for c in yarn pnpm; do [ -x "$(echo ~/.nvm/versions/node/v20*/bin)/$c" ] && agent "command -v $c >/dev/null" && echo yes; done | xargs)"
agent 'corepack disable' >/dev/null; same "corepack disable 也管用" "" "$(agent 'command -v pnpm')"

section 查询
has "which 说明原因" '.python-version 要求 3.12' "$(agent 'cd ~/work/data && codamend which python3')"
has "which 认得手动切换" 'nvm use' "$(login 'nvm use 18 >/dev/null; codamend which node')"
has "状态显示当前目录的版本" 'pom.xml 要求 17' "$(agent 'cd ~/work/spring && codamend')"
has "ls --json 可解析" '"node"' "$(agent 'codamend ls --json | python3 -c "import json,sys;print(json.dumps([i[\"runtime\"] for i in json.load(sys.stdin)]))"')"
has "exec 指定版本" v18 "$(agent 'codamend exec --with node@18 -- node -v')"
cp $CM ~/mytool; has "程序文件改了名仍是管理工具" '"attached"' "$(agent '~/mytool doctor --json')"
mkdir -p ~/mine/{bin,shims,extras}; cp $CM ~/mine/bin/codamend; echo '{"serial":7}' > ~/mine/state.json; touch ~/mine/{shims,extras}/note
~/mine/bin/codamend scan >/dev/null 2>&1; same "旁边有别的程序的 state.json，不当成自己的" '{"serial":7} bin extras shims state.json note note' "$(cat ~/mine/state.json) $(ls ~/mine | xargs) $(ls ~/mine/shims) $(ls ~/mine/extras)"
has "exec 对子进程同样有效" v18 "$(agent 'codamend exec --with node@18 -- npm exec -c "node -v"')"

section 旧工具后来装的版本
login 'nvm install 21 >/dev/null 2>&1'; echo 21 > ~/work/missing/.nvmrc
same "nvm 新装的版本自动认得" v21 "$(agent 'cd ~/work/missing && node -v' | cut -d. -f1)"
login 'nvm uninstall 21 >/dev/null 2>&1'; same "卸载后退回默认版本" v20.20.2 "$(agent 'cd ~/work/missing && node -v')"
login 'nvm install 21 >/dev/null 2>&1'; has "清单里马上就有新装的" 'v21.' "$(agent 'codamend ls')"
login 'nvm uninstall 21 >/dev/null 2>&1'; no "清单里马上就没有卸掉的" 'v21.' "$(agent 'codamend ls')"
login 'nvm install 21 >/dev/null 2>&1'; has "exec 马上能用新装的" v21 "$(agent 'codamend exec --with node@21 -- node -v')"
login 'nvm uninstall 21 >/dev/null 2>&1'

section 清理
agent 'codamend clean' > /tmp/clean
has "认出项目里的重复副本" 'work/shop/.tools/node' "$(cat /tmp/clean)"
f=~/work/shop/.tools/node/README.md; cp -p $f /tmp/readme; sed -i '1s/./X/' $f; touch -r /tmp/readme $f ~/.nvm/versions/node/v18*/README.md
agent 'codamend clean ~/work/shop/.tools/node' >/dev/null; same "长度、时间都一样，内容改过的不合并" 1 $?; has "说明是哪个文件" README.md "$(cat "$ERR")"; cp -p /tmp/readme $f
agent 'codamend clean ~/work/shop/.tools/node' > /tmp/merged; same "合并副本" 0 $?
same "原路径照常可用" v18 "$(~/work/shop/.tools/node/bin/node -v | cut -d. -f1)"
agent 'codamend undo' >/dev/null; same "合并可以撤销" directory "$(stat -c %F ~/work/shop/.tools/node)"
agent 'codamend clean --all' >/dev/null; agent 'codamend clean --purge' > /tmp/purge
has "彻底删除前要确认" '--yes' "$(cat /tmp/purge)"
agent 'codamend clean --purge --yes' >/dev/null; same "释放后隔离区为空" "" "$(ls ~/.codamend/quarantine)"
same "释放后原路径仍可用" v18 "$(~/work/shop/.tools/node/bin/node -v | cut -d. -f1)"
agent 'codamend undo --all' >/dev/null; same "释放后再撤销，不会弄断留下的链接" v18 "$(~/work/shop/.tools/node/bin/node -v | cut -d. -f1)"
$CM rescue --apply >/dev/null 2>&1

section "AI 代理规则"
mkdir -p ~/.claude && echo '# 我的规则' > ~/.claude/CLAUDE.md
agent 'codamend agents --write ~/.claude/CLAUDE.md && codamend agents --write ~/.claude/CLAUDE.md' >/dev/null
same "重复写入只有一份" 1 "$(grep -c 'codamend:start' ~/.claude/CLAUDE.md)"
has "保留原有内容" '# 我的规则' "$(cat ~/.claude/CLAUDE.md)"
finish
