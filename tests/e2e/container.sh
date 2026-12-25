#!/bin/bash
# 开发容器（VS Code Dev Containers、Codespaces、自建镜像）：PATH 由镜像给出，不写在任何启动脚本里。
CONTAINER=1; . "$(dirname "$0")/lib.sh"
P=/usr/local/python/current/bin:/usr/local/share/nvm/current/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
if [ "${1:-}" != case ]; then
  # 照官方的 python 和 node feature 布置；系统里另有 apt 的 python3。
  sudo mkdir -p /usr/local/python /usr/local/share/nvm/versions; sudo cp -r ~/.local/share/uv/python/cpython-3.12.*-linux* /usr/local/python/3.12; sudo cp -r ~/.pyenv/versions/3.10.* /usr/local/python/3.10; sudo ln -s 3.12 /usr/local/python/current
  sudo cp -r ~/.nvm/versions/node /usr/local/share/nvm/versions/; sudo cp ~/.nvm/nvm.sh /usr/local/share/nvm/; sudo ln -s versions/node/v18.20.8 /usr/local/share/nvm/current; sudo chmod 700 ~
  cp /etc/profile /tmp/profile; code=0
  for kind in docker devcontainer; do
    # Dev Containers 会把 /etc/profile 改成沿用外面给的 PATH，直接 docker run 的不会。
    [ $kind = docker ] || sudo sed -i -E 's/((^|\s)PATH=)([^\$]*)$/\1\${PATH:-\3}/g' /etc/profile
    sudo useradd -m -s /bin/bash "$kind"; echo "$kind ALL=(ALL) NOPASSWD: ALL" | sudo tee "/etc/sudoers.d/$kind" >/dev/null
    into() { sudo -u "$kind" env -i HOME="/home/$kind" USER="$kind" LANG=C.UTF-8 TERM=xterm NVM_DIR=/usr/local/share/nvm PATH=$P CM="$CM" "$@"; }
    into bash "$0" case; code=$((code + $?))
    # docker exec 一条命令直接运行。经过 bash 的，等到 codamend 启动，环境已经被启动脚本改过，3.10 其实只有终端里用。
    into bash -c 'echo "export PATH=/usr/local/python/3.10/bin:\$PATH" >> ~/.bashrc; echo "export JAVA_HOME=/usr/lib/jvm/gone" >> ~/.profile'
    fails=0; section "$kind 的容器：用一条命令运行"
    plan() { sed -n '/默认版本/,/启动脚本/p' <<<"$1"; }
    want=$(plan "$(into "$CM" rescue 2>/dev/null)"); has "直接运行，看得到终端和代理不一样" "→ 3.10" "$want"
    same "经过 bash -ic，方案一样" "$want" "$(plan "$(into bash -ic "$CM rescue" 2>/dev/null)")"
    same "经过 bash -c，方案一样" "$want" "$(plan "$(into bash -c "$CM rescue" 2>/dev/null)")"
    for how in -lc -lic; do
      got=$(into bash $how "$CM rescue" 2>/dev/null)
      if [ $kind = docker ]; then has "经过 bash $how，登录脚本重设了 PATH，要说看不到终端" "看不到 直接在容器里打开的终端" "$got"
      else same "经过 bash $how，方案一样" "$want" "$(plan "$got")"; fi
    done
    # distrobox 把宿主机的环境整个带进来：里面有 SHLVL，家目录又是同一个，看上去就像被启动脚本改过。
    [ $kind = docker ] || has "distrobox 里，带进来的 PATH 对每个入口都有效" "各个入口现有的版本都不变" \
      "$(into env SHLVL=1 CONTAINER_ID=box PATH="/usr/local/python/3.10/bin:$P" bash -c '"$CM" rescue; true' 2>/dev/null)"
    got=$(into bash -lic "$CM rescue --apply" 2>/dev/null | sed -n '/救援完成/,$p'); has "救援完成" "核对命令" "$got"
    [ $kind = devcontainer ] || no "看不到的入口，救援之后也不能说成看过了" "新开终端" "$got"
    q='python3 -V; node -v'; all() { for how in -c -ic -lic -lc; do echo "$how $(into bash $how "$q" 2>/dev/null </dev/null | xargs)"; done; }
    was=$(all); into bash -lic 'codamend rescue --apply' >/dev/null 2>&1; same "再救援一次，每个入口都不变" "$was" "$(all)"
    into "$CM" undo --all >/dev/null 2>&1; code=$((code + fails))
  done
  fails=$code; finish
fi
cd ~; q='python3 -V; node -v'
# 直接在容器里开的终端、VS Code 的登录终端、直接执行命令、AI 代理。
show() { echo "终端 $(bash -ic "$q" 2>/dev/null </dev/null | xargs)"; echo "命令 $(bash -c "$q" | xargs)"; }
ways() { show; echo "登录终端 $(bash -lic "$q" 2>/dev/null </dev/null | xargs)"; echo "代理 $(bash -lc "$q" 2>/dev/null | xargs)"; }
section "$USER 的容器"
was=$(ways); has "终端用的是镜像给的那份" "Python 3.12" "$(show | head -1)"; now=$(show); $CM rescue > ~/plan 2>/dev/null
case "$USER" in
  devcontainer) has "每个入口都沿用镜像给的" "各个入口现有的版本都不变" "$(cat ~/plan)" ;;
  *) has "登录 shell 会重设 PATH，换版本的要说" "→ 3.12" "$(sed -n '/会变的版本/,/^$/p' ~/plan)" ;;
esac
apply; same "救援之后终端和命令都不变" "$now" "$(show)"
same "各个入口一致" 1 "$(ways | cut -d' ' -f2- | sort -u | wc -l)"
$CM undo --all >/dev/null 2>&1; same "撤销之后回到原样" "$was" "$(ways)"
exit "$fails"
