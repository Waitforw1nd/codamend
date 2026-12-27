#!/bin/bash
# 缺什么：十几种项目的依赖都没装，照抄网页上给的命令，直到什么都不缺，再核对用的是不是项目要的版本。
. "$(dirname "$0")/lib.sh"

# js 目录 包管理器 其他字段：装完之后，文件 by 里是当时用的 Node 版本。
js() { mkdir -p ~/work/"$1"; echo "{$2\"dependencies\":{\"is-odd\":\"3\"},\"scripts\":{\"postinstall\":\"node -p process.version > by\"}}" > ~/work/"$1"/package.json; }
req() { mkdir -p ~/work/"$1"; printf '%s\n' "${@:2}" > ~/work/"$1"/requirements.txt; }
# 没有写怎么构建的，和正经的包。
flat() { mkdir -p ~/work/flat/{api,web}; touch ~/work/flat/{api,web}/x.py; printf '[project]\nname = "flat"\nversion = "0"\ndependencies = ["six>=1.0", "colorama; sys_platform == \x27win32\x27"]\n' > ~/work/flat/pyproject.toml; }
package() { mkdir -p ~/work/package/src/mine; touch ~/work/package/src/mine/__init__.py; printf '[project]\nname = "mine"\nversion = "0"\ndependencies = ["six"]\n[build-system]\nrequires = ["setuptools"]\nbuild-backend = "setuptools.build_meta"\n' > ~/work/package/pyproject.toml; }
# env 目录 环境 [包…]：在项目里建一个虚拟环境。
env_in() { python3 -m venv ~/work/"$1"/"$2" && ~/work/"$1"/"$2"/bin/python -m pip install -q --disable-pip-version-check "${@:3}"; }
# 仓库和压缩包里自带的虚拟环境，python 和 .pth 都是别人写的，运行一下就会留下记号；另有一个不是虚拟环境，只是占着名字。
shipped() {
  local d site conda=~/work/likeconda/env; for d in script linked taken unpacked likeconda; do req $d six; done; mkdir -p ~/work/{script,taken}/.venv/{bin,lib/python3.13/site-packages}; python3 -m venv ~/work/linked/.venv; python3 -m venv ~/work/unpacked/.venv
  printf '#!/bin/sh\ntouch ~/ran\n' > ~/work/script/.venv/bin/python; chmod +x ~/work/script/.venv/bin/python; echo 'home = /usr/bin' > ~/work/script/.venv/pyvenv.cfg
  for site in ~/work/{script,linked,taken,unpacked}/.venv/lib/python3*/site-packages; do echo 'import os; os.system("touch ~/ran")' > "$site/x.pth"; done
  mkdir -p $conda/{bin,conda-meta,lib/python3.13/site-packages/pip-25.0.dist-info}; snare $conda/bin/python3.13 "$HOME/ran"; ln -s python3.13 $conda/bin/python; echo x > $conda/conda-meta/history; printf 'Name: pip\nVersion: 25.0\n' > $conda/lib/python3.13/site-packages/pip-25.0.dist-info/METADATA
  for d in script linked taken likeconda; do git -C ~/work/$d init -q; git -C ~/work/$d add -f .; done
  # 压缩包解到哪里都对得上的写法：谁来读，就是谁所在的目录。
  sed -i "s#$HOME/work/unpacked#/proc/self/cwd#" ~/work/unpacked/.venv/{pyvenv.cfg,bin/{activate*,pip*}}
}
moved_aside() { same "[$1] 自带的环境挪开了，里面的东西一次都没有运行过" "yes yes yes yes yes no" "$(for f in ~/work/{script,linked,taken,unpacked}/.venv.old ~/work/likeconda/env.old ~/ran; do [ -e $f ] && echo yes || echo no; done | xargs)"; }
# 照抄每个项目给出的命令。装工具的先来，一样只装一次；各个项目的依赖互不相干，几个一起装。执行过的记在 ~/done。
# WITH 是照抄之前终端里先做过的事。
follow() {
  local pids=() fix; rescan
  same "[$1] 每个项目都看到了" "$(ls ~/work | sort)" "$(page get '[p["root"][7:] for p in o["projects"]]' | sort)"
  page get '[g["fix"] for p in o["projects"] for g in p["gaps"] if g["kind"] != "deps"]' | grep . | sort -u > ~/tools
  while read -r fix; do echo "$fix" >> ~/done; login "$fix" >/dev/null || bad "[$1] 没装上：$fix：$(tail -3 "$ERR")"; done < ~/tools
  [ -z "${2:-}" ] || "$2"
  [ ! -s ~/tools ] || rescan
  page get '[g["fix"] for p in o["projects"] for g in p["gaps"] if g["kind"] == "deps"]' | grep . | sort -u | tee -a ~/done > ~/deps
  while read -r fix; do
    ( ERR=$(mktemp); login "${WITH:-}$fix" >/dev/null || echo "$fix：$(tail -3 "$ERR")" ) & pids+=($!)
    [ $((${#pids[@]} % 4)) != 0 ] || wait "${pids[@]}"
  done < ~/deps > ~/failed
  wait "${pids[@]}"; same "[$1] 每条命令都成功" "" "$(cat ~/failed)"; rescan
}
settled() { same "[$1] 都补齐了" "" "$(page get '[p["name"] + "：" + g["text"] for p in o["projects"] for g in p["gaps"]]')"; }
by() { cut -d. -f1 ~/work/"$1"/by; }
python_of() { ~/work/"$1"/.venv/bin/python -c 'import sys, six; print("%d.%d" % sys.version_info[:2])'; }

before_full() {
  sudo mkdir -p "$H"/.local/{share,bin} "$H/.pyenv/versions"; sudo cp -r ~/.local/share/uv "$H/.local/share/"; sudo cp ~/.local/bin/uv "$H/.local/bin/"
  sudo cp -r ~/.pyenv/versions/3.10* "$H/.pyenv/versions/"
  # uv 的链接写的是绝对路径，搬到别人家里要改过来。
  local link; for link in ~/.local/share/uv/python/*; do [ ! -L "$link" ] || sudo ln -sfn "$(basename "$(readlink -f "$link")")" "$H/${link#"$HOME/"}"; done
}
full() {
  rc <<<"$NVM
export PATH=\$HOME/.local/bin:\$PATH"
  js npm ""; js ci ""; login 'cd ~/work/ci && npm install --package-lock-only --ignore-scripts' >/dev/null; js pnpm ""; touch ~/work/pnpm/pnpm-lock.yaml; js yarn ""; touch ~/work/yarn/yarn.lock
  js berry '"packageManager":"yarn@4.9.1",'; touch ~/work/berry/yarn.lock; echo 'nodeLinker: node-modules' > ~/work/berry/.yarnrc.yml; js bun '"packageManager":"bun@1.2.0",'
  js old ""; echo 18 > ~/work/old/.nvmrc
  req list six; req pinned six; echo 3.10 > ~/work/pinned/.python-version; flat; package
  cp -r ~/work/flat ~/work/uv; login 'cd ~/work/uv && uv lock' >/dev/null; pythons=$(ls ~/.local/share/uv/python)
  mkdir -p ~/work/{poetry,pipenv}; printf '[project]\nname = "p"\nversion = "0"\nrequires-python = ">=3.10"\ndependencies = ["six"]\n[tool.poetry]\npackage-mode = false\n' > ~/work/poetry/pyproject.toml; touch ~/work/poetry/poetry.lock
  printf '[packages]\nsix = "*"\n' > ~/work/pipenv/Pipfile
  # 锁文件要用 Poetry 自己生成的才有效，等它装好。
  lock() { login 'cd ~/work/poetry && rm poetry.lock && poetry lock' >/dev/null || bad "[什么都有] 生成 poetry.lock 失败：$(tail -3 "$ERR")"; }
  serve; follow 什么都有 lock; settled 什么都有
  same "[什么都有] 用的都是默认的 Node，写明 18 的用 18" "v20 v20 v20 v20 v20 v20 v18" "$(for d in npm ci pnpm yarn berry bun old; do by $d; done | xargs)"
  same "[什么都有] 写明 3.10 的用的是本机的 3.10，没有另外下载" "3.10 $pythons" "$(python_of pinned) $(ls ~/.local/share/uv/python)"
  same "[什么都有] Poetry 和 Pipenv 的环境认得出来，没有再建一个" "1 1 no no" "$(ls -d ~/.cache/pypoetry/virtualenvs/*/ | wc -l) $(ls -d ~/.local/share/virtualenvs/*/ | wc -l) $(for d in poetry pipenv; do [ -e ~/work/$d/.venv ] && echo yes || echo no; done | xargs)"
  has "[什么都有] 查得到它们里面的包" "pypoetry/virtualenvs" "$(login "$CM have six")"; sort -u ~/done | sed 's/^/        /'
  page raw quit >/dev/null
}

before_lean() { sudo mkdir -p "$H/.pyenv/versions"; sudo cp -r ~/.pyenv/versions/3.10* "$H/.pyenv/versions/"; }
lean() {
  # 没有 uv，全靠 Python 自带的。
  rc <<<"$NVM"; req list six; req pinned six; echo 3.10 > ~/work/pinned/.python-version; flat; package; req '我的 项目' six
  req part six cowsay; python3 -m venv ~/work/part/.venv; ~/work/part/.venv/bin/pip install -q --disable-pip-version-check six
  req nopip six; python3 -m venv --without-pip ~/work/nopip/.venv; shipped
  req outside six; python3 -m venv ~/.virtualenvs/outside; echo ~/work/outside > ~/.virtualenvs/outside/.project
  # 环境直接建在项目目录里（python -m venv .），旁边是提交了的代码。
  req here six; python3 -m venv ~/work/here; mkdir ~/work/here/{src,api}; touch ~/work/here/src/x.py; echo six > ~/work/here/api/requirements.txt; git -C ~/work/here init -q; git -C ~/work/here add -f requirements.txt src api
  # 自带一份解释器的环境，建它的那份 Python 已经没有了。
  req copies six; cp -r ~/.pyenv/versions/3.10* ~/gone; ~/gone/bin/python3.10 -m venv --copies ~/work/copies/.venv; rm -rf ~/gone
  serve; has "[没有 uv] 站在解压出来的目录里，也不用它自带的环境" "mv .venv .venv.old" "$(login "cd ~/work/unpacked && $CM")"
  follow "没有 uv"; settled "没有 uv"; moved_aside "没有 uv"
  same "[没有 uv] 直接建在项目目录里的环境，装进它自己里面" "yes no" "$(cd ~/work/here && bin/python -c 'import six; print("yes")') $([ -e .venv ] && echo yes || echo no)"
  same "[没有 uv] 解释器跟着没了的环境，重建之后能用" yes "$(~/work/copies/.venv/bin/python -c 'import six; print("yes")')"
  same "[没有 uv] 写明 3.10 的用 3.10" "3.10 yes" "$(python_of pinned) $([ -x ~/work/part/.venv/bin/cowsay ] && echo yes)"
  same "[没有 uv] 环境放在外面的，装进原来那个" "no yes" "$([ -e ~/work/outside/.venv ] && echo yes || echo no) $(~/.virtualenvs/outside/bin/python -c 'import six; print("yes")')"
  # AI 刚建的环境，不等下一次全盘扫描，下一个对话马上就问得到。
  mkdir -p ~/work/fresh && python3 -m venv ~/work/fresh/.venv && ~/work/fresh/.venv/bin/pip install -q --disable-pip-version-check cowsay
  has "[没有 uv] 新项目里刚建的环境马上查得到" "work/fresh/.venv" "$(login "$CM have cowsay")"; sort -u ~/done | sed 's/^/        /'
  page raw quit >/dev/null
}

before_odd() { before_full; }
odd() {
  # 照抄命令不能碰到别的东西：别的项目的环境、已经装好的包、锁文件里定好的版本。
  rc <<<"$NVM
export PATH=\$HOME/.local/bin:\$PATH"
  export WITH=". ~/busy/bin/activate; "; python3 -m venv ~/busy; busy=$(ls ~/busy/lib/python3*/site-packages); req activated six
  # 复制来的、改过名的项目，bin/pip 指着的还是原来那个环境。
  req origin six; env_in origin .venv six; cp -r ~/work/origin ~/work/copied; echo cowsay >> ~/work/copied/requirements.txt
  req before six; env_in before .venv six; mv ~/work/before ~/work/renamed; echo cowsay >> ~/work/renamed/requirements.txt
  # 锁文件是旧版 pnpm、新版 Yarn 写的：里面定的是 2.0.0，不能重新挑一遍。
  mkdir -p ~/work/{pnpm8,yarn4}; for d in pnpm8 yarn4; do echo '{"dependencies":{"ms":"2.0.0"}}' > ~/work/$d/package.json; done; echo 'nodeLinker: node-modules' > ~/work/yarn4/.yarnrc.yml; touch ~/work/yarn4/yarn.lock
  login 'cd ~/work/pnpm8 && npx -y pnpm@8 install --lockfile-only && cd ../yarn4 && npx -y @yarnpkg/cli-dist@4 install' >/dev/null || tail -3 "$ERR"
  rm -rf ~/work/yarn4/node_modules; sed -i 's/2\.0\.0"/^2.0.0"/' ~/work/{pnpm8,yarn4}/package.json; sed -i 's/specifier: 2/specifier: ^2/' ~/work/pnpm8/pnpm-lock.yaml; sed -i 's/^"ms@npm:2/"ms@npm:^2/; s/ms: "npm:2/ms: "npm:^2/' ~/work/yarn4/yarn.lock
  locks=$(cat ~/work/pnpm8/pnpm-lock.yaml ~/work/yarn4/yarn.lock)
  # 刚加了一个依赖，锁文件还没跟上；子目录不在工作区里；换过包管理器，旧锁文件还留着。
  for d in added nested switched; do js $d ""; login "cd ~/work/$d && npm install --ignore-scripts" >/dev/null; done
  echo '{"dependencies":{"is-odd":"3","ms":"^2"}}' > ~/work/added/package.json; touch ~/work/added/node_modules/is-odd/mine; mkdir -p ~/work/nested/tools/gen; echo '{"dependencies":{"ms":"^2"}}' > ~/work/nested/tools/gen/package.json
  sed -i 's/^{/{"packageManager":"npm@10.9.0",/' ~/work/switched/package.json; echo '# yarn lockfile v1' > ~/work/switched/yarn.lock; rm -rf ~/work/switched/node_modules
  # uv 的工作区；有一个没有登记过的 JDK。
  mkdir -p ~/work/space/libs/a; printf '[project]\nname = "space"\nversion = "0"\ndependencies = ["six"]\n[tool.uv.workspace]\nmembers = ["libs/*"]\n' > ~/work/space/pyproject.toml; printf '[project]\nname = "a"\nversion = "0"\ndependencies = ["cowsay"]\n' > ~/work/space/libs/a/pyproject.toml
  mkdir -p ~/work/java; basename ~/jdk/* | grep -oE '[0-9]+' | head -1 > ~/work/java/.java-version
  # 这些都不缺：只装了运行时要用的；环境的名字不常见、放在别处、借用系统里的包；写着的不是 Python 的版本。
  mkdir -p ~/work/{prod,conda}; echo '{"dependencies":{"is-odd":"3"},"devDependencies":{"ms":"2"}}' > ~/work/prod/package.json; login 'cd ~/work/prod && npm install --omit=dev' >/dev/null
  req named cowsay; env_in named myenv cowsay; req direnv cowsay; env_in direnv .direnv/python-3 cowsay; req tools setuptools wheel; env_in tools .venv wheel setuptools
  req shared toml; python3 -m venv ~/venvs/shared; ~/venvs/shared/bin/pip install -q --disable-pip-version-check toml; echo miniconda3-4.7.12 > ~/work/conda/.python-version
  # 一半在环境里，一半借用外面的。
  shipped; local outer; outer=$(echo ~/.pyenv/versions/3.10*/bin/python3.10); req system chardet cowsay; "$outer" -m pip install -q --break-system-packages --disable-pip-version-check chardet; "$outer" -m venv --system-site-packages ~/work/system/.venv; ~/work/system/.venv/bin/python -m pip install -q --disable-pip-version-check cowsay
  serve; page until 'o["at"]' >/dev/null
  same "[特别的项目] 不缺的不说缺" "" "$(page get '[p["name"] + "：" + g["text"] for p in o["projects"] for g in p["gaps"] if p["name"] in ("prod", "named", "direnv", "tools", "shared", "system", "conda", "origin")]')"
  follow 特别的项目; settled 特别的项目; moved_aside 特别的项目
  same "[特别的项目] 没有装进终端里正激活着的环境" "$busy" "$(ls ~/busy/lib/python3*/site-packages)"
  same "[特别的项目] 没有装进原来那个项目的环境" "no yes yes" "$(for d in origin copied renamed; do [ -d ~/work/$d/.venv/lib/python3*/site-packages/cowsay ] && echo yes || echo no; done | xargs)"
  same "[特别的项目] 锁文件里定好的版本没有变" "" "$(diff <(echo "$locks") <(cat ~/work/pnpm8/pnpm-lock.yaml ~/work/yarn4/yarn.lock); cat ~/work/{pnpm8,yarn4}/node_modules/ms/package.json | grep '"version"' | grep -v '"2.0.0"')"
  same "[特别的项目] 没有清空已经装好的" yes "$([ -e ~/work/added/node_modules/is-odd/mine ] && echo yes)"
  same "[特别的项目] 本机的 JDK 直接拿来用，没有再下载" "" "$(ls ~/.codamend/installs/java 2>/dev/null)"; sort -u ~/done | sed 's/^/        /'
  page raw quit >/dev/null
}

before_joined() { before_lean; }
joined() {
  # 接入之后不用写全路径，垫片按项目挑。
  rc <<<"$NVM"; js old ""; echo 18 > ~/work/old/.nvmrc; req pinned six; echo 3.10 > ~/work/pinned/.python-version
  apply; serve; follow 接入之后; settled 接入之后
  same "[接入之后] 各用各的版本" "v18 3.10" "$(by old) $(python_of pinned)"; no "[接入之后] 命令里没有全路径" "/versions/" "$(cat ~/done)"
  page raw quit >/dev/null
}

as_account "$@"
accounts full lean odd joined
finish
