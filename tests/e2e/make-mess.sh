#!/bin/bash
set -euo pipefail
# 见 lib.sh。
[ ! -e "$(dirname "$0")/../../Cargo.toml" ] || { echo "它会改动整台机器，不要直接运行，只给 Dockerfile 用" >&2; exit 1; }
cd ~
# uv 装的 Python 3.X 所在目录
py() { dirname "$(dirname "$(readlink -f ~/.local/bin/python3."$1")")"; }

# pyenv 里的 3.10：独立构建版可以整体复制，省去半小时编译。
mkdir -p ~/.pyenv/versions
src=$(py 10)
v310=$(basename "$src" | sed -E 's/cpython-([0-9.]+)-.*/\1/')
cp -r "$src" ~/.pyenv/versions/"$v310"
~/.local/bin/uv python uninstall -q 3.10
~/.pyenv/bin/pyenv rehash

cat >> ~/.bashrc <<'EOF'

# pyenv
export PYENV_ROOT="$HOME/.pyenv"
[[ -d $PYENV_ROOT/bin ]] && export PATH="$PYENV_ROOT/bin:$PATH"
eval "$(pyenv init - bash)"

# java
export JAVA_HOME=/usr/lib/jvm/java-11-openjdk-amd64
export PATH=$JAVA_HOME/bin:$PATH
export PATH=$PATH:/usr/local/go/bin
export GOROOT=/usr/lib/go-1.19
export PATH=$PATH:/usr/local/go/bin
export PATH="/home/dev/node-v16.20.0-linux-x64/bin:$PATH"
. "$HOME/.cargo/env"
eval "$(rbenv init - bash)"
EOF
~/miniforge3/bin/conda init bash >/dev/null
echo 'export PATH="/opt/old-tool/bin:$PATH"' >> ~/.profile

# 失效的虚拟环境：建它的那份 Python 3.12 后来被删了，里面装的包还在。
cp -r "$(py 12)" ~/python-old
mkdir -p ~/work/api && ~/python-old/bin/python3.12 -m venv ~/work/api/.venv
~/work/api/.venv/bin/pip install -q --disable-pip-version-check six cowsay==6.1
ln -s ~/work/api/.venv/bin/cowsay ~/.local/bin/pycow
rm -rf ~/python-old
# 小版本漂移的环境：没有对应的 3.9 可接，只能报告。
mkdir -p ~/work/old/.venv/{bin,lib/python3.9/site-packages}
printf 'home = /usr/bin\nversion = 3.9.2\n' > ~/work/old/.venv/pyvenv.cfg
echo "VIRTUAL_ENV=\"$HOME/work/old/.venv\"" > ~/work/old/.venv/bin/activate
ln -s /usr/bin/python3 ~/work/old/.venv/bin/python

ln -s ~/node-v16.20.0-linux-x64/bin/yarn ~/.local/bin/yarn
# 某个项目自己带了一整套 Node。
mkdir -p ~/work/shop/.tools && cp -r ~/.nvm/versions/node/v18.* ~/work/shop/.tools/node && echo '{}' > ~/work/shop/package.json

# 各种声明了版本的项目。
mkdir -p ~/work/{legacy,advice,spring,missing,data}
echo 18 > ~/work/legacy/.nvmrc
echo '{"engines":{"node":"14.x"}}' > ~/work/advice/package.json
echo '<project><properties><java.version>17</java.version></properties></project>' > ~/work/spring/pom.xml
echo 16 > ~/work/missing/.nvmrc
echo 3.12 > ~/work/data/.python-version
printf '#!/bin/sh\nexec "$JAVA_HOME/bin/java" -version\n' > ~/work/spring/gradlew && chmod +x ~/work/spring/gradlew
