#!/bin/sh
# 在 Alpine 容器里构建静态链接的发布版，产物不依赖目标机器的 glibc 版本。
# 用法：scripts/build-static.sh [x64|arm64]   不写就构建本机的架构。产物：dist/codamend-linux-<架构>
set -eu
cd "$(dirname "$0")/.."
here=$(uname -m)
case "${1:-$here}" in
  x64 | x86_64) cpu=x86_64 name=x64 ;;
  arm64 | aarch64) cpu=aarch64 name=arm64 ;;
  *) echo "不认识的架构：$1" >&2; exit 1 ;;
esac
setup="apk add -q --no-cache musl-dev gcc" where=release flags=
if [ "$cpu" != "$here" ]; then
  # 交叉编译：C 代码用 clang，链接用 Rust 自带的 lld，不需要目标平台的工具链。
  target=$cpu-unknown-linux-musl id=${cpu}_unknown_linux_musl
  linker=CARGO_TARGET_$(echo "$id" | tr a-z A-Z)_LINKER
  setup="$setup clang lld llvm && rustup -q target add $target && export CC_$id=clang AR_$id=llvm-ar $linker=rust-lld"
  where=$target/release flags="--target $target"
fi
mkdir -p target/static/registry dist
docker run --rm --cpus "${CPUS:-4}" --memory "${MEMORY:-3g}" \
  -v "$PWD:/src:ro" -v "$PWD/target/static:/target" -v "$PWD/target/static/registry:/usr/local/cargo/registry" \
  -e CARGO_TARGET_DIR=/target -w /src rust:1-alpine \
  sh -c "$setup && cargo build --release --locked -j ${CPUS:-4} $flags"
out=dist/codamend-linux-$name
cp "target/static/$where/codamend" "$out"
(cd dist && sha256sum "$(basename "$out")" > "$(basename "$out").sha256")
ls -l "$out"
