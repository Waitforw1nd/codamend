#!/bin/bash
# 按各工具官网的写法安装，启动脚本由它们自己去改。
set -euo pipefail
# 见 lib.sh。
[ ! -e "$(dirname "$0")/../../Cargo.toml" ] || { echo "它会改动整台机器，不要直接运行，只给 Dockerfile 用" >&2; exit 1; }
cd ~
mkdir -p ~/work ~/.local/bin

# 会改 .bashrc 的安装脚本必须依次运行，顺序决定了谁在交互终端里说了算。
curl -fsSL https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.3/install.sh | bash >/dev/null
curl -fsSL https://fnm.vercel.app/install | bash >/dev/null
curl -fsSL https://astral.sh/uv/install.sh | sh >/dev/null 2>&1
curl -fsSL https://pyenv.run | bash >/dev/null 2>&1

pids=()
( . ~/.nvm/nvm.sh; nvm install 18 && nvm install 20 && nvm alias default 20
  nvm use 20 && npm i -g --silent cowsay@1.6.0 ) >/dev/null 2>&1 & pids+=($!)
( export PATH="$HOME/.local/share/fnm:$PATH"; fnm install 22 && fnm default 22 ) >/dev/null 2>&1 & pids+=($!)
( curl -fsSL -o /tmp/mf.sh https://github.com/conda-forge/miniforge/releases/latest/download/Miniforge3-Linux-x86_64.sh
  bash /tmp/mf.sh -b -p ~/miniforge3 && rm /tmp/mf.sh && ~/miniforge3/bin/conda create -yq -n ml python=3.11 ) >/dev/null 2>&1 & pids+=($!)
# 这份 JDK 的校验和核对过 Adoptium 的 GPG 签名。
( curl -fsSL -o /tmp/jdk.tgz https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17.0.21.1%2B2/OpenJDK17U-jdk_x64_linux_hotspot_17.0.21.1_2.tar.gz
  echo '0b0ac5eab6db6abaec68c9913bcddb31321e5da411c45073d520d9c125e6f7b4  /tmp/jdk.tgz' | sha256sum -c --quiet
  mkdir -p ~/jdk && tar xzf /tmp/jdk.tgz -C ~/jdk && rm /tmp/jdk.tgz ) & pids+=($!)
( ~/.local/bin/uv python install 3.12 3.10 ) >/dev/null 2>&1 & pids+=($!)
for p in "${pids[@]}"; do wait "$p"; done
rm -rf ~/.cache/uv ~/.npm ~/miniforge3/pkgs
