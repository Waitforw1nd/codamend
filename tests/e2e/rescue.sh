#!/bin/bash
# 主流程：诊断 → 预览 → 救援 → 逐项验收 → 撤销。
. "$(dirname "$0")/lib.sh"

section 救援之前
before=$(state)
commands login > /tmp/login.before
commands agent > /tmp/agent.before
printf '  登录 node=%s  代理 node=%s  登录 python3=%s  代理 python3=%s\n' \
  "$(login 'node -v')" "$(agent 'node -v')" "$(login 'python3 -V')" "$(agent 'python3 -V')"
login true; printf '  打开终端的报错：%s 行\n' "$(errors)"
was_node=$(login 'node -v'); was_py=$(login 'python3 -V')

section 诊断
doc=$($CM doctor --json 2>/tmp/doc.err); echo "  退出码 $?"
for code in SCENE_SPLIT RC_DEAD_LINES STARTUP_ERRORS MANAGER_CONFLICT JAVA_HOME_DEAD VENV_BROKEN COMMAND_BROKEN DANGLING_LINK PROJECT_UNMET; do
  has "能诊断出 $code" "\"$code\"" "$doc"
done
$CM rescue > /tmp/plan 2>&1; same "预览的退出码" 0 $?
has "预览说明哪些项目会自动换版本" 'work/legacy/.nvmrc' "$(cat /tmp/plan)"
same "诊断和预览没有改动任何文件" "" "$(diff <(echo "$before") <(state))"

section 执行救援
$CM rescue --apply > /tmp/apply 2>&1; code=$?
same "救援的退出码" 0 $code
[ $code = 0 ] || { cat /tmp/apply; exit 1; }
has "不在 PATH 里的 JDK 只列出，不擅自登记" 'jdk-17' "$(grep -A9 '没有登记' /tmp/plan)"
$CM adopt ~/jdk/jdk-17* >/tmp/adopt 2>&1; same "确认后登记" 0 $?

section 各入口一致
for scene in login agent term; do
  same "$scene 的 node" "$was_node" "$($scene 'node -v')"
  same "$scene 的 python3" "$was_py" "$($scene 'python3 -V')"
  has "$scene 的 java" 'openjdk version "21' "$($scene 'java -version 2>&1')"
  has "$scene 的 go" 'go1.22.12' "$($scene 'go version')"
  same "$scene 的 pip 与 python3 配套" "$($scene 'python3 -c "import sys;print(sys.prefix)"')" \
    "$($scene 'pip -V' | sed -E 's# from (.*)/lib/python.*#\1#; s/^pip [0-9.]+//')"
done
login true; same "打开终端不再报错" 0 "$(errors)"
lost=$(join -v1 <(cut -d' ' -f1 /tmp/login.before | sort) <(commands login | cut -d' ' -f1 | sort) | tr '\n' ' ')
same "没有丢失任何命令" "" "$lost"

section 自动跟随项目
same ".nvmrc 写 18" v18 "$(agent 'cd ~/work/legacy && node -v' | cut -d. -f1)"
same "npm 与 node 同版本" v18 "$(agent 'cd ~/work/legacy && npm exec -c "node -v"' | cut -d. -f1)"
same "子目录同样生效" v18 "$(agent 'mkdir -p ~/work/legacy/a/b && cd ~/work/legacy/a/b && node -v' | cut -d. -f1)"
same "engines 只是建议，不满足也能跑" "$was_node" "$(agent 'cd ~/work/advice && node -v')"
has ".python-version 写 3.12" 'Python 3.12' "$(agent 'cd ~/work/data && python3 -V')"
same "缺版本时照常用默认版本" "$was_node" "$(agent 'cd ~/work/missing && node -v')"
has "并提醒怎么补齐" 'codamend install' "$(cat "$ERR")"
agent 'cd ~/work/missing && npm exec -c "node -v && npm -v"' >/dev/null; same "层层启动时只提醒一次" 1 "$(grep -c 本机没有 "$ERR")"
echo 'match = "exact"' > ~/.codamend/config.toml
agent 'cd ~/work/missing && node -v'; same "要求严格匹配时才报错" 127 $?
has "并说清楚怎么办" 'codamend install' "$(cat "$ERR")"; rm ~/.codamend/config.toml
has "gradlew 跟随 pom.xml 用 17" 'version "17' "$(agent 'cd ~/work/spring && ./gradlew 2>&1')"
has "mvn 跟随 pom.xml 用 17" 'Java version: 17' "$(agent 'cd ~/work/spring && mvn -v')"
has "mvn 在别处用默认的 21" 'Java version: 21' "$(agent 'mvn -v')"
has "从 which java 反推的 JAVA_HOME 有效" 'version "21' \
  "$(agent '"$(dirname "$(dirname "$(readlink -f "$(which java)")")")/bin/java" -version 2>&1')"
same "JAVA_HOME 里有 JNI 头文件" yes "$(agent '[ -f "$JAVA_HOME/include/jni.h" ] && echo yes')"

section 旧工具的切换命令仍然有效
same "nvm use 18" v18 "$(login 'nvm use 18 >/dev/null; node -v' | cut -d. -f1)"
same "nvm use 之后子进程一致" v18 "$(login 'nvm use 18 >/dev/null; bash -c "node -v"' | cut -d. -f1)"
same "fnm use 22" v22 "$(login 'fnm use 22 >/dev/null; node -v' | cut -d. -f1)"
has "conda activate" 'Python 3.11' "$(login 'conda activate ml; python -V')"
has "conda deactivate 后恢复" "$was_py" "$(login 'conda activate ml; conda deactivate; python3 -V')"
has "pyenv shell" 'Python 3.10' "$(login 'pyenv shell $(ls ~/.pyenv/versions | head -1); python -V')"
has "venv 激活" 'Python 3.12' "$(login '. ~/work/api/.venv/bin/activate; python -V')"
has "在激活的 venv 里再开 shell" 'Python 3.12' "$(login '. ~/work/api/.venv/bin/activate; bash -ic "python -V"')"
has "手动设置 JAVA_HOME" 'version "17' "$(login 'export JAVA_HOME=$(echo ~/jdk/jdk-17*); java -version 2>&1')"

section 全局工具
has "全局工具在旧版本项目里照常运行" 'hi' "$(login 'cd ~/work/legacy && cowsay hi')"
cat > ~/.local/bin/gtool <<'EOF'
#!/usr/bin/env node
console.log(process.version)
EOF
chmod +x ~/.local/bin/gtool
same "自定义目录里的 node 工具不受 .nvmrc 影响" "$was_node" "$(login 'cd ~/work/legacy && gtool')"
rm ~/.local/bin/gtool
login 'npm i -g --silent semver@7.6.0' >/dev/null
same "npm i -g 之后命令立刻可用" 1.2.3 "$(agent 'semver 1.2.3')"

section 虚拟环境
has "失效的 venv 复活" 'ok' "$(agent '~/work/api/.venv/bin/python -c "import six; print(\"ok\")"')"
has "依赖它的命令复活" 'moo' "$(login 'pycow -t moo')"
same "接不回去的 venv 原样不动" /usr/bin/python3 "$(readlink ~/work/old/.venv/bin/python)"

section 重复执行
$CM rescue --apply > /tmp/again 2>&1; same "再次执行的退出码" 0 $?
has "第二次没有可改的" '都不需要改动' "$(cat /tmp/again)"

section 撤销
$CM undo > /tmp/undo 2>&1; same "撤销的退出码" 0 $?
login 'npm rm -g --silent semver' >/dev/null
same "文件与救援前一字不差" "" "$(diff <(echo "$before") <(state))"
commands login > /tmp/login.after; commands agent > /tmp/agent.after
same "登录终端的命令全部还原" "" "$(diff /tmp/login.before /tmp/login.after | head -5)"
same "代理入口的命令全部还原" "" "$(diff /tmp/agent.before /tmp/agent.after | head -5)"

finish
