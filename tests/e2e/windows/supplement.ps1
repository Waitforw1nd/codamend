#Requires -Version 5.1
# 只在一次性系统安装真实运行时、运行哨兵和清理测试数据。
. "$PSScriptRoot\lib.ps1"
if (-not $script:CodamendDisposableVerified) { exit 1 }

$cm = Get-CodamendBin
$before = Get-EnvRegistrySnapshot
$id = [Guid]::NewGuid().ToString('N')
$parent = $env:USERPROFILE
$profileDir = Join-Path $parent "codamend-e2e-$id"
$store = Join-Path $profileDir '.codamend'
$local = Join-Path $profileDir 'AppData\Local'
$server = $null
$old = @{}
$originalPath = $env:Path
$vars = @{
    BIN = $cm
    CODAMEND_HOME = $store
    USERPROFILE = $profileDir
    HOME = $profileDir
    APPDATA = (Join-Path $profileDir 'AppData\Roaming')
    LOCALAPPDATA = $local
    NO_COLOR = '1'
}
function Invoke-Step([string[]]$Params, [int]$Expected = 0) {
    $argsText = ($Params | ForEach-Object { "'" + $_.Replace("'", "''") + "'" }) -join ' '
    $cmd = "& '" + $cm.Replace("'", "''") + "' " + $argsText + '; exit $LASTEXITCODE'
    $res = Invoke-FreshPowerShell -Command $cmd -WorkingDirectory $profileDir -TimeoutMs 480000
    Assert-Same "$argsText 退出码" $Expected $res.ExitCode
    if ($res.ExitCode -ne $Expected) { throw "$argsText $($res.StdErr) $($res.StdOut)" }
    return $res.StdOut + $res.StdErr
}

function Invoke-Page([string]$Action, [string]$Arg, [int]$Expected) {
    $body = @{ act = $Action; arg = $Arg } | ConvertTo-Json -Compress
    $headers = @{ 'X-Token' = $server.Token }
    $reply = Invoke-RawHttp -Port $server.Port -Method POST -Path '/api/do' -Headers $headers -Body $body
    Assert-Same "网页 $Action $Arg" $Expected $reply.StatusCode
    if ($Expected -ne 200 -or $reply.StatusCode -ne 200) { return }
    $deadline = (Get-Date).AddMinutes(6)
    do {
        Start-Sleep -Milliseconds 400
        $state = (Invoke-RawHttp -Port $server.Port -Method POST -Path '/api/state' -Headers $headers -Body '{}').Json
        if ($state.job -and $state.job.id -eq $reply.Json.job -and $null -ne $state.job.done) {
            Assert-True "网页 $Action 执行成功" $state.job.done ($state.job.lines -join ' ')
            return
        }
    } while ((Get-Date) -lt $deadline)
    throw "网页 $Action 等待超时"
}

try {
    [void][IO.Directory]::CreateDirectory($store)
    foreach ($name in $vars.Keys) {
        $old[$name] = [Environment]::GetEnvironmentVariable($name)
        Set-Item -LiteralPath "Env:$name" -Value $vars[$name]
    }
    Write-Section '盘点先看本机，确认前不运行、不重下'
    $dir = Join-Path $profileDir "便携 版 O'Brien"
    $node = Join-Path $dir 'node.exe'
    $mark = Join-Path $profileDir 'executed.txt'
    New-CanaryExe -OutputPath $node -SentinelPath $mark
    $scan = (Invoke-CodamendJson -Bin $cm -Arguments @('scan','--json')).Data
    Assert-True '看见可登记的未验证副本' (@($scan.installs | Where-Object { $_.exe -eq $node -and $_.health.state -eq 'unverified' }).Count -eq 1)
    $why = Invoke-Step @('install','node@20.50.0') 1
    Assert-Has '给出 adopt' 'adopt' $why
    Assert-Has '明确要求才另外下载' '--fresh' $why
    Assert-True '未试跑' (-not [IO.File]::Exists($mark))
    $sibling = Join-Path $dir 'python.exe'
    $otherMark = Join-Path $profileDir 'other.txt'
    New-CanaryExe -OutputPath $sibling -SentinelPath $otherMark
    [void](Invoke-Step @('adopt','--',$node))
    Assert-True '只验证点名的程序' ([IO.File]::Exists($mark) -and -not [IO.File]::Exists($otherMark))
    $registered = (Invoke-CodamendJson -Bin $cm -Arguments @('ls','--json')).Data
    Assert-True '新进程能读到登记结果' (@($registered | Where-Object { $_.exe -eq $node -and -not $_.default }).Count -eq 1)

    Write-Section '清理限制与隔离回滚'
    $pip = Join-Path $local 'pip\Cache'
    $body = Join-Path $pip ('http-v2\a\b\c\d\e\abcde' + ('0' * 51) + '.body')
    $maven = Join-Path $profileDir '.m2\repository'
    $artifact = Join-Path $maven 'org\local\test.jar'
    foreach ($f in @($body,$artifact)) {
        Write-Utf8NoBom $f 'data'
        $file = [IO.File]::OpenWrite($f)
        try { $file.SetLength(60MB) } finally { $file.Dispose() }
    }
    [IO.File]::SetAttributes($body, [IO.FileAttributes]::ReadOnly)
    [void](Invoke-Step @('clean','--cache',$maven) 1)
    Assert-True 'Maven 本地包保留' ([IO.File]::Exists($artifact))
    $lock = [IO.File]::Open($body, 'Open', 'Read', 'None')
    try { [void](Invoke-Step @('clean','--cache',$pip) 1) } finally { $lock.Dispose() }
    Assert-True '占用时不删除' ([IO.File]::Exists($body))

    $venv = Join-Path $profileDir '.virtualenvs\lost-project-hash'
    $project = Join-Path $profileDir 'gone'
    Write-Utf8NoBom (Join-Path $venv '.project') $project
    Write-Utf8NoBom (Join-Path $venv 'pyvenv.cfg') "version = 3.12.0"
    Write-Utf8NoBom (Join-Path $venv 'Scripts\activate') "VIRTUAL_ENV='$venv'"
    Write-Utf8NoBom (Join-Path $venv 'Scripts\python.exe') 'never-run'
    [void][IO.Directory]::CreateDirectory((Join-Path $venv 'Lib\site-packages'))
    [void][IO.Directory]::CreateDirectory($project)
    [void](Invoke-Step @('clean','--orphan',$venv) 1)
    [IO.Directory]::Delete($project)
    $privateScript = Join-Path $venv 'Scripts\my-work.ps1'
    Write-Utf8NoBom $privateScript '# 用户自己的脚本'
    [void](Invoke-Step @('clean','--orphan',$venv) 1)
    Assert-True '夹带用户脚本的环境保留' ([IO.File]::Exists($privateScript))
    [IO.File]::Delete($privateScript)
    [void](Invoke-Step @('clean','--orphan',$venv))
    Assert-True '已隔离' (-not [IO.Directory]::Exists($venv))
    [void](Invoke-Step @('undo'))
    Assert-True '撤销后文件恢复' ([IO.File]::Exists((Join-Path $venv 'pyvenv.cfg')))
    [void](Invoke-Step @('clean','--orphan',$venv))
    [void](Invoke-Step @('clean','--purge','--yes'))
    Assert-True '确认清空后隔离区无残留目录' (@([IO.Directory]::GetDirectories((Join-Path $store 'quarantine'))).Count -eq 0)

    $server = Start-CodamendWeb -Bin $cm -CodamendHome $store
    $page = Wait-WebOverview -Server $server -TimeoutSec 300 -Predicate { param($o) @($o.caches | Where-Object { $_.dir -eq $pip -and $_.safe }).Count -eq 1 }
    Assert-True '网页补缺与修复分开' ($page.canInstall -and $page.canAdopt -and $page.canClean -and -not $page.canRescue)
    Invoke-Page 'cache' $maven 400
    Invoke-Page 'cache' $profileDir 400
    Invoke-Page 'adopt' $artifact 400
    Invoke-Page 'install' 'node@0.0.0' 400
    Invoke-Page 'tool' 'unknown' 400
    Invoke-Page 'merge' $dir 400
    Invoke-Page 'rescue' '' 400
    Invoke-Page 'cache' $pip 200
    Assert-True '网页仅清掉选中的只读缓存' (-not [IO.File]::Exists($body) -and [IO.File]::Exists($artifact))
    [void](Stop-CodamendWeb $server)
    $server = $null

    Write-Section '真实下载、原位复用与独立试跑'
    # --fresh 只跳过来路不明的副本，功能完整的预装版本仍然会复用。先挑运行器上没有的版本。
    $specs = [ordered]@{}
    $choices = [ordered]@{
        node = @('20.11.0','20.11.1','20.12.1')
        go = @('1.22.1','1.22.2','1.22.3')
        java = @('19','20','18','22')
        python = @('3.12','3.11','3.10','3.9')
    }
    foreach ($kind in $choices.Keys) {
        $picked = $false
        foreach ($v in $choices[$kind]) {
            $present = @($scan.installs | Where-Object { $_.runtime -eq $kind -and ($_.version -eq $v -or $_.version -like "$v.*") })
            if ($present.Count) { continue }
            $specs["$kind@$v"] = switch ($kind) { 'node' {'node.exe'} 'go' {'bin\go.exe'} 'java' {'bin\java.exe'} 'python' {'python.exe'} }
            $picked = $true
            break
        }
        if (-not $picked) { throw "预装版本覆盖全部候选，不能声称已验证 $kind 下载，请调整一次性机器或候选版本" }
    }
    $nodeSpec = @($specs.Keys)[0]
    $interrupted = Start-Process -FilePath $cm -ArgumentList @('install',$nodeSpec,'--fresh') -WorkingDirectory $profileDir -WindowStyle Hidden -PassThru
    try {
        $until = (Get-Date).AddMinutes(2)
        $partial = Join-Path $store 'installs\.partial'
        do {
            Start-Sleep -Milliseconds 50
            if ($interrupted.HasExited) { throw '未能在解压期间中断安装' }
            $seen = @(Get-ChildItem -LiteralPath $partial -Filter 'stage-*' -Directory -ErrorAction SilentlyContinue | Where-Object { [IO.Directory]::Exists((Join-Path $_.FullName 'out')) })
        } while (-not $seen.Count -and (Get-Date) -lt $until)
        if (-not $seen.Count) { throw '没有观察到解压阶段' }
    } finally {
        if (-not $interrupted.HasExited) { $interrupted.Kill() }
        $interrupted.WaitForExit()
    }
    $again = (Invoke-CodamendJson -Bin $cm -Arguments @('scan','--quick','--json')).Data
    Assert-True '中断残留不可用' (@($again.installs | Where-Object { $_.root.StartsWith($partial) }).Count -eq 0)
    Assert-True '后续操作回收中断的暂存目录' (-not [IO.Directory]::Exists($seen[0].FullName))
    foreach ($spec in $specs.Keys) {
        $kind = $spec.Split('@')[0]
        [void](Invoke-Step @('install',$spec,'--fresh'))
        $items = (Invoke-CodamendJson -Bin $cm -Arguments @('ls','--json')).Data
        $managedRoot = (Join-Path $store "installs\$kind") + '\'
        $managed = @($items | Where-Object { $_.runtime -eq $kind -and $_.owner -eq 'codamend' -and $_.exe.StartsWith($managedRoot) })
        if ($managed.Count -ne 1) { throw "没有找到唯一一份新下载的 $kind" }
        $runtime = $managed[0]
        $want = $spec.Split('@')[1]
        Assert-True "$kind 安装了指定版本" ($runtime.version -eq $want -or $runtime.version -like "$want.*")
        $exe = [string]$runtime.exe
        Assert-True "$kind 安装布局" ($exe.EndsWith($specs[$spec]) -and [IO.File]::Exists($exe))
        $argsText = switch ($kind) { 'node' {'--version'} 'go' {'version'} 'java' {'-version'} 'python' {'-I -c "import sys,ssl,pip,venv; print(sys.version)"'} }
        $probe = Invoke-FreshPowerShell -Command ("& '" + $exe.Replace("'","''") + "' " + $argsText + '; exit $LASTEXITCODE')
        Assert-Same "$kind 重开 shell 独立运行" 0 $probe.ExitCode
        Assert-Has "$kind 自报版本" ([string]$runtime.version) ($probe.StdOut + $probe.StdErr)
        $hash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
        [void](Invoke-Step @('install',$spec))
        $after = @((Invoke-CodamendJson -Bin $cm -Arguments @('ls','--json')).Data | Where-Object { $_.runtime -eq $kind -and $_.owner -eq 'codamend' })
        Assert-True "$kind 未新添副本" ($after.Count -eq 1 -and $after[0].exe -eq $exe)
        Assert-Same "$kind 复用原件" $hash (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
        Assert-True "$kind 没有换默认" (-not $runtime.default)
        Write-Host "  $kind  $exe"
    }
    foreach ($tool in @('pnpm','yarn','uv')) {
        $narrow = @{ Path = "$env:SystemRoot\system32;$env:SystemRoot" }
        $install = Invoke-FreshPowerShell -ExtraEnv $narrow -Command ('& $env:BIN install --tool ' + $tool + '; exit $LASTEXITCODE') -TimeoutMs 480000
        if ($install.ExitCode -ne 0 -and $install.StdErr.Contains('不重复安装')) {
            Write-Host "  SKIP 已有 $tool，未验证该工具的真实下载"
            continue
        }
        Assert-Same "安装 $tool" 0 $install.ExitCode
        $check = Invoke-FreshPowerShell -ExtraEnv $narrow -Command ('& $env:BIN have ' + $tool + '; exit $LASTEXITCODE')
        Assert-Same "重开后发现 $tool" 0 $check.ExitCode
        $managedTool = Join-Path $store "tools\$tool"
        Assert-Has "$tool 调用位置" $managedTool $check.StdOut
        $probe = if ($tool -eq 'uv') { '& $env:TOOL --version' } else { '& $env:NODE $env:TOOL --version' }
        $entry = switch ($tool) { 'uv' {'Scripts\uv.exe'} 'pnpm' {'node_modules\pnpm\bin\pnpm.cjs'} 'yarn' {'node_modules\yarn\bin\yarn.js'} }
        $narrow['TOOL'] = Join-Path $managedTool $entry
        $narrow['NODE'] = [string](@($items | Where-Object { $_.runtime -eq 'node' -and $_.owner -eq 'codamend' })[0].exe)
        $check = Invoke-FreshPowerShell -ExtraEnv $narrow -Command ($probe + '; exit $LASTEXITCODE')
        Assert-True "$tool 重开执行版本命令" ($check.ExitCode -eq 0 -and $check.StdOut -match '\d+\.\d+')
    }
    Assert-True '未生成垫片' (-not [IO.Directory]::Exists((Join-Path $store 'shims')))
    Assert-Same '当前进程 PATH 不变' $originalPath $env:Path
} finally {
    if ($server) { [void](Stop-CodamendWeb $server) }
    foreach ($name in $old.Keys) {
        if ($null -eq $old[$name]) { Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue }
        else { Set-Item -LiteralPath "Env:$name" -Value $old[$name] }
    }
    if ([IO.Directory]::GetParent($profileDir).FullName -eq $parent -and [IO.Path]::GetFileName($profileDir) -eq "codamend-e2e-$id") {
        Remove-Item -LiteralPath $profileDir -Force -Recurse -ErrorAction Continue
    }
    Assert-EnvRegistryUnchanged '补缺及清理不改真实环境注册表' $before
}
Finish-Suite 'Windows 补缺'
