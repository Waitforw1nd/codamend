# 装好四种运行时的 Homebrew。下载量大，单独成层，改测试脚本时不用重装。
FROM ghcr.io/homebrew/brew:latest
ENV USER=linuxbrew HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ENV_HINTS=1 HOMEBREW_NO_ANALYTICS=1
RUN brew install -q node@22 python@3.13 openjdk@21 go && brew link -q --force --overwrite node@22 openjdk@21
