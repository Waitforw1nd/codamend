# Read-only + isolated temp probe for Windows tool cache paths, env overrides, and clean commands
# 红线自拦：不在一次性环境中（或检测到本地开发机工作区 e:\codamend）立即拒绝运行
if (($env:GITHUB_ACTIONS -ne 'true' -and $env:CODAMEND_DISPOSABLE -ne '1') -or (Test-Path -LiteralPath 'e:\codamend')) {
    [Console]::Error.WriteLine('REFUSING TO RUN: probe-caches.ps1 may download tools to temp. Disposable CI VM only!')
    exit 1
}

$ErrorActionPreference = 'Continue'

Write-Host "================ 1. BASE ENV ================"
@('USERPROFILE','LOCALAPPDATA','APPDATA','TEMP','TMP','ProgramData','GOPATH','GOCACHE','GOMODCACHE','CONDA','CARGO_HOME','GRADLE_USER_HOME','MAVEN_OPTS','NVM_HOME','NVM_SYMLINK') | ForEach-Object {
    Write-Host "$_ = $([Environment]::GetEnvironmentVariable($_))"
}

function Run-Probe($title, [scriptblock]$sb) {
    Write-Host "`n================ $title ================"
    try {
        & $sb
    } catch {
        Write-Host "ERROR: $_"
    }
}

Run-Probe "2. NPM & NODE-GYP" {
    if (Get-Command npm -ErrorAction SilentlyContinue) {
        Write-Host "npm version: $(npm --version)"
        Write-Host "npm default cache: $(npm config get cache)"
        Write-Host "npm default prefix: $(npm config get prefix)"
        $custom = "$env:TEMP\codamend-probe-npm-cache"
        $old = $env:NPM_CONFIG_CACHE
        $env:NPM_CONFIG_CACHE = $custom
        Write-Host "npm with NPM_CONFIG_CACHE: $(npm config get cache)"
        $env:NPM_CONFIG_CACHE = $old
    }
    if (Get-Command node -ErrorAction SilentlyContinue) {
        # Check node-gyp default devDir (uses env-paths('node-gyp', {suffix: ''}) or similar in node-gyp)
        npx --yes node-gyp --version 2>&1 | ForEach-Object { Write-Host "node-gyp ver: $_" }
        $gypOut = npx --yes node-gyp list 2>&1
        Write-Host "node-gyp list output: $gypOut"
        # Check where node-gyp created or looks for devDir in LocalAppData
        Get-ChildItem -LiteralPath $env:LOCALAPPDATA -Force -ErrorAction SilentlyContinue | Where-Object { $_.Name -match 'node-gyp|npm' } | ForEach-Object {
            Write-Host "LocalAppData match: $($_.FullName)"
            Get-ChildItem -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue | Select-Object -First 10 | ForEach-Object { Write-Host "  child: $($_.Name)" }
        }
    }
}

Run-Probe "3. PNPM (Same-drive vs Cross-drive & Env Overrides)" {
    $pnpmCmd = if (Get-Command pnpm -ErrorAction SilentlyContinue) { 'pnpm' } else { $null }
    if (-not $pnpmCmd -and (Get-Command corepack -ErrorAction SilentlyContinue)) {
        Write-Host "pnpm not directly on PATH, querying via npx pnpm..."
    }
    Push-Location C:\
    if ($pnpmCmd) {
        Write-Host "pnpm version: $(pnpm --version)"
        Write-Host "pnpm store path on C:\ : $(pnpm store path)"
    } else {
        Write-Host "npx pnpm store path on C:\ : $(npx --yes pnpm store path 2>&1)"
    }
    Pop-Location

    if (Test-Path D:\) {
        Push-Location D:\
        if ($pnpmCmd) {
            Write-Host "pnpm store path on D:\ : $(pnpm store path)"
        } else {
            Write-Host "npx pnpm store path on D:\ : $(npx --yes pnpm store path 2>&1)"
        }
        Pop-Location
    }

    Push-Location C:\
    $oldStore = $env:NPM_CONFIG_STORE_DIR
    $env:NPM_CONFIG_STORE_DIR = "$env:TEMP\custom-pnpm-store"
    if ($pnpmCmd) {
        Write-Host "pnpm with NPM_CONFIG_STORE_DIR: $(pnpm store path)"
    } else {
        Write-Host "npx pnpm with NPM_CONFIG_STORE_DIR: $(npx --yes pnpm store path 2>&1)"
    }
    $env:NPM_CONFIG_STORE_DIR = $oldStore
    Pop-Location
}

Run-Probe "4. YARN 1.x (Classic) & YARN Berry (2/3/4)" {
    if (Get-Command yarn -ErrorAction SilentlyContinue) {
        Write-Host "yarn version: $(yarn --version)"
        Write-Host "yarn cache dir: $(yarn cache dir)"
        $oldY = $env:YARN_CACHE_FOLDER
        $env:YARN_CACHE_FOLDER = "$env:TEMP\custom-yarn1-cache"
        Write-Host "yarn 1.x with YARN_CACHE_FOLDER: $(yarn cache dir)"
        $env:YARN_CACHE_FOLDER = $oldY
    }
    # Test Yarn Berry in an isolated temp folder
    $ybDir = Join-Path $env:TEMP "codamend-probe-yarn-berry"
    New-Item -ItemType Directory -Path $ybDir -Force | Out-Null
    Push-Location $ybDir
    '{"name":"yb-test","packageManager":"yarn@4.6.0"}' | Set-Content -Path "$ybDir\package.json" -Encoding UTF8
    if (Get-Command corepack -ErrorAction SilentlyContinue) {
        $cpYarn = Join-Path $ybDir "bin"
        New-Item -ItemType Directory -Path $cpYarn -Force | Out-Null
        corepack enable --install-directory $cpYarn 2>&1 | Out-Null
        if (Test-Path "$cpYarn\yarn.cmd") {
            Write-Host "Yarn Berry version: $(& "$cpYarn\yarn.cmd" --version 2>&1)"
            Write-Host "Yarn Berry enableGlobalCache: $(& "$cpYarn\yarn.cmd" config get enableGlobalCache 2>&1)"
            Write-Host "Yarn Berry globalFolder: $(& "$cpYarn\yarn.cmd" config get globalFolder 2>&1)"
            Write-Host "Yarn Berry cacheFolder: $(& "$cpYarn\yarn.cmd" config get cacheFolder 2>&1)"
            $env:YARN_GLOBAL_FOLDER = "$env:TEMP\custom-yarn-berry-global"
            Write-Host "Yarn Berry globalFolder with YARN_GLOBAL_FOLDER: $(& "$cpYarn\yarn.cmd" config get globalFolder 2>&1)"
            Remove-Item Env:YARN_GLOBAL_FOLDER -ErrorAction SilentlyContinue
        }
    }
    Pop-Location
    Remove-Item -LiteralPath $ybDir -Recurse -Force -ErrorAction SilentlyContinue
}

Run-Probe "5. BUN" {
    if (-not (Get-Command bun -ErrorAction SilentlyContinue)) {
        Write-Host "bun not preinstalled, installing to isolated temp dir..."
        $env:BUN_INSTALL = Join-Path $env:TEMP "codamend-probe-bun"
        irm https://bun.sh/install.ps1 | iex 2>&1 | Out-Null
        $bunExe = Join-Path $env:BUN_INSTALL "bin\bun.exe"
        Remove-Item Env:BUN_INSTALL -ErrorAction SilentlyContinue
    } else {
        $bunExe = (Get-Command bun).Source
    }
    if ($bunExe -and (Test-Path $bunExe)) {
        Write-Host "bun version: $(& $bunExe --version)"
        Write-Host "bun default pm cache: $(& $bunExe pm cache)"
        $env:BUN_INSTALL_CACHE_DIR = "$env:TEMP\custom-bun-cache"
        Write-Host "bun with BUN_INSTALL_CACHE_DIR: $(& $bunExe pm cache)"
        Remove-Item Env:BUN_INSTALL_CACHE_DIR -ErrorAction SilentlyContinue
    }
}

Run-Probe "6. PIP, UV, POETRY" {
    if (Get-Command pip -ErrorAction SilentlyContinue) {
        Write-Host "pip version: $(pip --version)"
        Write-Host "pip default cache dir: $(pip cache dir)"
        $env:PIP_CACHE_DIR = "$env:TEMP\custom-pip-cache"
        Write-Host "pip with PIP_CACHE_DIR: $(pip cache dir)"
        Remove-Item Env:PIP_CACHE_DIR -ErrorAction SilentlyContinue
    }
    if (Get-Command uv -ErrorAction SilentlyContinue) {
        Write-Host "uv version: $(uv --version)"
        Write-Host "uv default cache dir: $(uv cache dir)"
        $env:UV_CACHE_DIR = "$env:TEMP\custom-uv-cache"
        Write-Host "uv with UV_CACHE_DIR: $(uv cache dir)"
        Remove-Item Env:UV_CACHE_DIR -ErrorAction SilentlyContinue
    }
    if (Get-Command poetry -ErrorAction SilentlyContinue) {
        Write-Host "poetry version: $(poetry --version)"
        Write-Host "poetry default cache-dir: $(poetry config cache-dir)"
    } elseif (Get-Command pipx -ErrorAction SilentlyContinue) {
        Write-Host "poetry via pipx run: $(pipx run poetry config cache-dir 2>&1)"
    }
}

Run-Probe "7. CONDA" {
    $condaCandidates = @(
        $(if ($env:CONDA) { "$env:CONDA\Scripts\conda.exe" }),
        "C:\Miniconda\Scripts\conda.exe",
        "$env:USERPROFILE\miniconda3\Scripts\conda.exe",
        "$env:USERPROFILE\miniforge3\Scripts\conda.exe",
        "$env:ProgramData\miniconda3\Scripts\conda.exe"
    ) | Where-Object { $_ -and (Test-Path $_) }
    $condaExe = if (Get-Command conda -ErrorAction SilentlyContinue) { (Get-Command conda).Source } elseif ($condaCandidates) { $condaCandidates[0] } else { $null }
    if ($condaExe) {
        Write-Host "conda exe: $condaExe"
        $info = & $condaExe info --json | ConvertFrom-Json
        Write-Host "conda version: $($info.conda_version)"
        Write-Host "conda root_prefix: $($info.root_prefix)"
        Write-Host "conda pkgs_dirs:"
        $info.pkgs_dirs | ForEach-Object { Write-Host "  - $_" }
        $env:CONDA_PKGS_DIRS = "$env:TEMP\custom-conda-pkgs"
        $info2 = & $condaExe info --json | ConvertFrom-Json
        Write-Host "conda pkgs_dirs with CONDA_PKGS_DIRS:"
        $info2.pkgs_dirs | ForEach-Object { Write-Host "  - $_" }
        Remove-Item Env:CONDA_PKGS_DIRS -ErrorAction SilentlyContinue
    } else {
        Write-Host "conda not found"
    }
}

Run-Probe "8. GO" {
    if (Get-Command go -ErrorAction SilentlyContinue) {
        Write-Host "go version: $(go version)"
        $oldGopath = $env:GOPATH
        Remove-Item Env:GOPATH -ErrorAction SilentlyContinue
        Write-Host "go env (default without GOPATH env): $(go env GOCACHE GOMODCACHE GOPATH GOENV)"
        $env:GOPATH = $oldGopath
        Write-Host "go env (runner original env): $(go env GOCACHE GOMODCACHE GOPATH GOENV)"
    }
}

Run-Probe "9. CARGO, GRADLE, MAVEN, NVM-WINDOWS" {
    if (Get-Command cargo -ErrorAction SilentlyContinue) {
        Write-Host "cargo version: $(cargo --version)"
        Write-Host "default .cargo exists: $(Test-Path "$env:USERPROFILE\.cargo")"
    }
    if (Get-Command gradle -ErrorAction SilentlyContinue) {
        Write-Host "gradle version: $(gradle --version | Select-String 'Gradle ')"
        Write-Host "default .gradle exists: $(Test-Path "$env:USERPROFILE\.gradle")"
    }
    if (Get-Command mvn -ErrorAction SilentlyContinue) {
        Write-Host "mvn version: $(mvn --version | Select-Object -First 1)"
        Write-Host "mvn localRepository: $(mvn help:evaluate -Dexpression=settings.localRepository -q -DforceStdout 2>$null)"
    }
    if (Get-Command nvm -ErrorAction SilentlyContinue) {
        Write-Host "nvm version: $(nvm version)"
        Write-Host "nvm root: $(nvm root)"
        if ($env:NVM_HOME -and (Test-Path $env:NVM_HOME)) {
            Write-Host "NVM_HOME contents:"
            Get-ChildItem -LiteralPath $env:NVM_HOME -Force | ForEach-Object { Write-Host "  $($_.Mode) $($_.Name)" }
        }
    }
}
