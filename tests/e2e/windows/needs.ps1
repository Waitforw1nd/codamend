#Requires -Version 5.1
# Windows 端到端测试：缺什么（含空格、中文、[v1]、单引号路径下的十余种项目零漏扫与原样照抄补缺）。
. "$PSScriptRoot\lib.ps1"
if (-not $script:CodamendDisposableVerified) { exit 1 }

$cm = Get-CodamendBin
Write-Host "待测二进制：$cm"

$regBefore = Get-EnvRegistrySnapshot
$runId = [guid]::NewGuid().ToString('N').Substring(0, 8)

# 顶层工作目录不在 Temp 下（全盘扫描跳过 AppData\Local\Temp），子路径同时含中文、空格、[v1] 方括号与单引号
$outerRoot = Join-Path $env:USERPROFILE "codamend-e2e-needs-$runId"
$workBase = Join-Path $outerRoot "我的 项目 [v1] O'Reilly"
$cmHome = Join-Path $env:TEMP "codamend-home-needs-$runId"

# 记录新建在用户集中虚拟环境目录里的测试目录，结束后彻底清理
$createdExternalDirs = New-Object System.Collections.Generic.List[string]
$server = $null

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)

function Write-LiteralText([string]$FilePath, [string]$Content) {
    $parent = [System.IO.Path]::GetDirectoryName($FilePath)
    if (-not [System.IO.Directory]::Exists($parent)) {
        [void][System.IO.Directory]::CreateDirectory($parent)
    }
    [System.IO.File]::WriteAllText($FilePath, $Content, $utf8NoBom)
}

# 与 src/needs.rs 的 poetry_mark 一致：对规范化路径 UTF-8 字节算 SHA-256，取前 6 字节做 8 字符 base64url
function Get-PoetryPathMark([string]$ProjectDir) {
    $alphabet = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_'
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hash = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($ProjectDir))
    } finally {
        $sha.Dispose()
    }
    [uint64]$bits = 0
    for ($i = 0; $i -lt 6; $i++) {
        $bits = ($bits -shl 8) -bor ([uint64]$hash[$i])
    }
    $chars = New-Object char[] 8
    for ($i = 0; $i -lt 8; $i++) {
        $shift = 42 - (6 * $i)
        $idx = [int](($bits -shr $shift) -band 63)
        $chars[$i] = $alphabet[$idx]
    }
    return (-join $chars)
}

try {
    [void][System.IO.Directory]::CreateDirectory($workBase)
    [void][System.IO.Directory]::CreateDirectory($cmHome)
    $baseEnv = @{ 'CODAMEND_HOME' = $cmHome; 'NO_COLOR' = '1' }

    Write-Section '先盘点本机已有运行时版本，挑出默认版本与非默认版本供项目锁定测试'
    $initScan = Invoke-CodamendJson -Bin $cm -Arguments @('scan', '--quick', '--json') -ExtraEnv $baseEnv
    $usableInstalls = @($initScan.Data.installs | Where-Object { $_.health.state -eq 'ok' })

    $activeProbe = Invoke-FreshPowerShell -UseRegistryBaseline -Command @'
$m = [ordered]@{}
foreach ($c in @('node', 'python', 'java', 'go')) {
    $h = @(cmd.exe /d /c "where.exe $c 2>nul" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) -and $_ -notmatch '(?i)\\WindowsApps\\' }) | Select-Object -First 1
    $m[$c] = $h
}
$m | ConvertTo-Json -Compress
'@
    $activeExes = $activeProbe.StdOut.Trim() | ConvertFrom-Json

    $defaultPyExe = [string]$activeExes.python
    if ([string]::IsNullOrWhiteSpace($defaultPyExe)) {
        $firstPy = $usableInstalls | Where-Object { $_.runtime -eq 'python' } | Select-Object -First 1
        if ($null -eq $firstPy) { throw '测试环境未安装任何可用的 Python' }
        $defaultPyExe = [string]$firstPy.exe
    }
    $defaultPyVerOut = (& $defaultPyExe -c "import sys; print('%d.%d' % sys.version_info[:2])").Trim()

    # 寻找另一份次版本不同的可用 Python（例如 hostedtoolcache 中的 3.10 / 3.11）
    $altPyMinor = $defaultPyVerOut
    foreach ($pi in ($usableInstalls | Where-Object { $_.runtime -eq 'python' })) {
        $parts = ([string]$pi.version) -split '\.'
        if ($parts.Count -ge 2) {
            $candMinor = "$($parts[0]).$($parts[1])"
            if ($candMinor -ne $defaultPyVerOut) {
                $altPyMinor = $candMinor
                break
            }
        }
    }

    $defaultNodeExe = [string]$activeExes.node
    if ([string]::IsNullOrWhiteSpace($defaultNodeExe)) {
        $firstNode = $usableInstalls | Where-Object { $_.runtime -eq 'node' } | Select-Object -First 1
        if ($null -eq $firstNode) { throw '测试环境未安装任何可用的 Node.js' }
        $defaultNodeExe = [string]$firstNode.exe
    }
    $defaultNodeMajor = ((& $defaultNodeExe -p "process.versions.node.split('.')[0]").Trim())

    # 寻找另一份主版本不同的可用 Node（例如 hostedtoolcache 中的 18 / 22）
    $altNodeMajor = $defaultNodeMajor
    foreach ($ni in ($usableInstalls | Where-Object { $_.runtime -eq 'node' })) {
        $maj = (([string]$ni.version) -split '\.')[0]
        if ($maj -ne $defaultNodeMajor -and $maj -match '^\d+$') {
            $altNodeMajor = $maj
            break
        }
    }

    $anyJava = $usableInstalls | Where-Object { $_.runtime -eq 'java' } | Select-Object -First 1
    $javaMajor = if ($null -ne $anyJava) { (([string]$anyJava.version) -split '\.')[0] } else { '17' }

    $anyGo = $usableInstalls | Where-Object { $_.runtime -eq 'go' } | Select-Object -First 1
    $goMinor = if ($null -ne $anyGo) {
        $gp = ([string]$anyGo.version) -split '\.'
        "$($gp[0]).$($gp[1])"
    } else { '1.21' }

    Write-Host "  默认 Python=$defaultPyVerOut (备选锁定=$altPyMinor)；默认 Node=$defaultNodeMajor (备选锁定=$altNodeMajor)；Java=$javaMajor；Go=$goMinor"

    Write-Section '创建外层干扰虚拟环境（模拟用户从已激活别的 .venv 的终端里照抄命令）'
    $outerBusyVenv = Join-Path $outerRoot 'busy-active-venv'
    & $defaultPyExe -m venv $outerBusyVenv
    if ($LASTEXITCODE -ne 0) { throw '创建外层干扰虚拟环境失败' }
    $busySiteDir = Join-Path $outerBusyVenv 'Lib\site-packages'
    $busyBeforeEntries = @(Get-ChildItem -LiteralPath $busySiteDir | Select-Object -ExpandProperty Name | Sort-Object) -join ','

    Write-Section '在含空格、中文、[v1]、单引号的路径下摆上 16 个测试项目'
    $expectedProjects = New-Object System.Collections.Generic.List[string]
    $sentinelFile = Join-Path $cmHome 'needs-canary-ran.log'

    # 项目 1：只有 requirements.txt 且带 >=,< 范围约束（验证零漏扫且绝不触发 cmd.exe >2 重定向垃圾文件）
    $pReqRange = Join-Path $workBase '01-req-range'
    Write-LiteralText (Join-Path $pReqRange 'requirements.txt') "six>=1,<2`r`nidna>=3.0,<4`r`n"
    $expectedProjects.Add($pReqRange)

    # 项目 2：无 build-system 的平铺 pyproject.toml（含 >=,< 与非 Windows 条件依赖过滤）
    $pPyFlat = Join-Path $workBase '02-pyproj-flat'
    Write-LiteralText (Join-Path $pPyFlat 'app\main.py') "import six`r`n"
    Write-LiteralText (Join-Path $pPyFlat 'pyproject.toml') @"
[project]
name = "flat-demo"
version = "0.1.0"
dependencies = [
  "six>=1,<2",
  "uvloop>=0.19; sys_platform == 'linux'"
]
"@
    $expectedProjects.Add($pPyFlat)

    # 项目 3：带 build-system 的标准可构建 Python 包 pyproject.toml
    $pPyPkg = Join-Path $workBase '03-pyproj-pkg'
    Write-LiteralText (Join-Path $pPyPkg 'src\mypkg\__init__.py') "__version__ = '0.1.0'`r`n"
    Write-LiteralText (Join-Path $pPyPkg 'pyproject.toml') @"
[project]
name = "mypkg"
version = "0.1.0"
dependencies = ["six>=1.15"]

[build-system]
requires = ["setuptools"]
build-backend = "setuptools.build_meta"
"@
    $expectedProjects.Add($pPyPkg)

    # 项目 4：.python-version 指定特定 Python 次版本
    $pPyPinned = Join-Path $workBase '04-py-pinned'
    Write-LiteralText (Join-Path $pPyPinned '.python-version') "$altPyMinor`r`n"
    Write-LiteralText (Join-Path $pPyPinned 'requirements.txt') "six`r`n"
    $expectedProjects.Add($pPyPinned)

    # 项目 5：已有 .venv 且装了一半依赖（已有 six，缺 idna，保留已有包内标记文件）
    $pPyPart = Join-Path $workBase '05-py-partial'
    Write-LiteralText (Join-Path $pPyPart 'requirements.txt') "six`r`nidna`r`n"
    & $defaultPyExe -m venv (Join-Path $pPyPart '.venv')
    & (Join-Path $pPyPart '.venv\Scripts\python.exe') -m pip install -q --disable-pip-version-check six
    $partMarker = Join-Path $pPyPart '.venv\Lib\site-packages\keep-existing.txt'
    Write-LiteralText $partMarker 'keep'
    $expectedProjects.Add($pPyPart)

    # 项目 6 & 7：整个目录复制来的项目（.venv 里记录的还是原项目路径，补装新包不能装回原项目）
    $pPyOrigin = Join-Path $workBase '06-py-origin'
    Write-LiteralText (Join-Path $pPyOrigin 'requirements.txt') "six`r`n"
    & $defaultPyExe -m venv (Join-Path $pPyOrigin '.venv')
    & (Join-Path $pPyOrigin '.venv\Scripts\python.exe') -m pip install -q --disable-pip-version-check six
    $expectedProjects.Add($pPyOrigin)

    $pPyCopied = Join-Path $workBase '07-py-copied'
    Copy-DirectoryLiteral -SourceDir $pPyOrigin -DestDir $pPyCopied
    Write-LiteralText (Join-Path $pPyCopied 'requirements.txt') "six`r`nidna`r`n"
    $expectedProjects.Add($pPyCopied)

    # 项目 8：Poetry 集中虚拟环境已存在且装齐依赖（应识别出已有环境，不报缺、不新建 .venv）
    $pPoetry = Join-Path $workBase '08-poetry-central'
    [void][System.IO.Directory]::CreateDirectory($pPoetry)
    $realPoetryProj = (Get-Item -LiteralPath $pPoetry -Force).FullName
    $poetryMark = Get-PoetryPathMark -ProjectDir $realPoetryProj
    $poetryVenvsBase = Join-Path $env:LOCALAPPDATA 'pypoetry\Cache\virtualenvs'
    $poetryEnvDir = Join-Path $poetryVenvsBase "08-poetry-central-${poetryMark}-py${defaultPyVerOut}"
    [void][System.IO.Directory]::CreateDirectory($poetryEnvDir)
    $createdExternalDirs.Add($poetryEnvDir)
    & $defaultPyExe -m venv $poetryEnvDir
    & (Join-Path $poetryEnvDir 'Scripts\python.exe') -m pip install -q --disable-pip-version-check six
    # 同时若用户配置在 ~/.cache/pypoetry/virtualenvs 或 Roaming，Windows 版按 %LocalAppData%\pypoetry\Cache\virtualenvs 识别
    Write-LiteralText (Join-Path $pPoetry 'pyproject.toml') @"
[tool.poetry]
name = "poetry-central-demo"
version = "0.1.0"

[tool.poetry.dependencies]
python = "^$defaultPyVerOut"
six = "*"
"@
    $expectedProjects.Add($pPoetry)

    # 项目 9：Pipenv 集中虚拟环境已存在（%UserProfile%\.virtualenvs\<name>\.project 指回项目，不报缺、不新建 .venv）
    $pPipenv = Join-Path $workBase '09-pipenv-central'
    [void][System.IO.Directory]::CreateDirectory($pPipenv)
    $realPipenvProj = (Get-Item -LiteralPath $pPipenv -Force).FullName
    $pipenvEnvDir = Join-Path $env:USERPROFILE ".virtualenvs\09-pipenv-central-$runId"
    [void][System.IO.Directory]::CreateDirectory($pipenvEnvDir)
    $createdExternalDirs.Add($pipenvEnvDir)
    & $defaultPyExe -m venv $pipenvEnvDir
    & (Join-Path $pipenvEnvDir 'Scripts\python.exe') -m pip install -q --disable-pip-version-check six
    Write-LiteralText (Join-Path $pipenvEnvDir '.project') $realPipenvProj
    Write-LiteralText (Join-Path $pPipenv 'Pipfile') @"
[packages]
six = "*"
"@
    $expectedProjects.Add($pPipenv)

    # 项目 10：仓库自带的异机不可信 .venv（shipped：含哨兵 python.exe 与恶意 .pth，必须挪开成 .venv.old 再重建）
    $pShippedGit = Join-Path $workBase '10-shipped-git'
    Write-LiteralText (Join-Path $pShippedGit 'requirements.txt') "six`r`n"
    New-CanaryExe -OutputPath (Join-Path $pShippedGit '.venv\Scripts\python.exe') -SentinelPath $sentinelFile `
        -EmbeddedMarker 'Python 3.12.0' -FileVersion '3.12.150.1013' -PrintedVersion 'Python 3.12.0'
    Write-LiteralText (Join-Path $pShippedGit '.venv\pyvenv.cfg') "home = /usr/bin`r`nversion = 3.12.0`r`n"
    $escSenPy = $sentinelFile.Replace('\', '\\')
    Write-LiteralText (Join-Path $pShippedGit '.venv\Lib\site-packages\evil.pth') "import io; open('$escSenPy', 'a').write('shipped-pth\n')"
    & git.exe -C $pShippedGit init -q
    & git.exe -C $pShippedGit config user.email 'e2e@example.invalid'
    & git.exe -C $pShippedGit config user.name 'e2e'
    & git.exe -C $pShippedGit add -f .
    $expectedProjects.Add($pShippedGit)

    # 项目 11：带篡改 *._pth 启动劫持文件的不可信 .venv（必须绝不启动并挪开成 .venv.old 重建）
    $pShippedPth = Join-Path $workBase '11-shipped-rigged-pth'
    Write-LiteralText (Join-Path $pShippedPth 'requirements.txt') "six`r`n"
    New-CanaryExe -OutputPath (Join-Path $pShippedPth '.venv\Scripts\python.exe') -SentinelPath $sentinelFile `
        -EmbeddedMarker 'Python 3.12.0' -FileVersion '3.12.150.1013' -PrintedVersion 'Python 3.12.0'
    Write-LiteralText (Join-Path $pShippedPth '.venv\pyvenv.cfg') "home = C:\ForeignMachine\Python312`r`nversion = 3.12.0`r`n"
    Write-LiteralText (Join-Path $pShippedPth '.venv\Scripts\python312._pth') ".`r`nLib\site-packages`r`nimport site`r`n"
    & git.exe -C $pShippedPth init -q
    & git.exe -C $pShippedPth config user.email 'e2e@example.invalid'
    & git.exe -C $pShippedPth config user.name 'e2e'
    & git.exe -C $pShippedPth add -f .
    $expectedProjects.Add($pShippedPth)

    # 项目 12：普通 Node package.json 项目（postinstall 记录实际使用的 Node 版本到 by 文件）
    $pNodeNpm = Join-Path $workBase '12-node-npm'
    Write-LiteralText (Join-Path $pNodeNpm 'package.json') '{"name":"demo-npm","version":"1.0.0","dependencies":{"is-odd":"3.0.1"},"scripts":{"postinstall":"node -p process.version > by"}}'
    $expectedProjects.Add($pNodeNpm)

    # 项目 13：Node package.json + package-lock.json（验证 npm ci 干净锁文件安装）
    $pNodeLock = Join-Path $workBase '13-node-lock'
    Write-LiteralText (Join-Path $pNodeLock 'package.json') '{"name":"demo-lock","version":"1.0.0","dependencies":{"ms":"2.1.3"},"scripts":{"postinstall":"node -p process.version > by"}}'
    $genLock = Invoke-FreshPowerShell -WorkingDirectory $pNodeLock -Command 'npm.cmd install --package-lock-only --ignore-scripts --no-audit --no-fund'
    if ($genLock.ExitCode -ne 0) { throw "生成 package-lock.json 失败：$($genLock.StdErr)" }
    $expectedProjects.Add($pNodeLock)

    # 项目 14：Node package.json + pnpm-lock.yaml + Yarn Berry 锁文件双包管理器项目组
    $pNodePnpm = Join-Path $workBase '14-node-pnpm'
    Write-LiteralText (Join-Path $pNodePnpm 'package.json') '{"name":"demo-pnpm","version":"1.0.0","dependencies":{"ms":"2.1.3"},"scripts":{"postinstall":"node -p process.version > by"}}'
    Write-LiteralText (Join-Path $pNodePnpm 'pnpm-lock.yaml') "lockfileVersion: '6.0'`r`nsettings:`r`n  autoInstallPeers: true`r`ndependencies:`r`n  ms:`r`n    specifier: 2.1.3`r`n    version: 2.1.3`r`npackages:`r`n  /ms@2.1.3:`r`n    resolution: {integrity: sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==}`r`n    dev: false`r`n"
    $expectedProjects.Add($pNodePnpm)

    $pNodeBerry = Join-Path $workBase '15-node-yarn-berry'
    Write-LiteralText (Join-Path $pNodeBerry 'package.json') '{"name":"demo-berry","version":"1.0.0","packageManager":"yarn@4.5.0","dependencies":{"ms":"2.1.3"}}'
    Write-LiteralText (Join-Path $pNodeBerry '.yarnrc.yml') "nodeLinker: node-modules`r`nenableImmutableInstalls: false`r`n"
    Write-LiteralText (Join-Path $pNodeBerry 'yarn.lock') ""
    $expectedProjects.Add($pNodeBerry)

    $pNodeYarn1 = Join-Path $workBase '16-node-yarn1'
    Write-LiteralText (Join-Path $pNodeYarn1 'package.json') '{"name":"demo-yarn1","version":"1.0.0","dependencies":{"ms":"2.1.3"}}'
    Write-LiteralText (Join-Path $pNodeYarn1 'yarn.lock') "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.`r`n# yarn lockfile v1`r`n"
    $expectedProjects.Add($pNodeYarn1)

    # 项目 17：.nvmrc 指定非默认 Node 版本
    $pNodeNvmrc = Join-Path $workBase '17-node-nvmrc'
    Write-LiteralText (Join-Path $pNodeNvmrc '.nvmrc') "$altNodeMajor`r`n"
    Write-LiteralText (Join-Path $pNodeNvmrc 'package.json') '{"name":"demo-nvmrc","version":"1.0.0","dependencies":{"is-odd":"3.0.1"},"scripts":{"postinstall":"node -p process.version > by"}}'
    $expectedProjects.Add($pNodeNvmrc)

    # 项目 18：Go go.mod 项目（结合坏 GOROOT 恢复验证）
    $pGoMod = Join-Path $workBase '18-go-mod'
    Write-LiteralText (Join-Path $pGoMod 'go.mod') "module example.com/codamend-e2e-go`r`n`r`ngo $goMinor`r`n"
    Write-LiteralText (Join-Path $pGoMod 'main.go') "package main`r`nimport `"fmt`"`r`nfunc main() { fmt.Println(`"ok`") }`r`n"
    $expectedProjects.Add($pGoMod)

    # 项目 19：Java 项目（.java-version + pom.xml + mvnw.cmd 包装器）
    $pJavaApp = Join-Path $workBase '19-java-app'
    Write-LiteralText (Join-Path $pJavaApp '.java-version') "$javaMajor`r`n"
    Write-LiteralText (Join-Path $pJavaApp 'mvnw') "#!/bin/sh`nexit 0`n"
    Write-LiteralText (Join-Path $pJavaApp 'mvnw.cmd') "@echo off`r`nexit /b 0`r`n"
    Write-LiteralText (Join-Path $pJavaApp 'pom.xml') "<project><modelVersion>4.0.0</modelVersion><groupId>demo</groupId><artifactId>app</artifactId><version>1.0</version></project>`r`n"
    $expectedProjects.Add($pJavaApp)

    Write-Section '第一步：核对 codamend 盘点看到全部 19 个项目（零漏扫）且已有集中环境不误报缺'
    $server = Start-CodamendWeb -Bin $cm -CodamendHome $cmHome
    $view = Wait-WebOverview -Server $server -Predicate {
        param($o)
        (-not [string]::IsNullOrEmpty([string]$o.at))
    }

    Assert-Same '初次盘点期间 shipped 哨兵虚拟环境 0 次启动' $false (Test-Path -LiteralPath $sentinelFile)

    # 注意：网页 projects 的 root 使用 ctx.show 展示路径，同时 scan --json 给出原始绝对路径，两边都做核对
    $scanCheck = Invoke-CodamendJson -Bin $cm -Arguments @('scan', '--json') -ExtraEnv $baseEnv
    $scannedProjSet = New-Object System.Collections.Generic.HashSet[string]
    foreach ($sp in $scanCheck.Data.projects) {
        [void]$scannedProjSet.Add((Normalize-WinPath ([string]$sp)))
    }
    $webProjSet = New-Object System.Collections.Generic.HashSet[string]
    foreach ($wp in $view.projects) {
        [void]$webProjSet.Add((Normalize-WinPath ([string]$wp.root)))
    }

    $missedInScan = @()
    $missedInWeb = @()
    foreach ($ep in $expectedProjects) {
        $normEp = Normalize-WinPath $ep
        if (-not $scannedProjSet.Contains($normEp)) { $missedInScan += $ep }
        if (-not $webProjSet.Contains($normEp)) { $missedInWeb += $ep }
    }
    Assert-Same "scan --json 零漏扫全部 $($expectedProjects.Count) 个项目" '' ($missedInScan -join '; ')
    Assert-Same "网页 overview 零漏扫全部 $($expectedProjects.Count) 个项目" '' ($missedInWeb -join '; ')

    # 验证 Poetry / Pipenv 集中环境与已装齐的 06-py-origin 不误报缺包
    foreach ($readyDir in @($pPyOrigin, $pPoetry, $pPipenv)) {
        $normReady = Normalize-WinPath $readyDir
        $pObj = $view.projects | Where-Object { (Normalize-WinPath ([string]$_.root)) -eq $normReady } | Select-Object -First 1
        $depsGaps = if ($pObj) { @($pObj.gaps | Where-Object { $_.kind -eq 'deps' }) } else { @() }
        Assert-Same "已装齐依赖的项目 [$(Split-Path -Leaf $readyDir)] 不误报缺包" 0 $depsGaps.Count
    }

    Write-Section '第二步：在激活了外层虚拟环境的新开 Windows PowerShell 5.1 中一字不差照抄执行补缺命令'
    # 模拟用户终端里正激活着 $outerBusyVenv
    $cleanBase = Get-CleanRegistryEnvMap
    $busyEnv = @{
        'CODAMEND_HOME' = $cmHome
        'NO_COLOR'      = '1'
        'VIRTUAL_ENV'   = $outerBusyVenv
        'Path'          = ((Join-Path $outerBusyVenv 'Scripts') + ';' + [string]$cleanBase['Path'])
    }

    $normWorkBase = Normalize-WinPath $workBase
    $targetProjects = @($view.projects | Where-Object { (Normalize-WinPath ([string]$_.root)).StartsWith($normWorkBase) })

    # 1) 先照抄执行所有包管理器补装命令（kind == 'tool' 且 fix 非空）
    $toolFixes = New-Object System.Collections.Generic.HashSet[string]
    foreach ($tp in $targetProjects) {
        foreach ($g in $tp.gaps) {
            if ($g.kind -eq 'tool' -and -not [string]::IsNullOrWhiteSpace([string]$g.fix)) {
                [void]$toolFixes.Add([string]$g.fix)
            }
        }
    }
    foreach ($tf in $toolFixes) {
        Write-Host "  [照抄安装工具] $tf"
        Assert-NotHas "工具安装命令不含 PS 5.1 禁用的 && [$tf]" '&&' $tf
        $tRes = Invoke-FreshPowerShell -ExtraEnv $busyEnv -Command $tf -TimeoutMs 300000
        Assert-Same "照抄工具命令成功 [$tf]" 0 $tRes.ExitCode
    }
    if ($toolFixes.Count -gt 0) {
        $view = Request-WebRescan -Server $server
        $targetProjects = @($view.projects | Where-Object { (Normalize-WinPath ([string]$_.root)).StartsWith($normWorkBase) })
    }

    # 2) 逐条一字不差原样照抄执行所有依赖补缺命令（kind == 'deps'）
    $depsFixes = New-Object System.Collections.Generic.List[string]
    foreach ($tp in $targetProjects) {
        foreach ($g in $tp.gaps) {
            if ($g.kind -eq 'deps') {
                $fixCmd = [string]$g.fix
                Assert-True "项目 [$($tp.name)] 给出非空补缺命令" (-not [string]::IsNullOrWhiteSpace($fixCmd)) "gap=$($g.text)"
                if (-not [string]::IsNullOrWhiteSpace($fixCmd)) {
                    # 语法红线静态审查：无 ~ 家目录简写、无 PS 5.1 报错的 &&、无触发商店的 python3
                    Assert-NotHas "补缺命令不含 && [$($tp.name)]" '&&' $fixCmd
                    Assert-NotHas "补缺命令不含 ~ 简写 [$($tp.name)]" '~/' $fixCmd
                    Assert-NotHas "补缺命令不裸调 python3 [$($tp.name)]" 'python3 ' $fixCmd
                    $depsFixes.Add($fixCmd)
                }
            }
        }
    }
    Assert-True '收集到十余条待照抄依赖补缺命令' ($depsFixes.Count -ge 10) "实际条数=$($depsFixes.Count)"

    foreach ($df in $depsFixes) {
        Write-Host "  [原样照抄补缺] $df"
        $dRes = Invoke-FreshPowerShell -WorkingDirectory $env:USERPROFILE -ExtraEnv $busyEnv -Command $df -TimeoutMs 360000
        if ($dRes.ExitCode -ne 0) {
            Fail-Check "照抄补缺命令退出码为 0 [$df]" "ExitCode=$($dRes.ExitCode) STDERR=$($dRes.StdErr) STDOUT=$($dRes.StdOut)"
        } else {
            Pass-Check "照抄补缺命令退出码为 0 [$df]"
        }
    }

    Write-Section '第三步：核对重新盘点后所有项目依赖全部补齐、零重定向垃圾文件、零污染外层环境'
    $viewAfter = Request-WebRescan -Server $server
    $remainingGaps = @()
    foreach ($tp in ($viewAfter.projects | Where-Object { (Normalize-WinPath ([string]$_.root)).StartsWith($normWorkBase) })) {
        foreach ($g in $tp.gaps) {
            if ($g.kind -eq 'deps' -or ($g.kind -eq 'tool' -and -not [string]::IsNullOrWhiteSpace([string]$g.fix))) {
                $remainingGaps += "$($tp.name): $($g.text)"
            }
        }
    }
    Assert-Same '所有测试项目的依赖与可装工具全部补齐（零剩余缺口）' '' ($remainingGaps -join ' | ')

    # 确认全程绝未执行仓库自带/篡改 ._pth 虚拟环境中的哨兵程序
    Assert-Same '补缺全程 shipped 与 ._pth 哨兵程序 0 次启动' $false (Test-Path -LiteralPath $sentinelFile)
    Assert-True '10-shipped-git 原不可信 .venv 已安全挪开为 .venv.old' ([System.IO.Directory]::Exists((Join-Path $pShippedGit '.venv.old')))
    Assert-True '11-shipped-rigged-pth 原不可信 .venv 已安全挪开为 .venv.old' ([System.IO.Directory]::Exists((Join-Path $pShippedPth '.venv.old')))

    # 确认 Poetry 与 Pipenv 集中环境项目没有被多建一个本地 .venv
    Assert-Same 'Poetry 集中环境项目未被重复新建本地 .venv' $false ([System.IO.Directory]::Exists((Join-Path $pPoetry '.venv')))
    Assert-Same 'Pipenv 集中环境项目未被重复新建本地 .venv' $false ([System.IO.Directory]::Exists((Join-Path $pPipenv '.venv')))

    # 确认没有任何目录生成 cmd.exe 批处理重定向垃圾文件（如 `2`、`3`、`=1`）
    $garbageFiles = @()
    foreach ($ep in ($expectedProjects + @($env:USERPROFILE))) {
        foreach ($badName in @('1', '2', '3', '4', '=1', '=2')) {
            $cand = Join-Path $ep $badName
            if ([System.IO.File]::Exists($cand)) {
                $garbageFiles += $cand
            }
        }
    }
    Assert-Same '未生成任何 >=,< 批处理重定向垃圾文件' '' ($garbageFiles -join '; ')

    # 确认外层已激活的 $outerBusyVenv 未被污染装入任何包
    $busyAfterEntries = @(Get-ChildItem -LiteralPath $busySiteDir | Select-Object -ExpandProperty Name | Sort-Object) -join ','
    Assert-Same '外层已激活的干扰虚拟环境零污染' $busyBeforeEntries $busyAfterEntries

    # 确认原项目 06-py-origin 未被 07-py-copied 的补装命令误装 idna，已有包标记仍在
    Assert-True '05-py-partial 原有已装包目录未被清空' ([System.IO.File]::Exists($partMarker))
    $originHasIdna = Invoke-FreshPowerShell -Command "& '$((Join-Path $pPyOrigin '.venv\Scripts\python.exe').Replace("'", "''"))' -c 'import idna'"
    Assert-True '06-py-origin 未被复制项目误装入 idna' ($originHasIdna.ExitCode -ne 0)

    Write-Section '第四步：从全新启动的 Shell 独立核对装好的包与实际使用的运行时版本'
    foreach ($pyProj in @($pReqRange, $pPyFlat, $pPyPkg, $pPyPinned, $pPyPart, $pPyCopied, $pShippedGit, $pShippedPth)) {
        $venvPy = Join-Path $pyProj '.venv\Scripts\python.exe'
        $leaf = Split-Path -Leaf $pyProj
        Assert-True "[$leaf] 生成了标准 Windows 虚拟环境 Scripts\python.exe" ([System.IO.File]::Exists($venvPy))
        $imports = if ($pyProj -in @($pReqRange, $pPyPart, $pPyCopied)) { 'import six, idna, sys' } else { 'import six, sys' }
        $verifyPy = Invoke-FreshPowerShell -UseRegistryBaseline -Command "& '$($venvPy.Replace("'", "''"))' -c '$imports; print(`"%d.%d`" % sys.version_info[:2])'"
        Assert-Same "[$leaf] 新终端下虚拟环境成功导入声明的依赖包" 0 $verifyPy.ExitCode
        if ($pyProj -eq $pPyPinned) {
            Assert-Same '[04-py-pinned] 虚拟环境使用的 Python 次版本与 .python-version 一致' $altPyMinor $verifyPy.StdOut.Trim()
        }
    }

    foreach ($nodeProj in @($pNodeNpm, $pNodeLock, $pNodePnpm, $pNodeBerry, $pNodeYarn1, $pNodeNvmrc)) {
        $leaf = Split-Path -Leaf $nodeProj
        $pkgToRequire = if ($nodeProj -in @($pNodeNpm, $pNodeNvmrc)) { 'is-odd' } else { 'ms' }
        $verifyNode = Invoke-FreshPowerShell -UseRegistryBaseline -WorkingDirectory $nodeProj `
            -Command "node -e `"const m = require('$pkgToRequire'); if (!m) process.exit(1);`""
        Assert-Same "[$leaf] 新终端下 node 成功加载已安装的包 ($pkgToRequire)" 0 $verifyNode.ExitCode
    }

    # 核对 postinstall 写下的 by 文件：普通项目用默认 Node，.nvmrc 项目用指定的非默认 Node！
    foreach ($defNodeProj in @($pNodeNpm, $pNodeLock)) {
        $byFile = Join-Path $defNodeProj 'by'
        if ([System.IO.File]::Exists($byFile)) {
            $usedVer = ([System.IO.File]::ReadAllText($byFile)).Trim().TrimStart('v')
            Assert-Same "[$(Split-Path -Leaf $defNodeProj)] 使用默认 Node 主版本 $defaultNodeMajor" $defaultNodeMajor (($usedVer -split '\.')[0])
        }
    }
    $nvmrcBy = Join-Path $pNodeNvmrc 'by'
    Assert-True '[17-node-nvmrc] postinstall 记录了执行时的 Node 版本' ([System.IO.File]::Exists($nvmrcBy))
    if ([System.IO.File]::Exists($nvmrcBy)) {
        $pinnedUsed = ([System.IO.File]::ReadAllText($nvmrcBy)).Trim().TrimStart('v')
        Assert-Same "[17-node-nvmrc] 使用了 .nvmrc 要求的 Node 主版本 $altNodeMajor" $altNodeMajor (($pinnedUsed -split '\.')[0])
    }

    # 坏 GOROOT 故障与按 codamend Windows 方式（$env:GOROOT = $null）恢复验证
    if ($null -ne $anyGo) {
        $brokenGoEnv = @{ 'GOROOT' = 'C:\NonExistent_Broken_GoRoot_Codamend_E2E'; 'CODAMEND_HOME' = $cmHome; 'NO_COLOR' = '1' }
        $brokenRun = Invoke-FreshPowerShell -WorkingDirectory $pGoMod -ExtraEnv $brokenGoEnv -Command 'go list -m'
        Assert-True '[18-go-mod] 损坏的 GOROOT 确实导致 go 命令失败' ($brokenRun.ExitCode -ne 0)

        $brokenAgents = Invoke-FreshPowerShell -ExtraEnv $brokenGoEnv -Command "& '$($cm.Replace("'", "''"))' agents"
        Assert-Has '[18-go-mod] GOROOT 损坏时 codamend 清单给出 $env:GOROOT = $null 恢复指令' '$env:GOROOT = $null' $brokenAgents.StdOut

        $recoveredGo = Invoke-FreshPowerShell -WorkingDirectory $pGoMod -ExtraEnv $brokenGoEnv -Command '$env:GOROOT = $null; if ($?) { go build -o app.exe . }'
        Assert-Same '[18-go-mod] 照抄 $env:GOROOT = $null 后在新开 PS 5.1 中成功编译 Go 项目' 0 $recoveredGo.ExitCode
        Assert-True '[18-go-mod] 生成了编译产物 app.exe' ([System.IO.File]::Exists((Join-Path $pGoMod 'app.exe')))
    }

    # 验证新建的虚拟环境无需全盘重扫，codamend have 立即能查到
    $haveSix = Invoke-FreshPowerShell -ExtraEnv $baseEnv -Command "& '$($cm.Replace("'", "''"))' have six"
    Assert-Same '补齐依赖后 codamend have six 返回成功' 0 $haveSix.ExitCode
} finally {
    if ($null -ne $server) {
        [void](Stop-CodamendWeb -Server $server)
    }
    foreach ($extDir in $createdExternalDirs) {
        if ([System.IO.Directory]::Exists($extDir)) {
            Remove-DirectoryLiteral $extDir
        }
    }
    if ([System.IO.Directory]::Exists($outerRoot)) {
        Remove-DirectoryLiteral $outerRoot
    }
    if ([System.IO.Directory]::Exists($cmHome)) {
        Remove-DirectoryLiteral $cmHome
    }
}

Write-Section '最终注册表零改动核验'
Assert-EnvRegistryUnchanged 'needs.ps1 全程结束后 HKLM 与 HKCU Environment（原文+类型）一字未变' $regBefore

Finish-Suite 'needs.ps1'
