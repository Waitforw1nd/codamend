#!/bin/bash
# 各种灾难现场。每个场景用独立的家目录，互不影响，并行执行。
. "$(dirname "$0")/lib.sh"
REAL=$HOME

# 新建一个只有 nvm（两个版本）的家目录；.bashrc 从标准输入读。
home() {
  export HOME=$REAL/case-$1; ERR=$HOME/err
  mkdir -p "$HOME/.local/bin" && ln -s "$REAL/.nvm" "$HOME/.nvm"
  cp /etc/skel/.profile "$HOME/"; cat /etc/skel/.bashrc - > "$HOME/.bashrc"
}
apply() { $CM rescue --apply "$@" > "$HOME/apply" 2>&1 || { bad "救援失败：$(tail -5 "$HOME/apply")"; return 1; }; }

clobbered() {
  home clobbered <<<"$NVM"$'\nexport PATH=/usr/local/go/bin:~/bin'
  same "[PATH 被覆盖] 之前连 node 都没有" "" "$(login 'node -v')"
  apply && same "[PATH 被覆盖] node 回来了" v20.20.2 "$(login 'node -v')"
  same "[PATH 被覆盖] 系统命令回来了" /usr/bin/git "$(login 'command -v git')"
  $CM undo >/dev/null; same "[PATH 被覆盖] 撤销" 'export PATH=/usr/local/go/bin:~/bin' "$(tail -1 ~/.bashrc)"
}
broken() {
  home broken <<<"$NVM"$'\nif [ -d /x ]; then\n  echo "没写完'
  apply && same "[语法错误] 登录终端可用" v20.20.2 "$(login 'node -v')"
  same "[语法错误] 代理可用" v20.20.2 "$(agent 'node -v')"
  has "[语法错误] 仍然提醒用户修" RC_SYNTAX "$($CM doctor --json 2>/dev/null)"
}
hidden_profile() {
  home hidden <<<"$NVM"; echo 'export FOO=1' > ~/.bash_profile
  has "[.bash_profile 遮住其他文件] 能诊断" PROFILE_SHADOWED "$($CM doctor --json 2>/dev/null)"
  apply && for s in login agent term; do same "[.bash_profile 遮住其他文件] $s" v20.20.2 "$($s 'node -v')"; done
}
edited() {
  home edited <<<"$NVM"$'\n. ~/.gone/env'
  cp ~/.bashrc ~/orig; apply; echo 'alias mine=ls' >> ~/.bashrc
  $CM undo > ~/undo; same "[救援后又改过文件] 只摘除我们的部分" "" "$(diff <(cat ~/orig; echo 'alias mine=ls') ~/.bashrc)"
  has "[救援后又改过文件] 说明情况" 后来加的内容都留着 "$(cat ~/undo)"
}
updating() {
  # 系统自动更新随时在后台跑。apt 先放好 foo.dpkg-new 再改名，dnf 用 foo;编号，正好在前后两次核对之间不见。
  home updating <<<"$NVM"$'\n! grep -q "[c]odamend >>>" ~/.bashrc || rm -f ~/.local/bin/bison.dpkg-new ~/.local/bin/bison\\;6a1b2c3d'
  for f in bison.dpkg-new 'bison;6a1b2c3d'; do printf '#!/bin/sh\n' > ~/.local/bin/"$f"; chmod +x ~/.local/bin/"$f"; done
  apply && same "[正在自动更新] 包管理器的临时文件不算命令" v20.20.2 "$(login 'node -v')"
  same "[正在自动更新] 临时文件确实在救援中途不见了" "" "$(ls ~/.local/bin)"
}
linked() {
  home linked <<<"$NVM"; mkdir ~/dotfiles; mv ~/.bashrc ~/dotfiles/bashrc; ln -s dotfiles/bashrc ~/.bashrc
  apply; same "[dotfiles 仓库] 链接还是链接" dotfiles/bashrc "$(readlink ~/.bashrc)"
  same "[dotfiles 仓库] 生效" v20.20.2 "$(login 'node -v')"
}
replaced_shell() {
  home execzsh <<<"$NVM"$'\n[[ $- == *i* ]] && exec zsh'; touch ~/.zshrc
  has "[启动脚本里换掉了 shell] 看的是真正在用的 zsh" 'SSH 登录 (bash → zsh)' "$($CM doctor 2>/dev/null)"
  no "[启动脚本里换掉了 shell] 不说看不到" SHELL_UNREACHABLE "$($CM doctor --json 2>/dev/null)"
  apply && same "[启动脚本里换掉了 shell] 代理可用" v20.20.2 "$(agent 'node -v')"
  same "[启动脚本里换掉了 shell] zsh 可用" v20.20.2 "$(fresh zsh -ic 'node -v' 2>/dev/null)"
}
readonly_rc() {
  home readonly <<<"$NVM"; sudo chown root ~/.profile; sudo chown root "$HOME"; sudo chmod 755 "$HOME"
  mkdir -p /tmp/ro; cp ~/.bashrc ~/.profile /tmp/ro/
  CODAMEND_HOME=/tmp/ro/cm $CM rescue --apply > /tmp/ro/out 2>&1; same "[文件不可写] 失败时退出码" 1 $?
  same "[文件不可写] 什么都没变" "" "$(diff /tmp/ro/.bashrc ~/.bashrc; diff /tmp/ro/.profile ~/.profile)"
}
crashed() {
  home crashed <<<"$NVM"; cp ~/.bashrc ~/orig; apply
  sed -i 's/"status": "done"/"status": "applying"/' ~/.codamend/journal/*.json
  $CM agents --write ~/x.md > ~/out 2>&1; has "[中途断电] 拒绝继续改动" '没有做完' "$(cat ~/out)"
  $CM undo >/dev/null; same "[中途断电] 可以还原" "" "$(diff ~/orig ~/.bashrc)"
}
corrupted() {
  home corrupted <<<"$NVM"; apply; local good; good=$(cat ~/.codamend/state.json)
  echo '{坏了' > ~/.codamend/state.json
  same "[登记表损坏] 命令照常可用" v20.20.2 "$(login 'node -v')"
  has "[登记表损坏] 说明情况" 'codamend rescue --apply' "$(cat "$ERR")"
  rm ~/.codamend/state.json; login 'codamend rescue --apply' >/dev/null
  same "[登记表损坏] 照说明做，各个入口都恢复" "0 v20.20.2 v20.20.2 v20.20.2" "$? $(login 'node -v') $(agent 'node -v') $(term 'node -v')"
  local f; f=$(ls ~/.codamend/journal/*.json | tail -1); cp "$f" ~/record; echo '{坏了' > "$f"; echo '. ~/.gone/env' >> ~/.bashrc
  login 'codamend rescue --apply' >/dev/null; has "[改动记录损坏] 说明怎么办" 移到别处 "$(cat "$ERR")"
  mv "$f" ~/; login 'codamend rescue --apply' >/dev/null; same "[改动记录损坏] 照说明做，可以继续" "0 v20.20.2" "$? $(agent 'node -v')"
  echo "$good" > ~/.codamend/state.json; echo 'typo = 1' > ~/.codamend/config.toml
  same "[配置写错] 命令照常可用" v20.20.2 "$(login 'node -v')"
}
lone_binary() {
  home lone <<<"$NVM"$'\nPATH="$HOME/bin:$PATH"'; mkdir ~/bin; cp "$REAL"/.nvm/versions/node/v20*/bin/node ~/bin/; echo 重要 > ~/data
  apply; $CM scan ~ > ~/scan 2>&1; no "[单个程序放在 ~/bin] 不把家目录算作它的体积" 'MB' "$(grep -F '~  ' ~/scan)"
  $CM clean --all > ~/clean 2>&1; same "[单个程序放在 ~/bin] 清理不会搬走家目录" 重要 "$(cat ~/data)"
  no "[单个程序放在 ~/bin] 也不会尝试" "已合并 ~ " "$(cat ~/clean)"
}
stepwise() {
  home stepwise <<<"$NVM"; cp ~/.bashrc ~/orig; mkdir -p ~/.local/bin; ln -s ~/.gone/tool ~/.local/bin/tool; apply; sleep 1
  [ -L ~/.local/bin/tool ] && bad "[撤销遇到冲突] 断掉的链接没有清理，测不出来"
  $CM agents --write ~/rules.md >/dev/null; echo 用户重写 > ~/rules.md; echo 用户新建 > ~/.local/bin/tool
  $CM undo --all > ~/undo 2>&1; same "[撤销遇到冲突] 如实返回失败" 1 $?
  same "[撤销遇到冲突] 不影响其他改动还原" "" "$(diff ~/orig ~/.bashrc)"
  same "[撤销遇到冲突] 保留用户的内容" "用户重写 用户新建" "$(cat ~/rules.md ~/.local/bin/tool | xargs)"
  has "[撤销遇到冲突] 只说有冲突的那一个" '.local/bin/tool 原位已经有了别的文件' "$(cat ~/undo)"; no "[撤销遇到冲突] 只说有冲突的那一个" rules.md "$(cat ~/undo)"
}
by_sudo() {
  home sudo <<<"$NVM"
  sudo env HOME="$HOME" $CM rescue --apply > ~/out 2>&1; same "[用了 sudo] 拒绝" 1 $?
  has "[用了 sudo] 说明原因" '不要加 sudo' "$(cat ~/out)"
  # 只看不改的也一样：它们会启动终端，运行 PATH 里的程序。
  for c in scan doctor clean "uninstall node@18"; do
    # shellcheck disable=SC2086
    sudo env HOME="$HOME" $CM $c > ~/out 2>&1; same "[用了 sudo] $c 也拒绝" 1 $?; has "[用了 sudo] $c 说明原因" '不要加 sudo' "$(cat ~/out)"
  done
  sudo env HOME="$HOME" $CM history >/dev/null 2>&1; same "[用了 sudo] 可以看记录" 0 $?
  same "[用了 sudo] 没有留下 root 的文件" "" "$(find "$HOME" -user root)"
}
lazy() {
  home lazy <<<'node() { unset -f node; . "$HOME/.nvm/nvm.sh"; node "$@"; }'
  has "[懒加载函数] 能诊断" SHELL_SHADOW "$($CM doctor --json 2>/dev/null)"
  apply && same "[懒加载函数] 默认版本取自 nvm 的设置" v20.20.2 "$(agent 'node -v')"
}
rejected() {
  # 每条命令之前都重置 PATH，接入语句必然无效，正好检验“校验不通过就全部还原”。
  home rejected <<<"$NVM"$'\ntrap "PATH=/usr/bin:/bin" DEBUG'; cp ~/.bashrc ~/.profile "$HOME/.local/"
  $CM rescue --apply > ~/out 2>&1; same "[校验不通过] 退出码" 1 $?
  has "[校验不通过] 说明已经还原" 改动已全部还原 "$(cat ~/out)"
  same "[校验不通过] 启动脚本一字不差" "" "$(for f in .bashrc .profile; do diff ~/.local/$f ~/$f; done; ls ~/.zshenv ~/.zprofile ~/.zshrc 2>/dev/null)"
  same "[校验不通过] 不留下改动记录" "" "$(ls ~/.codamend/journal)"
}
disk_full() {
  # /small 是 run.sh 挂的一块小盘。先量出总共要写多少，再让它在最后几步的不同位置写满。
  local orig=$REAL/case-full; mkdir "$orig"; export HOME=/small/home; ERR=$orig/err
  mkdir "$HOME" && ln -s "$REAL/.nvm" ~/.nvm; cp /etc/skel/.profile ~/; cat /etc/skel/.bashrc - > ~/.bashrc <<<"$NVM"$'\n. ~/.gone/env'
  cp ~/.bashrc ~/.profile "$orig/"
  changed() { for f in .bashrc .profile; do diff "$orig/$f" ~/$f; done; ls ~/.zshenv ~/.zprofile ~/.zshrc 2>/dev/null; }
  local need spare failed=0 worked=0 wrong=
  $CM rescue --apply > "$orig/out" 2>&1 || bad "[磁盘写满] 空间充足时救援：$(tail -3 "$orig/out")"
  need=$(du -sk "$HOME" | cut -f1); $CM undo > /dev/null; rm -rf ~/.codamend; need=$((need - $(du -sk "$HOME" | cut -f1)))
  for spare in -16 -4 0 4 16 48 72 80 96 128; do
    fallocate -l $(($(df -k --output=avail /small | tail -1) - need - spare))K ~/filler
    if $CM rescue --apply > "$orig/out" 2>&1; then
      worked=$((worked + 1)); [ "$(login 'node -v')" = v20.20.2 ] || wrong+="余量 $spare：报告成功但不可用；"
    else
      failed=$((failed + 1)); [ -z "$(changed)" ] || wrong+="余量 $spare：失败后启动脚本变了（$(tail -2 "$orig/out")）；"
    fi
    rm ~/filler; $CM undo --all > "$orig/undo" 2>&1
    [ -z "$(changed)" ] || wrong+="余量 $spare：撤销后仍有差异；"
    rm -rf ~/.codamend
  done
  same "[磁盘写满] 要么成功，要么一字不差" "" "$wrong"
  same "[磁盘写满] 两种结果都测到了" yes "$([ $failed -gt 0 ] && [ $worked -gt 0 ] && echo yes || echo "失败 $failed 次，成功 $worked 次")"
}
system_python() {
  sudo ln -sfn "$(ls -d "$REAL"/.pyenv/versions/3.10*)/bin/python3.10" /usr/bin/python3
  has "[系统 Python 被改指] 能诊断" SYSTEM_PYTHON "$(sudo -H $CM doctor --json 2>/dev/null)"
  sudo -H $CM rescue --apply > /tmp/sys 2>&1; same "[系统 Python 被改指] root 救援" 0 $?
  same "[系统 Python 被改指] 改回来了" python3.13 "$(readlink /usr/bin/python3)"
  no "[系统 Python 被改指] root 不登记普通用户的安装" "$REAL" "$(sudo cat /root/.codamend/state.json | /usr/bin/python3 -c 'import json, sys; s = json.load(sys.stdin); print(s["installs"], s["defaults"])')"
}

section 灾难现场
pids=()
for f in clobbered broken hidden_profile edited updating linked replaced_shell readonly_rc crashed by_sudo lazy corrupted lone_binary stepwise rejected disk_full; do
  ( $f; exit "$fails" ) & pids+=($!)
done
for p in "${pids[@]}"; do wait "$p"; fails=$((fails + $?)); done
# 会改动系统目录，单独放在最后。
system_python
finish
