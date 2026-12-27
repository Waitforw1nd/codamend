#!/bin/bash
# 诊断和清理给出的办法，用户会照着做。这里就照着做一遍：问题要真的消失，也不能弄丢别的东西。
. "$(dirname "$0")/lib.sh"
REAL=$HOME

# 新建一个有 nvm 的家目录；.bashrc 从标准输入读。
home() {
  export HOME=$REAL/case-$1; ERR=$HOME/err
  mkdir -p "$HOME/.local/bin" && ln -s "$REAL/.nvm" "$HOME/.nvm"
  cp /etc/skel/.profile "$HOME/"; cat /etc/skel/.bashrc - > "$HOME/.bashrc"
}
# 某个问题的处理办法：command 能直接执行，advice 要由用户决定。没有这个问题时什么都不输出。
fix() {
  $CM doctor --json 2>/dev/null | /usr/bin/python3 -c '
import json, sys
for f in json.load(sys.stdin)["findings"]:
    if f["code"] == sys.argv[1]: print(f["fix"]["kind"], f["fix"].get("how", "")); break' "$1"
}
# 照做，然后确认问题消失。
follow() {
  how=$(fix "$1")
  case "$how" in "command "*) ;; *) bad "[$1] 应当有可以直接执行的命令，实际是 [$how]"; return 1 ;; esac
  login "${how#command }" >/dev/null || bad "[$1] 命令执行失败：${how#command }：$(tail -2 "$ERR")"
  same "[$1] 照做之后问题消失" "" "$(fix "$1")"
}

# 建议由用户决定做不做。决定做的话，照抄里面以 $2 开头的命令也要管用。
heed() {
  how=$(fix "$1")
  case "$how" in "advice "*"$2"*) ;; *) bad "[$1] 应当建议 [$2 …]，实际是 [$how]"; return 1 ;; esac
  login "$2${how#*"$2"}" >/dev/null || bad "[$1] 命令执行失败：$how：$(tail -2 "$ERR")"
  same "[$1] 照做之后问题消失" "" "$(fix "$1")"
}

section 照做诊断给出的命令
home crlf <<<"$NVM"; mkdir ~/dotfiles; sed 's/$/\r/' ~/.bashrc > ~/dotfiles/bashrc; ln -sf dotfiles/bashrc ~/.bashrc
follow RC_CRLF; same "[RC_CRLF] 配置仓库里的链接还是链接" dotfiles/bashrc "$(readlink ~/.bashrc)"
same "[RC_CRLF] 终端恢复正常" v20.20.2 "$(login 'node -v')"

home shadowed <<<"$NVM"; echo 'export FOO=1' > ~/.bash_profile
heed PROFILE_SHADOWED printf; same "[PROFILE_SHADOWED] 登录终端恢复正常" v20.20.2 "$(login 'node -v')"
home shadowed2 <<<"$NVM"; echo 'export FOO=1' > ~/.bash_profile; rm ~/.profile
heed PROFILE_SHADOWED printf; same "[PROFILE_SHADOWED] 没有 .profile 时也恢复正常" v20.20.2 "$(login 'node -v')"
home shadowed3 <<<"$NVM"; printf 'export PATH="$HOME/tools:$PATH"' > ~/.bash_profile; mkdir ~/tools; printf '#!/bin/sh\necho 在\n' > ~/tools/mytool; chmod +x ~/tools/mytool
heed PROFILE_SHADOWED printf; same "[PROFILE_SHADOWED] 最后一行没有换行符，原来的设置也没坏" "在 v20.20.2" "$(login 'mytool; node -v' | xargs)"
home mutual <<<"$NVM"; echo '[ -n "$PS1" ] && . ~/.bash_profile' >> ~/.bashrc; echo 'export FOO=1' > ~/.bash_profile
same "[PROFILE_SHADOWED] .bashrc 反过来加载它时不出这个主意，否则会没完没了" "" "$(fix PROFILE_SHADOWED)"

home prefix <<<"$NVM"; echo "prefix=$HOME/.npm-global" > ~/.npmrc
login true; has "[NPM_PREFIX] 之前每次打开终端都报错" incompatible "$(cat "$ERR")"
follow NPM_PREFIX; login true; no "[NPM_PREFIX] 终端不再报错" incompatible "$(cat "$ERR")"

# 1000100 是无根容器给里面的用户分配的编号，改掉它容器就启动不了。
home owned <<<"$NVM"; mkdir -p ~/.npm/_cacache ~/.local/share/containers; touch ~/.local/share/containers/{mine,layer}
ln -s /etc/hostname ~/.local/link; sudo chown -h root ~/.npm ~/.npm/_cacache ~/.local ~/.local/link ~/.local/share/containers/mine; sudo chown 1000100 ~/.local/share/containers/layer
follow ROOT_OWNED; same "[ROOT_OWNED] 没有属于 root 的了" "" "$(find ~/.npm ~/.local -user root)"
same "[ROOT_OWNED] 不碰其他用户号的文件" 1000100 "$(stat -c %u ~/.local/share/containers/layer)"
same "[ROOT_OWNED] 不顺着链接改到系统文件" root "$(stat -c %U /etc/hostname)"

home alternatives <<<"$NVM"; sudo mkdir -p /opt/gone/bin; printf '#!/bin/sh\n' | sudo tee /opt/gone/bin/java >/dev/null; sudo chmod 755 /opt/gone/bin/java
sudo update-alternatives --quiet --install /usr/bin/java java /opt/gone/bin/java 9999; sudo rm -r /opt/gone
follow ALTERNATIVES; has "[ALTERNATIVES] java 又能用了" 'version "21' "$(java -version 2>&1)"

home incomplete <<<"$NVM"; { sudo apt-get update -qq && sudo apt-get remove -yqq python3-pip python3-venv; } >/dev/null 2>&1 || bad "卸载 pip 和 venv 失败"
follow PYTHON_INCOMPLETE; has "[PYTHON_INCOMPLETE] pip 能用了" 'pip ' "$(login 'pip3 -V')"

# 用户把系统的 python3 改指到了自己想用的版本，apt 因此坏了。
home syspython <<<"$NVM"; sudo ln -sfn "$(echo "$REAL"/.pyenv/versions/3.10.*/bin/python3.10)" /usr/bin/python3
was=$(login 'python3 -V'); has "[SYSTEM_PYTHON] 终端里用的就是改指的那份" "Python 3.10" "$was"
how=$($CM doctor --json 2>/dev/null | /usr/bin/python3.13 -c '
import json, sys
print(*[f["fix"]["kind"] + " " + f["fix"].get("how", "") for f in json.load(sys.stdin)["findings"] if f["code"] == "SYSTEM_PYTHON"])')
has "[SYSTEM_PYTHON] 会换版本，由用户决定，并说明先救援" "advice 改回发行版自带的" "$how"; has "[SYSTEM_PYTHON] 说明顺序" 先救援 "$how"
$CM rescue --apply > /tmp/apply 2>&1 || bad "[SYSTEM_PYTHON] 救援失败：$(tail -5 /tmp/apply)"
login "$(sed -E 's/.*(sudo ln [^。]*)。.*/\1/' <<<"$how")" || bad "[SYSTEM_PYTHON] 命令执行失败"
same "[SYSTEM_PYTHON] 系统的改回来了" python3.13 "$(readlink /usr/bin/python3)"
same "[SYSTEM_PYTHON] 终端里的版本不变" "$was" "$(login 'python3 -V')"

section 坏掉的安装
# 旧家目录的备份里那份只剩半截，又留在 PATH 里。不在 PATH 里的，路径再像 nvm 也不会去运行，也就谈不上坏没坏。
home broken <<<"$NVM
export PATH=\"\$PATH:\$HOME/old-home/.nvm/versions/node/v18.20.8/bin\""; old=$HOME/old-home/.nvm/versions/node/v18.20.8
mkdir -p "$old/lib/node_modules/mytool" "$old/bin" "$old/include/node"; echo '{"version":"1.2.3"}' > "$old/lib/node_modules/mytool/package.json"
cp ~/.nvm/versions/node/v18.20.8/include/node/node_version.h "$old/include/node/"
head -c 200000 ~/.nvm/versions/node/v18.20.8/bin/node > "$old/bin/node"; chmod 755 "$old/bin/node"
doc=$($CM doctor 2>/dev/null)
has "能发现旧家目录里的那份坏了" '~/old-home/.nvm/versions/node/v18.20.8' "$(grep '装坏了' <<<"$doc")"
has "说明里面有自己装的包" mytool@1.2.3 "$doc"
no "不给会删错另一份的命令" 'nvm uninstall 18.20.8' "$doc"
case "$(fix INSTALL_BROKEN)" in "advice "*) ok "删东西的办法只作为建议" ;; *) bad "删东西的办法不能当成修复命令：$(fix INSTALL_BROKEN)" ;; esac

section 还没救援就先照诊断补装旧版本
export HOME=$REAL; ERR=$(mktemp)
now() { for s in login term; do for c in 'node -v' 'python3 -V'; do echo "$s $c → $($s "$c" | tail -1)"; done; done; }
was=$(now)
login "$CM install node@19" >/dev/null; login "$CM uninstall node@19" >/dev/null
same "没接入时，刚装的不算默认版本，不要了可以直接卸载" 0 $?
$CM doctor --json 2>/dev/null | /usr/bin/python3 -c '
import json, sys
for f in json.load(sys.stdin)["findings"]:
    if f["fix"]["kind"] == "command": print(f["fix"]["how"])' > /tmp/commands
no "能直接执行的命令里没有执行救援的：那要先给用户看方案" --apply "$(cat /tmp/commands)"
old=$(grep -m1 'install python@' /tmp/commands); has "失效的虚拟环境，说清要补装哪个版本" python@3.9 "$old"
login "$old" > /tmp/out; has "补装之后接着给出方案" 救援方案 "$(cat /tmp/out)"
mkdir -p ~/oldproj && echo 16 > ~/oldproj/.nvmrc; login "cd ~/oldproj && $CM install" > /tmp/out
has "老项目要的 Node 16 装好了" 16.20 "$(cat /tmp/out)"; no "不建议跳过方案直接执行" --apply "$(cat /tmp/out)"
changes() { $CM rescue 2>/dev/null | sed -n '/会变的版本/,/^$/p'; }
same "方案里终端的版本都不会换" "" "$(changes | grep 'SSH 登录\|新开终端 (bash)\|所有入口')"
$CM rescue --apply > /tmp/apply 2>&1 || { bad "救援失败：$(tail -5 /tmp/apply)"; finish; }
same "先补装再救援，默认版本还是原来的" "$was" "$(now)"
has "老项目用上了刚装的" v16.20 "$(login 'cd ~/oldproj && node -v')"
has "虚拟环境接回来了" "Python 3.9" "$(~/work/old/.venv/bin/python -V 2>&1)"
login "codamend uninstall python@3.9" >/dev/null; has "虚拟环境靠它启动，就不卸载，并说明是哪一个" '~/work/old/.venv' "$(cat "$ERR")"
has "虚拟环境还能用" "Python 3.9" "$(~/work/old/.venv/bin/python -V 2>&1)"

section 撤销之后换过版本，再救援时以现在用的为准
$CM undo --all >/dev/null 2>&1; same "撤销后回到原来的版本" "$was" "$(now)"
cp ~/.bashrc ~/bashrc.old; echo 'export PATH="$HOME/.nvm/versions/node/v20.20.2/bin:$PATH"' >> ~/.bashrc
same "用户自己换到了 20" v20.20.2 "$(login 'node -v')"
$CM rescue --apply > /tmp/apply 2>&1; same "救援沿用现在的，不是上次救援时记下的" v20.20.2 "$(login 'node -v')"
$CM undo --all >/dev/null 2>&1; $CM use node@18 >/dev/null
$CM clean --all >/dev/null 2>&1 && $CM undo >/dev/null; same "撤销一次合并" 0 $?
has "没接入时亲自选定的算数，并说明会换掉" "20.20.2 → 18.20.8" "$(changes)"
$CM rescue --apply > /tmp/apply 2>&1; has "救援后就是选定的版本" v18. "$(login 'node -v')"
$CM undo --all >/dev/null 2>&1; mv ~/bashrc.old ~/.bashrc; $CM rescue --apply > /tmp/apply 2>&1
same "换回去再救援，又是原来的版本" "$was" "$(now)"
# 看方案时给的选项，执行提示里都要有；照抄执行，得到的就是那份方案。
how=$(login 'codamend rescue --default "node@>=18 <19" --retire nvm,fnm' | sed -n 's/^执行：\(.*[^ ]\)  *随时可退.*/\1/p'); has "执行提示带着给过的选项" '--retire nvm,fnm' "$how"
sleep 1; login "$how" >/dev/null; same "照抄执行，就是那份方案" "v18.20.8 0" "$(login 'node -v') $(login 'type nvm' | grep -c function)"
login 'codamend undo' >/dev/null; same "撤销之后又是原来的版本" "$was" "$(now)"

section 救援之后才出现的运行时
# 登记表里没有 Go，机器上却有：等于救援之后才用别的办法装的。
/usr/bin/python3 - <<'PY'
import json, os
path = os.path.expanduser("~/.codamend/state.json"); state = json.load(open(path))
del state["defaults"]["go"]; state["installs"] = [i for i in state["installs"] if i["runtime"] != "go"]
json.dump(state, open(path, "w"))
PY
rm ~/.codamend/shims/go ~/.codamend/shims/gofmt; was=$(login 'go version')
login 'codamend install go@1.20' > /tmp/out; has "装好另一个版本" 1.20 "$(cat /tmp/out)"
same "go 还是原来那个" "$was" "$(login 'go version')"
mkdir -p ~/gopkg && echo 1.20 > ~/gopkg/.go-version; has "声明了的项目用刚装的" go1.20 "$(login 'cd ~/gopkg && go version')"

section 照做清理给出的命令
# 一份备份：版本与 nvm 里的完全相同，nvm 的命令分不清是哪一份。
mkdir -p ~/old-home/.nvm/versions/node && cp -a ~/.nvm/versions/node/v18.20.8 ~/old-home/.nvm/versions/node/
$CM scan >/dev/null 2>&1; $CM clean > /tmp/clean 2>&1
has "找到了备份里的那份" old-home/.nvm/versions/node/v18.20.8 "$(cat /tmp/clean)"
no "备份与正在用的同版本时，不给分不清的卸载命令" '运行：nvm uninstall 18.20.8' "$(cat /tmp/clean)"
versions() { for s in login agent term; do for c in 'node -v' 'python3 -V' 'java -version 2>&1' 'go version' 'cd ~/work/legacy && node -v' 'cd ~/work/data && python3 -V' '~/work/api/.venv/bin/python -V'; do echo "$s $c → $($s "$c" | head -1)"; done; done; }
before=$(versions)
# 取出每一条命令：可合并的、归别人管的、没人用的，去掉后面的说明。
{ sed -nE 's/ +会一并删掉：.*//; s/.*(可合并，原位留链接：|不需要就运行：)//p' /tmp/clean; idle < /tmp/clean; } | sort -u > /tmp/todo
sed 's/^/  照做：/' /tmp/todo; same "至少有两条命令" yes "$([ "$(wc -l < /tmp/todo)" -ge 2 ] && echo yes)"
# 照着做的可能是 AI 代理：没有终端可以回答问题，也没有加载过那些管理器。
while read -r c; do agent "$c" >/tmp/out || bad "执行失败：$c：$(tail -2 "$ERR")"; done < /tmp/todo
same "全部照做之后，各个终端、项目和虚拟环境的版本都不变" "$before" "$(versions)"
has "刚卸掉的版本，它的命令还没清理" python3.10 "$(ls ~/.codamend/shims)"
login 'codamend rescue --apply' >/tmp/out; same "这时马上再救援也能成功" 0 $?; [ -s /tmp/out ] || tail -5 "$ERR"
no "空的命令清理掉了" python3.10 "$(ls ~/.codamend/shims)"; same "版本仍然不变" "$before" "$(versions)"
same "备份还在" yes "$([ -x ~/old-home/.nvm/versions/node/v18.20.8/bin/node ] && echo yes)"
finish
