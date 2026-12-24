#!/bin/sh
# 在 Alpine 容器里构建静态链接的发布版，产物不依赖目标机器的 glibc 版本。
# 用法：scripts/build-static.sh        产物：dist/codamend-linux-<架构>
set -eu
cd "$(dirname "$0")/.."
mkdir -p target/static/registry dist
docker run --rm --cpus "${CPUS:-4}" --memory "${MEMORY:-3g}" \
  -v "$PWD:/src:ro" -v "$PWD/target/static:/target" -v "$PWD/target/static/registry:/usr/local/cargo/registry" \
  -e CARGO_TARGET_DIR=/target -w /src rust:1-alpine \
  sh -c "apk add -q --no-cache musl-dev gcc && cargo build --release --locked -j ${CPUS:-4}"
out="dist/codamend-linux-$(uname -m | sed 's/x86_64/x64/; s/aarch64/arm64/')"
cp target/static/release/codamend "$out"
(cd dist && sha256sum "$(basename "$out")" > "$(basename "$out").sha256")
ls -l "$out"
