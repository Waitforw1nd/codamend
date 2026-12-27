#!/bin/bash
# 建议删东西之前，要看清楚谁在用。照着建议做完，别处的程序都还得能跑。
. "$(dirname "$0")/lib.sh"
N18=$(echo ~/.nvm/versions/node/v18*); V18=$(basename "$N18"); V18=${V18#v}; J17=$(echo ~/jdk/jdk-17*)
clean() { login 'codamend clean' > /tmp/clean; [ -s /tmp/clean ] || bad "清理没有输出：$(cat "$ERR")"; }
rm -r ~/work/legacy ~/work/data ~/work/missing # 声明了 18、3.12 和 16 的项目
$CM rescue --apply > /tmp/apply 2>&1 || { cat /tmp/apply; exit 1; }

section 扫描之后才出现的使用者
rm -r ~/work/api; login 'codamend scan' >/dev/null
clean; has "3.12 现在确实没人用" 'uv python uninstall 3.12' "$(idle < /tmp/clean)"
mkdir ~/newproj; login 'cd ~/newproj && uv venv -q -p 3.12 .venv'; has "新建一个虚拟环境" 'Python 3.12' "$(~/newproj/.venv/bin/python -V)"
clean; no "清理时重新看过，不再建议卸载它" 'uv python uninstall 3.12' "$(cat /tmp/clean)"

section 合并之后，保留的那份就有人用了
has "建议合并项目自带的那份" 'codamend clean ~/work/shop/.tools/node' "$(cat /tmp/clean)"
no "合并要靠 nvm 的那份，就不同时建议卸载它" "nvm uninstall $V18" "$(cat /tmp/clean)"
login 'codamend clean ~/work/shop/.tools/node' > /tmp/out; has "合并时提醒" 别单独卸载它 "$(cat /tmp/out)"
login 'codamend clean --purge --yes' >/dev/null
clean; no "不再建议卸载它" "nvm uninstall $V18" "$(cat /tmp/clean)"
login "codamend uninstall node@$V18" >/dev/null; has "点名卸载也会说明谁在用" '~/work/shop/.tools/node（指向它的链接）' "$(cat "$ERR")"
same "项目自带的那份照常可用" "v$V18" "$(~/work/shop/.tools/node/bin/node -v)"
login 'codamend install node@16' >/dev/null; mkdir -p ~/app; cp -r ~/.codamend/installs/node/16* ~/app/node
login 'codamend clean ~/app/node && codamend clean --purge --yes && codamend uninstall node@16' >/dev/null; same "自己下载的，有链接指着也不卸载" 1 $?
has "链接还能用" v16 "$(~/app/node/bin/node -v)"; rm ~/app/node
login 'codamend uninstall node@16' >/dev/null; same "链接去掉之后可以卸载" 0 $?
rm ~/work/shop/.tools/node

section 写死了路径的各种地方
clean; has "都去掉之后，18 又没人用了" "nvm uninstall $V18" "$(idle < /tmp/clean)"
sudo ln -s "$N18/bin/node" /usr/local/bin/svc-node
sudo mkdir -p /etc/cron.d; echo "*/5 * * * * dev $N18/bin/node /srv/job.js" | sudo tee /etc/cron.d/job >/dev/null
mkdir -p ~/.config/systemd/user ~/.config/Code/User ~/.cursor ~/.claude ~/work/shop/.vscode ~/.config/JetBrains/WebStorm2026.1/options
printf '[Service]\nExecStart=%%h/.nvm/versions/node/v%s/bin/node srv.js\n' "$V18" > ~/.config/systemd/user/srv.service
printf '#!%s/bin/node\nconsole.log(1)\n' "$N18" > ~/.local/bin/mytool; chmod +x ~/.local/bin/mytool
echo "{\"mcpServers\":{\"x\":{\"command\":\"$N18/bin/npx\"}}}" > ~/.claude.json
echo '{"mcpServers":{"x":{"command":"${userHome}/.nvm/versions/node/v'"$V18"'/bin/npx"}}}' > ~/.cursor/mcp.json
echo '{"eslint.runtime":"~/.nvm/versions/node/v'"$V18"'/bin/node"}' > ~/.config/Code/User/settings.json
echo '{"runtimeExecutable":"${env:HOME}/.nvm/versions/node/v'"$V18"'/bin/node"}' > ~/work/shop/.vscode/launch.json
echo '<node path="$USER_HOME$/.nvm/versions/node/v'"$V18"'/bin/node"/>' > ~/.config/JetBrains/WebStorm2026.1/options/node.xml
printf 'alias n18="$HOME/.nvm/versions/node/v%s/bin/node"\n# 旧的 %s\n' "$V18" "$N18" >> ~/.zshrc
# 照各家工具自己的写法：相对链接、配置仓库里的单元、别名文件、转义过的引号。
(cd ~ && ln -s ".nvm/versions/node/v$V18" node18); mkdir -p ~/dotfiles ~/.bashrc.d ~/.config/nvim ~/.local/share/jupyter/kernels/js
printf '[Service]\nExecStart=%s/bin/node bot.js\n' "$N18" > ~/dotfiles/bot.service; cp ~/dotfiles/bot.service ~/dotfiles/web.service; ln -s ~/dotfiles/bot.service ~/.config/systemd/user/bot.service; sudo ln -s ~/dotfiles/web.service /etc/systemd/system/web.service
echo "alias n18='$N18/bin/node'" | tee ~/.bash_aliases > ~/.bashrc.d/node.sh; printf '#!/bin/sh\nexec %s/bin/node "$@"\n' "$N18" | sudo tee /usr/local/bin/report >/dev/null; sudo chmod 755 /usr/local/bin/report
printf '{"tasks":{"cmd":"bash -c \\"%s/bin/node build.js\\""}}\n' "$N18" > ~/work/shop/.vscode/tasks.json; printf '{"scripts":{"build":"%s/bin/node build.js"}}\n' "$N18" > ~/work/shop/package.json
printf '{"argv":["%s/bin/node","kernel.js"]}\n' "$N18" > ~/.local/share/jupyter/kernels/js/kernel.json; echo "vim.g.coc_node_path = '$N18/bin/node'" > ~/.config/nvim/init.lua; echo "let g:coc_node_path = '$N18/bin/node'" > ~/.vimrc
echo "# $N18/bin/node" > ~/.npmrc # 注释不算
login "codamend uninstall node@$V18" >/dev/null; users=$(cat "$ERR")
for f in /usr/local/bin/svc-node /etc/cron.d/job '~/.config/systemd/user/srv.service' '~/.local/bin/mytool' '~/.claude.json' '~/.cursor/mcp.json' \
  '~/.config/Code/User/settings.json' '~/work/shop/.vscode/launch.json' '~/.config/JetBrains/WebStorm2026.1/options/node.xml' '~/.zshrc' \
  '~/node18' '~/.config/systemd/user/bot.service' /etc/systemd/system/web.service '~/.bash_aliases' '~/.bashrc.d/node.sh' /usr/local/bin/report '~/work/shop/.vscode/tasks.json' '~/work/shop/package.json' \
  '~/.local/share/jupyter/kernels/js/kernel.json' '~/.config/nvim/init.lua' '~/.vimrc'; do has "$f" "  $f（" "$users"; done
no "写在注释里的不算" .npmrc "$users"; has "链接指向的配置文件里写着它" '~/.config/systemd/user/bot.service（里面写着它的路径）' "$users"
clean; no "清理也不建议卸载" "nvm uninstall $V18" "$(cat /tmp/clean)"
sudo rm /usr/local/bin/svc-node /etc/cron.d/job /etc/systemd/system/web.service /usr/local/bin/report; echo '{}' > ~/work/shop/package.json
rm -r ~/node18 ~/dotfiles ~/.bash_aliases ~/.bashrc.d ~/.config/nvim ~/.vimrc ~/.local/share/jupyter; rm -r ~/.config/systemd ~/.local/bin/mytool ~/.claude.json ~/.cursor ~/.config/Code ~/work/shop/.vscode ~/.config/JetBrains ~/.zshrc ~/.npmrc

section 看不到的入口
# 打开终端就进 tmux：没有真的终端时，tmux 会报错退出。
printf '#!/bin/sh\n[ -t 0 ] || { echo "open terminal failed: not a terminal" >&2; exit 1; }\n' | sudo tee /usr/local/bin/tmux >/dev/null; sudo chmod 755 /usr/local/bin/tmux
cp ~/.bashrc /tmp/bashrc; $CM undo --all >/dev/null 2>&1; cat /etc/skel/.bashrc - > ~/.bashrc <<'X'
export NVM_DIR="$HOME/.nvm"
[ -s "$NVM_DIR/nvm.sh" ] && \. "$NVM_DIR/nvm.sh"
[ -z "$TMUX" ] && exec tmux new-session -A -s main
X
has "终端里自动进 tmux 时，看得到里面用的版本" v20.20.2 "$($CM doctor 2>/dev/null | grep -A3 不同入口下的版本; fresh TMUX=x bash -ic 'node -v' 2>/dev/null)"
same "两个入口都看到了" 2 "$($CM doctor 2>/dev/null | sed -n '/不同入口下的版本/,/^$/p' | grep -c '20.20.2')"
no "正在用的不建议卸载" 'nvm uninstall 20.20.2' "$($CM clean 2>/dev/null)"
sed -i 's/^\[ -z "$TMUX.*/read -r answer < \/dev\/zero/' ~/.bashrc
$CM clean > /tmp/clean 2>/dev/null; has "实在看不到时直说" 看不到 "$(cat /tmp/clean)"; no "也就不说哪些没人用" 没有发现谁在用 "$(cat /tmp/clean)"
has "救援方案里也说明" '看不到' "$($CM rescue 2>/dev/null)"
cp /tmp/bashrc ~/.bashrc; sudo rm /usr/local/bin/tmux; $CM rescue --apply >/tmp/apply 2>&1 || bad "重新救援：$(tail -5 /tmp/apply)"

section 看着一样、其实不能合并的副本
mkdir -p ~/work/spring/.jdk ~/srv; P=~/work/spring/.jdk/jdk-17; cp -a "$J17" $P
sed -i 's/^http.nonProxyHosts=.*/&\nhttps.proxyHost=proxy.corp.example/' $P/conf/net.properties
clean; has "改过代理设置的 JDK 要保留" conf/net.properties "$(grep -A3 'work/spring/.jdk' /tmp/clean)"
sudo cp -a ~/.nvm/versions/node/v20* /srv/node; sudo rm -rf /srv/node/lib/node_modules/cowsay /srv/node/bin/cow*; sudo chown -R dev: /srv/node
clean; has "家目录之外的可能是服务在用，换成通往家目录的链接就进不去了" 系统服务 "$(grep -A3 '/srv/node' /tmp/clean)"
login 'codamend clean --all' >/dev/null; same "全部合并时也不碰它们" "directory directory" "$(stat -c %F $P /srv/node | xargs)"
sudo rm -r /srv/node; rm -r $P

section "下载在模块缓存里的 Go"
login 'codamend install go@1.24' >/dev/null; v=$(ls ~/.codamend/installs/go | grep '^1.24'); t=~/go/pkg/mod/golang.org/toolchain@v0.0.1-go$v.linux-amd64
mkdir -p "$(dirname "$t")"; mv ~/.codamend/installs/go/"$v" "$t"; login "codamend use go@$v" >/dev/null; has "换到它" "go$v" "$(login 'go version')"
clean; no "不建议连它一起清掉" 'go clean -modcache' "$(cat /tmp/clean)"; has "说明原因" 先别清空 "$(cat /tmp/clean)"

section 临时目录写满
was=$($CM doctor --json 2>/dev/null | /usr/bin/python3 -c 'import json,sys; print([(s["scene"], {k: v["version"] for k, v in s["tools"].items()}) for s in json.load(sys.stdin)["scenes"]])')
export TMPDIR=/small; dd if=/dev/zero of=/small/fill bs=64k 2>/dev/null
now=$($CM doctor --json 2>/dev/null | /usr/bin/python3 -c 'import json,sys; print([(s["scene"], {k: v["version"] for k, v in s["tools"].items()}) for s in json.load(sys.stdin)["scenes"]])')
same "诊断结果不受影响" "$was" "$now"
dd if=/dev/zero of=/dev/shm/fill bs=64k 2>/dev/null
$CM clean >/dev/null 2>/tmp/err; same "哪里都写不了时不硬来" 1 $?; has "并说明原因" 没有地方写临时文件 "$(cat /tmp/err)"
$CM ls >/dev/null; same "不需要临时文件的命令照常" 0 $?
finish
