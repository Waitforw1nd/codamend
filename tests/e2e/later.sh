#!/bin/bash
# 救援之后日子还长：接着用 nvm 换版本、再救援一次、撤销，都不能悄悄换掉用户的版本，也不能让命令消失。
. "$(dirname "$0")/lib.sh"
J17=$(echo ~/jdk/jdk-17*)
java_v() { "$1" 'timeout -s KILL 20 java -version 2>&1 | head -1'; }

followed() {
  rc <<<"$NVM"; apply
  same "[默认的那份被卸掉] 之前" v20.20.2 "$(login 'node -v')"
  login 'nvm use 18; nvm alias default 18; nvm uninstall 20' >/dev/null 2>&1
  cp ~/.codamend/state.json ~/was; $CM doctor >/dev/null 2>~/out; cp ~/was ~/.codamend/state.json
  has "[默认的那份被卸掉] 诊断时先发现的，由诊断说明" 'codamend use node@' "$(cat ~/out)"
  same "[默认的那份被卸掉] 跟着 nvm 的新默认走" v18.20.8 "$(agent 'node -v')"
  has "[默认的那份被卸掉] 说明换成了哪个、怎么改" 'codamend use node@' "$(cat "$ERR")"
  same "[默认的那份被卸掉] 之后各个入口一致" "v18.20.8 v18.20.8" "$(login 'node -v') $(agent 'node -v')"
  no "[默认的那份被卸掉] 只说一次" 'codamend use' "$(cat "$ERR")"
  apply; same "[默认的那份被卸掉] 再救援也不变" v18.20.8 "$(login 'node -v')"
}
removed() {
  # 版本是用户自己卸掉的，它带的全局工具跟着没了，不能算成救援弄丢的命令。
  rc <<<"$NVM"; apply; same "[刚卸掉一个版本] 之前有它的全局工具" 1 "$(login 'cowsay hi' | grep -c '< hi >')"
  login 'nvm use 18; nvm alias default 18; nvm uninstall 20' >/dev/null 2>&1; [ -e ~/.codamend/extras/cowsay ] || bad "[刚卸掉一个版本] 命令已经清理过，测不出来"
  login 'codamend rescue --apply' > ~/out; same "[刚卸掉一个版本] 什么都没运行就再救援，也能成功" "0 v18.20.8" "$? $(login 'node -v')"
  same "[刚卸掉一个版本] 空的命令清理掉了" no "$([ -e ~/.codamend/extras/cowsay ] && echo yes || echo no)"
}
orphaned() {
  rc <<<"$NVM"; apply; login 'nvm use 18; nvm uninstall 20; nvm unalias default' >/dev/null 2>&1
  same "[默认没了，又不知道该换成谁] 命令还在" v18.20.8 "$(agent 'node -v')"
  has "[默认没了，又不知道该换成谁] 说明情况" 'codamend use node@' "$(cat "$ERR")"
  same "[默认没了，又不知道该换成谁] npm 也在" 10 "$(agent 'npm -v' | cut -d. -f1)"
  has "[默认没了，又不知道该换成谁] 诊断会提醒" DEFAULT_GONE "$(login 'codamend doctor --json')"
  has "[默认没了，又不知道该换成谁] 方案里说明原因" 原来的默认版本已经不在了 "$(plan)"
  login 'codamend install node@16' > ~/out 2>&1; same "[默认没了，又不知道该换成谁] 装别的版本不算选定" v18.20.8 "$(login 'node -v')"
  login 'nvm alias default 18' >/dev/null 2>&1; cp ~/.codamend/state.json ~/was
  same "[默认没了，过后才给 nvm 设了新的] 跟着它走，并说明" "v18.20.8 1" "$(agent 'node -v') $(grep -c '改用 nvm 的默认版本 18.20.8' "$ERR")"
  same "[默认没了，过后才给 nvm 设了新的] 只说一次" "v18.20.8 0" "$(agent 'node -v') $(grep -c codamend "$ERR")"; cp ~/was ~/.codamend/state.json
  login 'codamend use node@16' >/dev/null; same "[默认没了，又不知道该换成谁] 选定之后就是它" v16.20.2 "$(agent 'node -v')"
  no "[默认没了，又不知道该换成谁] 不再提醒" DEFAULT_GONE "$(login 'codamend doctor --json')"
}
forgotten() {
  rc <<<"$NVM"; login "$CM use node@18; nvm uninstall 18; $CM install node@16" >/dev/null 2>&1
  no "[选定的版本后来卸掉了] 救援不把刚装的当成选定的" 16.20 "$($CM rescue 2>/dev/null | sed -n '/默认版本/,/^$/p')"
  apply; same "[选定的版本后来卸掉了] 版本不变" v20.20.2 "$(login 'node -v')"
}
restored() {
  rc <<<"$NVM"; cp ~/.bashrc ~/orig; apply
  sleep 1; login 'codamend rescue --apply --default node@18' >/dev/null; same "[撤销默认版本] 只换了默认版本" v18.20.8 "$(login 'node -v')"
  has "[撤销默认版本] 记录里看得到" '的默认版本' "$(login 'codamend history')"
  login 'codamend undo' > ~/out; same "[撤销默认版本] 撤销后换回来" v20.20.2 "$(login 'node -v')"
  has "[撤销默认版本] 说明换回了什么" '换回了 20.20.2' "$(cat ~/out)"; has "[撤销默认版本] 还在接管时，不叫人删数据目录" 'undo --all' "$(cat ~/out)"
  no "[撤销默认版本] 还在接管时，不叫人删数据目录" 彻底移除 "$(cat ~/out)"
  sleep 1; echo '. ~/.gone/env' >> ~/.bashrc; login 'codamend rescue --apply --default node@18' >/dev/null; same "[撤销默认版本] 这次还改了启动脚本" v18.20.8 "$(login 'node -v')"
  login 'codamend undo' >/dev/null; same "[撤销默认版本] 改过启动脚本的也换回来" "v20.20.2 1" "$(login 'node -v') $(grep -c '^\. ~/.gone/env' ~/.bashrc)"
  sleep 1; login 'codamend rescue --apply --default node@18' >/dev/null; login 'codamend use node@18; codamend undo' >/dev/null
  same "[撤销默认版本] 之后又亲自选过的，以后选的为准" v18.20.8 "$(login 'node -v')"
  login 'codamend undo --all' > ~/out; has "[撤销默认版本] 全部撤销后才说怎么移除" 彻底移除 "$(cat ~/out)"
  same "[撤销默认版本] 照做之后一切如初" "v20.20.2 " "$(sed -i '$d' ~/.bashrc; rm -rf ~/.codamend; login 'node -v') $(diff ~/orig ~/.bashrc)"
}
edited() {
  # 升级或再次救援之后，安装程序又往 .bashrc 里加过东西、用户改过 CLAUDE.md：撤销照样要干净，他们写的都留着。
  rc <<<"$NVM"; cp ~/.bashrc ~/orig; mkdir ~/.claude; echo '# 我的规则' > ~/.claude/CLAUDE.md; apply; login 'codamend agents --write ~/.claude/CLAUDE.md' >/dev/null
  n=$(grep -c 'codamend >>>' ~/.bashrc); sleep 1; echo '. ~/.gone/env' >> ~/.bashrc; apply; echo 'export LATER=1' >> ~/.bashrc; echo 尾部 >> ~/.claude/CLAUDE.md
  login 'codamend undo' >/dev/null; same "[撤销之前又被改过] 只撤销最近一次，仍然接入" "v20.20.2 $n 1 1" "$(agent 'node -v') $(grep -c 'codamend >>>' ~/.bashrc) $(grep -c '^\. ~/.gone/env' ~/.bashrc) $(grep -c LATER ~/.bashrc)"
  login 'codamend undo --all' > ~/out; same "[撤销之前又被改过] 全部撤销" 0 $?; has "[撤销之前又被改过] 没有要手动处理的" 彻底移除 "$(cat ~/out)"
  same "[撤销之前又被改过] 启动脚本里只留下他们加的" "> . ~/.gone/env > export LATER=1" "$(diff ~/orig ~/.bashrc | grep '^[<>]' | xargs)"
  same "[撤销之前又被改过] 规则文件里只留下用户写的" "# 我的规则 尾部" "$(xargs < ~/.claude/CLAUDE.md)"
}
java_dir() {
  rc <<<"export PATH=/usr/lib/jvm/java-21-openjdk-amd64/bin:\$PATH"; apply
  login "codamend adopt $J17; codamend scan; codamend clean" > ~/out; no "[JAVA_HOME 的目录] 不当成一份 JDK" '.codamend/current/java' "$(cat ~/out)"
  login 'codamend rescue --apply' >/dev/null; no "[JAVA_HOME 的目录] 再救援也不登记它" current/java "$(login 'codamend ls')"
  login 'codamend use java@17' >/dev/null; has "[JAVA_HOME 的目录] 切到 17" 'version "17' "$(java_v login)"
  login 'codamend use java@21' >/dev/null; has "[JAVA_HOME 的目录] 再切回 21" 'version "21' "$(java_v login)"
  mkdir ~/p; echo 17 > ~/p/.java-version; has "[JAVA_HOME 的目录] 按项目声明" 'version "17' "$(agent 'cd ~/p && timeout -s KILL 20 java -version 2>&1 | head -1')"
}
java_home() {
  rc <<<"export JAVA_HOME=$J17"
  has "[JAVA_HOME 与 java 不同] 之前 java 是 21" 'version "21' "$(java_v login)"; has "[JAVA_HOME 与 java 不同] 之前 mvn 用 17" 'version: 17' "$(login 'mvn -v')"
  same "[JAVA_HOME 与 java 不同] 方案说明 mvn 会换" 1 "$($CM rescue 2>/dev/null | grep -c 'JAVA_HOME *17.* → 21')"
  how=$($CM rescue 2>/dev/null | grep -o 'rescue --default java@[0-9.]*'); login "$CM $how --apply" > ~/apply 2>&1
  has "[JAVA_HOME 与 java 不同] 照提示统一成 17：java" 'version "17' "$(java_v agent)"; has "[JAVA_HOME 与 java 不同] 照提示统一成 17：mvn" 'version: 17' "$(login 'mvn -v')"
}
adopted() {
  # 自己解压的 JDK 不在 PATH 里：登记并选定之后再救援，用的就该是它。
  rc <<<""; $CM adopt "$J17" >/dev/null; $CM use java@17 >/dev/null 2>&1; $CM scan >/dev/null 2>&1
  no "[登记并选定自己解压的 JDK] 不再说它来源不明" 来源不明 "$($CM rescue 2>/dev/null)"
  same "[登记并选定自己解压的 JDK] 方案说明会换" 1 "$($CM rescue 2>/dev/null | grep -c 'java *21.* → 17.* 所有入口')"
  apply; for s in login agent; do has "[登记并选定自己解压的 JDK] $s" 'version "17' "$(java_v $s)"; done
}
ranges() {
  rc <<<"$NVM"; mkdir ~/p; $CM use node@18 --project > ~/out 2>&1; same "[use --project] 家目录不是项目" 1 $?; has "[use --project] 告诉他全局的怎么换" 'use node@18' "$(cat ~/out)"
  (cd ~/p && $CM use node@18 --project) > ~/out 2>&1; rm ~/p/.nvmrc
  has "[use --project] 没接入时说清还不起作用" 还没有接入 "$(cat ~/out)"; no "[use --project] 没接入时不说会用哪个" 在这里会用 "$(cat ~/out)"
  apply; login 'cd ~/p && codamend use "node@>=18 <19" --project' >/dev/null; same "[use --project] 不写别的工具读不懂的范围" 1 $?
  how=$(grep -o 'use node@.* --project' "$ERR"); same "[use --project] 给出能照抄的写法" "use node@18 --project" "$how"
  has "[use --project] 说的就是实际用的" "在这里会用 18.20.8" "$(login "cd ~/p && codamend $how")"; same "[use --project] 生效" v18.20.8 "$(agent 'cd ~/p && node -v')"
  for v in system default current; do login "codamend use node@$v" >/dev/null; same "[use node@$v] 不猜" 1 $?; done
  same "[use node@…] 默认版本没有变" v20.20.2 "$(login 'node -v')"
}
overruled() {
  rc <<<"$NVM"; apply; printf 'nvm use 18 >/dev/null\n' >> ~/.bashrc
  has "[启动脚本里写着 nvm use] 切换时说明不会生效" '/v18.20.8/bin/node（当前终端切换过：nvm use）' "$(term 'codamend use node@20')"
  same "[启动脚本里写着 nvm use] 说的是实话" v18.20.8 "$(term 'node -v')"
  has "[启动脚本里写着 nvm use] 诊断看得出各入口不一致" SCENE_SPLIT "$(login 'codamend doctor --json')"
  same "[启动脚本里写着 nvm use] 方案说明会变" 1 "$(plan | grep -c 'node *18.20.8 → 20.20.2 *新开终端 (bash)$')"
  login 'codamend rescue --apply' >/dev/null; same "[启动脚本里写着 nvm use] 救援之后又一致了" "v20.20.2 v20.20.2" "$(login 'node -v') $(term 'node -v')"
}
zsh_tail() {
  # 用 zsh 的人后来又在 .zshrc 末尾切换版本。这在登录终端里也生效，不能因此救援不了。
  export SHELL=/bin/zsh; z() { fresh SHELL=/bin/zsh zsh -lic "$1" 2>"$ERR" </dev/null; }
  echo "$NVM" > ~/.zshrc; apply; same "[zsh 里后来又切换过] 救援之后" v20.20.2 "$(z 'node -v')"
  printf 'nvm use 18 >/dev/null\nexport JAVA_HOME=%s\n' "$J17" >> ~/.zshrc
  same "[zsh 里后来又切换过] 他写的算数" v18.20.8 "$(z 'node -v')"; has "[zsh 里后来又切换过] 他写的 JAVA_HOME 也算数" 'version "17' "$(java_v z)"
  out=$($CM rescue 2>/dev/null)
  for what in 'node *18.20.8 → 20.20.2 ' 'java *17.* → 21' 'JAVA_HOME *17.* → 21'; do same "[zsh 里后来又切换过] 方案说明会变：${what%% *}" 1 "$(grep -c "^ *$what" <<<"$out")"; done
  apply; same "[zsh 里后来又切换过] 再救援，与方案一致" v20.20.2 "$(z 'node -v')"; has "[zsh 里后来又切换过] 再救援，java 与方案一致" 'version "21' "$(java_v z)"
}
unstable() {
  # 有人把下载的压缩包直接解在 /tmp 里用。
  rc <<<'export PATH=/tmp/node-tmp/bin:$PATH'; cp -r ~/.nvm/versions/node/v20* /tmp/node-tmp; rm -r ~/.nvm/versions/node/v20*
  out=$($CM rescue 2>/dev/null); has "[正在用的在 /tmp 里] 不接管，也不换成别的版本" 'node 不接管，照旧用 20.20.2' "$out"
  apply; for s in login term; do same "[正在用的在 /tmp 里] $s 不变" v20.20.2 "$($s 'node -v')"; done
  has "[正在用的在 /tmp 里] 诊断说明原因" UNSTABLE_LOCATION "$(login 'codamend doctor --json')"
  login 'codamend install node@16' > ~/out; same "[正在用的在 /tmp 里] 装了别的也不换" v20.20.2 "$(login 'node -v')"; has "[正在用的在 /tmp 里] 说明怎么换" 'codamend use node@16' "$(cat ~/out)"
  login 'codamend rescue --apply --default node@16' >/dev/null; same "[正在用的在 /tmp 里] 用户点名才换" v16.20.2 "$(login 'node -v')"
}
linked_home() {
  # 数据盘挂在别处，家目录是一个链接。
  mkdir ~/disk; mv ~/.nvm ~/disk/; ln -s disk ~/linked; export HOME=~/linked; ERR=$HOME/err
  rc <<<"$NVM"; cp ~/.bashrc ~/orig; apply
  for s in login agent term; do same "[家目录是符号链接] $s" v20.20.2 "$($s 'node -v')"; done
  same "[家目录是符号链接] 当前终端认得出已经接入" "" "$(login 'codamend' | grep '还没有\|没有生效')"
  login 'codamend rescue --apply' >/dev/null; same "[家目录是符号链接] 再救援一次" 0 $?
  login 'codamend undo --all' >/dev/null; same "[家目录是符号链接] 撤销" "" "$(diff ~/orig ~/.bashrc)"
}

as_account "$@"
section 救援之后
accounts followed removed orphaned forgotten restored edited java_dir java_home adopted ranges overruled zsh_tail unstable linked_home

section "老系统的 python 是 Python 2"
[ -z "${ONLY:-}" ] || finish
printf '#!/bin/sh\n[ "$1" = --version ] || [ "$1" = -V ] && { echo "Python 2.7.18" >&2; exit 0; }\necho 我是 Python 2\n' | sudo tee /usr/bin/python >/dev/null; sudo chmod 755 /usr/bin/python
pythons() { for s in login agent term; do echo "$s $($s 'python --version 2>&1' | tail -1) / $($s 'python3 --version' | tail -1)"; done; }
apply; was=$(pythons); same "终端里的 python 原本就是 Python 3，继续是" 0 "$(grep -c '^login Python 2\|^term Python 2' <<<"$was")"
apply; same "什么都没变，再救援一次，python 不会换" "$was" "$(pythons)"
$CM undo --all >/dev/null 2>&1; cp /etc/skel/.bashrc /etc/skel/.profile ~/
old=$(pythons); same "没装别的 Python 时，python 就是系统的 Python 2" 3 "$(grep -c 'Python 2.7.18 /' <<<"$old")"
apply; apply; same "救援两次，python 还是 Python 2" "$old" "$(pythons)"
finish
