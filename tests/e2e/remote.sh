#!/bin/bash
# `ssh 主机 '命令'`：部署脚本、rsync、编辑器的远程开发都从这里进来。它只读 .bashrc 里守卫之前的那一段。
. "$(dirname "$0")/lib.sh"
N18=$(echo ~/.nvm/versions/node/v18*)
all() { for s in login term agent remote; do $s 'node -v || echo 没有'; done 2>/dev/null | xargs; }
where() { remote 'command -v node'; }

above() {
  # 网上最常见的办法：把 nvm 那几行挪到守卫前面，ssh 里就能用了。它们又会排到开头的接入块前面去。
  rc </dev/null; { echo "$NVM"; cat ~/.bashrc; } > ~/x; mv ~/x ~/.bashrc; cp ~/.bashrc ~/orig
  same "[nvm 写在守卫前面] 之前" "v20.20.2 v20.20.2 v20.20.2 v20.20.2" "$(all)"; apply
  same "[nvm 写在守卫前面] 救援之后版本不变，也由垫片接管" "v20.20.2 v20.20.2 v20.20.2 v20.20.2 $HOME/.codamend/shims/bin/node" "$(all) $(where)"
  same "[nvm 写在守卫前面] 当场切换仍有效" v18.20.8 "$(remote 'nvm use 18 >/dev/null; node -v')"
  login 'codamend use node@18' >/dev/null; same "[nvm 写在守卫前面] 换默认版本，每个入口都跟着换" "v18.20.8 v18.20.8 v18.20.8 v18.20.8" "$(all)"
  mkdir ~/p; echo 20 > ~/p/.nvmrc; same "[nvm 写在守卫前面] 项目里用它要的" v20.20.2 "$(remote 'cd p && node -v')"
  same "[nvm 写在守卫前面] 只用一次别的版本" v20.20.2 "$(remote 'nvm exec --silent 20 node -v')"
  # 从别的机器登录时带来的语言设置这里没有，bash 每次启动都会告警。
  LC_ALL=xx_XX.UTF-8 apply; same "[nvm 写在守卫前面] 再救援一次，接入块还是三处" 3 "$(grep -c '>>> codamend >>>' ~/.bashrc)"
  login 'codamend undo --all' >/dev/null; same "[nvm 写在守卫前面] 撤销后一字不差" "" "$(diff ~/orig ~/.bashrc)"
}
only() {
  # 只有 ssh 远程命令用 18，别处都是 20。路径没有写出来，光看文件看不出 18 有人用。
  rc </dev/null; : > ~/.profile; { echo "$NVM"; echo 'nvm use 18 >/dev/null'; cat ~/.bashrc; echo 'nvm use 20 >/dev/null'; } > ~/x; mv ~/x ~/.bashrc
  same "[只有 ssh 远程命令用 18] 之前" "没有 v20.20.2 没有 v18.20.8" "$(all)"
  has "[只有 ssh 远程命令用 18] 诊断看得到" 'SSH 远程命令 (bash)：18.20.8' "$($CM doctor 2>/dev/null)"
  no "[只有 ssh 远程命令用 18] 清理不说它没人用" 'nvm uninstall 18' "$($CM clean 2>/dev/null)"
  same "[只有 ssh 远程命令用 18] 方案说明会变" "node 18.20.8 → 20.20.2 SSH 远程命令 (bash)" "$(plan | grep '^ *node .*→' | xargs)"
  apply; same "[只有 ssh 远程命令用 18] 救援之后与方案一致" "v20.20.2 v20.20.2 v20.20.2 v20.20.2" "$(all)"
}
quiet() {
  # 别处都一样，只有 ssh 远程命令里没有：多数人碰不到，不能说成严重问题。
  rc </dev/null; echo "export PATH=\"$N18/bin:\$PATH\"" >> ~/.profile; same "[只有 ssh 远程命令里没有] 之前" "v18.20.8 v18.20.8 v18.20.8 没有" "$(all)"
  $CM doctor --json > ~/found 2>/dev/null; same "[只有 ssh 远程命令里没有] 只是提示，可以自动修复" "info rescue" "$(python3 -c "
import json; print(*[f'{f[\"level\"]} {f[\"fix\"][\"kind\"]}' for f in json.load(open('$HOME/found'))['findings'] if f['code'] in ('SCENE_SSH', 'SCENE_SPLIT')])")"
  apply; same "[只有 ssh 远程命令里没有] 救援之后都有" "v18.20.8 v18.20.8 v18.20.8 v18.20.8" "$(all)"; no "[只有 ssh 远程命令里没有] 不再提示" SCENE_SSH "$($CM doctor --json 2>/dev/null)"
}
profile() {
  # 守卫写在 .profile 里，`bash -lc` 读到它就停了，末尾的接入块轮不到。
  rc <<<"$NVM"; printf '[ -z "$PS1" ] && return\n. ~/.bashrc\n' > ~/.profile; same "[守卫写在 .profile 里] 之前" "v20.20.2 v20.20.2 没有 没有" "$(all)"
  apply; same "[守卫写在 .profile 里] 救援之后各个入口都一样" "v20.20.2 v20.20.2 v20.20.2 v20.20.2" "$(all)"
}
opaque() {
  # 结构认不出来的文件，不敢从中间插进去。那里照旧，不能因此救援不了；说明和办法要给对。
  cp -r "$N18" ~/old; rc </dev/null; { echo '{ time { :; }; } 2>/dev/null'; echo 'export PATH="$HOME/old/bin:$PATH"'; cat ~/.bashrc; echo "$NVM"; } > ~/x; mv ~/x ~/.bashrc
  same "[看不懂的启动脚本] 之前" "v20.20.2 v20.20.2 v18.20.8 v18.20.8" "$(all)"; apply
  same "[看不懂的启动脚本] 救援成功，只有 ssh 远程命令照旧" "v20.20.2 v20.20.2 v20.20.2 v18.20.8" "$(all)"
  has "[看不懂的启动脚本] 诊断说明" 'return 和末尾的 codamend 接入块之间' "$($CM doctor 2>/dev/null)"
  # 照它说的做：守卫到 esac 为止，把设置 PATH 的那一行挪到它后面。
  sed -i -e '/^export PATH="$HOME\/old/{h;d}' -e '0,/^esac/{/^esac/G}' ~/.bashrc
  same "[看不懂的启动脚本] 照做之后都一样" "v20.20.2 v20.20.2 v20.20.2 v20.20.2" "$(all)"; no "[看不懂的启动脚本] 不再提示" SCENE_SSH "$($CM doctor --json 2>/dev/null)"
}
inside() {
  # 看着像另起一句，其实上一句还没完；或者要看上一句的退出码。接入块插错了地方，后面的别名和变量会全部丢掉。
  local n=0 text was texts=(
    $'up()\t# 往上走\n{\n  [ -n "$1" ] || return\n  cd ..\n}'
    $'up ( )\n{\n  [ -n "$1" ] || return\n  cd ..\n}'
    $'[ -z "$PS1" ] &&\t# 不交互\n  return'
    $'[[ $- == *i* ]]\nif [ $? -ne 0 ]; then return; fi'
    $'MENU=$(cat <<END\na) build\nreturn to main menu: q)\nEND\n)'
    $'A="$(echo \'"21"\' | awk -F \'"\' \'{print $2}\')"\nup() {\n  echo "$@" | awk \'\n    NR == 1 { print "first=" $0; exit }\n  \'\n}\nB="$(echo \'"20"\' | awk -F \'"\' \'{print $2}\')"'
  )
  look() { for s in login term agent remote; do echo "$s $($s 'echo "$(alias ll) ${AFTER:-没有执行到} $MENU $A $B $(up x y; pwd)"' 2>/dev/null | xargs -0)"; done; }
  for text in "${texts[@]}"; do
    n=$((n + 1)); cp /etc/skel/.profile ~/; printf 'export EDITOR=vim\n%s\nalias ll="ls -l"\nAFTER=yes\n' "$text" > ~/.bashrc; cp ~/.bashrc ~/orig; bash -n ~/orig || bad "第 $n 份原文就不对"
    was=$(look); apply; same "[接入块不插进一句话中间] 第 $n 种写法，后面的都还在" "$was" "$(look)"
    $CM undo --all >/dev/null 2>&1; same "[接入块不插进一句话中间] 第 $n 种写法，撤销后一字不差" "" "$(diff ~/orig ~/.bashrc)"; rm -r ~/.codamend
  done
}
before_early() { sudo mkdir -p "$H/.local/share"; sudo cp -r ~/.local/share/fnm "$H/.local/share/"; }
early() {
  # 不交互的在 return 之前自己加载 fnm：每个 shell 一个链接，路径次次不同，不能当成变了。
  local load='eval "$(fnm env)"' was; login "$HOME/.local/share/fnm/fnm default 22" >/dev/null 2>&1
  printf '%s\n' 'export PATH="$HOME/.local/share/fnm:$PATH"' 'if [[ $- != *i* ]]; then' "  $load" '  return' fi "$load" > ~/.bashrc; cp /etc/skel/.profile ~/
  was=$(all); same "[return 之前自己加载 fnm] 之前" "v22 v22 v22 v22" "$(sed 's/\.[0-9.]*//g' <<<"$was")"; apply; same "[return 之前自己加载 fnm] 救援成功，版本不变" "$was" "$(all)"; $CM undo --all >/dev/null 2>&1; rm -r ~/.codamend
  printf '%s\n' 'export PATH="$HOME/.local/share/fnm:$PATH"' "$load" 'case "$-" in' '  *i* ) ;;' '  * ) return ;;' esac > ~/.bashrc
  apply; same "[守卫写成 * ) return] 救援成功，ssh 远程命令也接管了" "$was $HOME/.codamend/shims/bin/node" "$(all) $(where)"; $CM undo --all >/dev/null 2>&1; rm -r ~/.codamend
  printf '%s\n' "export JAVA_HOME=$(echo ~/jdk/jdk-17*)" "OS=\"\$(echo '\"x\"' | tr -d '\"')\"" '[ -z "$PS1" ] && return' > ~/.bashrc
  apply; same "[守卫之前有 JAVA_HOME] 救援成功，ssh 远程命令里也是同一份 Java" "$(login 'java -version 2>&1 | head -1')" "$(remote 'java -version 2>&1 | head -1')"
}

as_account "$@"
section 'ssh 远程命令'
accounts above only quiet profile opaque inside early
finish
