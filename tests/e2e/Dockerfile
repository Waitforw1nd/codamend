# 一台真实的“乱机器”：各家版本管理器都用官方安装脚本装上，再按常见方式弄坏。
FROM debian:trixie-slim AS tools
RUN apt-get update -q && apt-get install -yq --no-install-recommends \
      bash ca-certificates curl git zip unzip xz-utils procps python3 python3-venv \
      openjdk-21-jdk-headless maven zsh fish sudo >/dev/null \
 && useradd -m -s /bin/bash dev && echo 'dev ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/dev \
 && curl -fsSL https://go.dev/dl/go1.22.12.linux-amd64.tar.gz | tar xz -C /usr/local
USER dev
ENV USER=dev LANG=C.UTF-8
WORKDIR /home/dev

# 互不依赖的下载并行进行；任何一个失败都让构建失败。
COPY --chown=dev install-tools.sh /tmp/
RUN bash /tmp/install-tools.sh

FROM tools
COPY --chown=dev make-mess.sh /tmp/
RUN bash /tmp/make-mess.sh
