#Requires -Version 5.1
# Windows 端到端验收测试共用库。
# 双重硬门禁：仅允许在 GitHub Actions 或显式标记的一次性虚拟机中运行；一旦发现开发真机目录立即拒绝退出。
$codamendIsDisposable = ($env:GITHUB_ACTIONS -eq 'true') -or ($env:CODAMEND_DISPOSABLE_VM -eq '1')
$codamendHasDevRepo = (Test-Path -LiteralPath 'E:\codamend\AGENTS.md') -or (Test-Path -LiteralPath 'E:\codamend')
if ((-not $codamendIsDisposable) -or $codamendHasDevRepo) {
    $refuseMsg = "拒绝运行：此 Windows 端到端测试脚本会创建测试环境与安装项目依赖，严禁在开发真机运行！仅限一次性环境（GITHUB_ACTIONS=true 或 CODAMEND_DISPOSABLE_VM=1）且不存在 E:\codamend。"
    Write-Host $refuseMsg -ForegroundColor Red
    [Console]::Error.WriteLine($refuseMsg)
    [Console]::Out.Flush()
    [Console]::Error.Flush()
    $global:LASTEXITCODE = 1
    [System.Environment]::Exit(1)
    exit 1
}
$script:CodamendDisposableVerified = $true

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8

$script:Fails = 0
$script:Checks = 0

function Write-Section([string]$Title) {
    Write-Host ""
    Write-Host "== $Title"
}

function Pass-Check([string]$Name) {
    $script:Checks++
    Write-Host "  ok    $Name"
}

function Fail-Check([string]$Name, [string]$Detail = '') {
    $script:Checks++
    $script:Fails++
    if ([string]::IsNullOrEmpty($Detail)) {
        Write-Host "  FAIL  $Name" -ForegroundColor Red
    } else {
        Write-Host "  FAIL  ${Name}：$Detail" -ForegroundColor Red
    }
}

function Assert-True([string]$Name, [bool]$Condition, [string]$Detail = '') {
    if ($Condition) {
        Pass-Check $Name
    } else {
        Fail-Check $Name $Detail
    }
}

function Assert-Same([string]$Name, $Expected, $Actual) {
    $expStr = if ($null -eq $Expected) { '<null>' } else { [string]$Expected }
    $actStr = if ($null -eq $Actual) { '<null>' } else { [string]$Actual }
    if ($expStr -ceq $actStr) {
        Pass-Check $Name
    } else {
        Fail-Check $Name "期望 [$expStr]，实际 [$actStr]"
    }
}

function Assert-Has([string]$Name, [string]$Needle, [string]$Haystack) {
    $text = if ($null -eq $Haystack) { '' } else { [string]$Haystack }
    if ($text.Contains($Needle)) {
        Pass-Check $Name
    } else {
        $preview = if ($text.Length -gt 800) { $text.Substring(0, 800) + '...' } else { $text }
        Fail-Check $Name "没有找到 [$Needle]，输出是：$preview"
    }
}

function Assert-NotHas([string]$Name, [string]$Needle, [string]$Haystack) {
    $text = if ($null -eq $Haystack) { '' } else { [string]$Haystack }
    if ($text.Contains($Needle)) {
        Fail-Check $Name "不该出现 [$Needle]"
    } else {
        Pass-Check $Name
    }
}

function Finish-Suite([string]$SuiteName) {
    Write-Host ""
    if ($script:Fails -eq 0) {
        Write-Host "${SuiteName}：全部通过（共 $($script:Checks) 项）" -ForegroundColor Green
        exit 0
    } else {
        Write-Host "${SuiteName}：失败 $($script:Fails) 项（共 $($script:Checks) 项）" -ForegroundColor Red
        exit 1
    }
}

function Get-RepoRoot {
    return [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\..'))
}

$script:Utf8NoBomEncoding = New-Object System.Text.UTF8Encoding($false)

# 写入无 BOM 的 UTF-8 文件（避免 PowerShell 5.1 Set-Content -Encoding UTF8 写入 BOM 导致 serde_json / npm 解析失败，
# 同时绕开路径含 [v1] 方括号时的 PowerShell 通配符陷阱）。
function Write-Utf8NoBom([string]$LiteralPath, [string]$Content) {
    $parent = [System.IO.Path]::GetDirectoryName($LiteralPath)
    if (-not [string]::IsNullOrEmpty($parent) -and -not [System.IO.Directory]::Exists($parent)) {
        [void][System.IO.Directory]::CreateDirectory($parent)
    }
    [System.IO.File]::WriteAllText($LiteralPath, $Content, $script:Utf8NoBomEncoding)
}

# 纯 .NET 字面目录复制（兼容路径中含 [v1]、空格、中文与单引号）。
function Copy-DirectoryLiteral([string]$SourceDir, [string]$DestDir) {
    [void][System.IO.Directory]::CreateDirectory($DestDir)
    foreach ($file in [System.IO.Directory]::GetFiles($SourceDir)) {
        $destFile = Join-Path $DestDir ([System.IO.Path]::GetFileName($file))
        [System.IO.File]::Copy($file, $destFile, $true)
    }
    foreach ($subDir in [System.IO.Directory]::GetDirectories($SourceDir)) {
        $destSub = Join-Path $DestDir ([System.IO.Path]::GetFileName($subDir))
        Copy-DirectoryLiteral -SourceDir $subDir -DestDir $destSub
    }
}

# 安全删除测试临时目录（兼容 [v1] 方括号、只读文件及超 260 字符深层 node_modules，且不跟随目录重解析点）。
function Remove-DirectoryLiteral([string]$TargetDir) {
    if ([string]::IsNullOrWhiteSpace($TargetDir)) { return }
    $longPath = if ($TargetDir.StartsWith('\\?\', [System.StringComparison]::Ordinal)) {
        $TargetDir
    } else {
        '\\?\' + [System.IO.Path]::GetFullPath($TargetDir)
    }
    if (-not [System.IO.Directory]::Exists($longPath)) { return }
    $cmdExe = Join-Path $env:SystemRoot 'System32\cmd.exe'
    & $cmdExe /d /c "rmdir /s /q `"$longPath`"" *> $null
}

function Get-CodamendBin {
    if (-not [string]::IsNullOrWhiteSpace($env:BIN)) {
        if (-not (Test-Path -LiteralPath $env:BIN)) {
            throw "环境变量 BIN 指向的程序不存在：$($env:BIN)"
        }
        return (Resolve-Path -LiteralPath $env:BIN).Path
    }
    $repo = Get-RepoRoot
    $candidates = @(
        (Join-Path $repo 'dist\codamend-windows-x64.exe'),
        (Join-Path $repo 'target\x86_64-pc-windows-msvc\release\codamend.exe'),
        (Join-Path $repo 'target\release\codamend.exe'),
        (Join-Path $repo 'target\debug\codamend.exe')
    )
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c) {
            return (Resolve-Path -LiteralPath $c).Path
        }
    }
    throw "未找到待测 codamend.exe，请先编译或设置 `$env:BIN。已检查：$($candidates -join '; ')"
}

function Normalize-WinPath([string]$RawPath) {
    if ([string]::IsNullOrWhiteSpace($RawPath)) {
        return ''
    }
    $p = $RawPath.Trim().Trim('"')
    if ($p.StartsWith('\\?\UNC\', [System.StringComparison]::OrdinalIgnoreCase)) {
        $p = '\\' + $p.Substring(8)
    } elseif ($p.StartsWith('\\?\', [System.StringComparison]::Ordinal)) {
        $p = $p.Substring(4)
    }
    $p = $p.Replace('/', '\')
    try {
        if (Test-Path -LiteralPath $p) {
            $item = Get-Item -LiteralPath $p -Force -ErrorAction Stop
            $p = $item.FullName
            if ($p.StartsWith('\\?\', [System.StringComparison]::Ordinal)) {
                $p = $p.Substring(4)
            }
        } elseif ([System.IO.Path]::IsPathRooted($p)) {
            $p = [System.IO.Path]::GetFullPath($p)
        }
    } catch {
        # 路径含非法字符或无权限时保持归一化字面值
    }
    if ($p.Length -gt 3) {
        $p = $p.TrimEnd('\')
    }
    return $p.ToLowerInvariant()
}

function Format-RegRawValue($RawValue, [string]$Kind) {
    if ($null -eq $RawValue) {
        return '<null>'
    }
    if ($RawValue -is [byte[]]) {
        return [System.BitConverter]::ToString($RawValue)
    }
    if ($RawValue -is [string[]]) {
        return ($RawValue -join "`0")
    }
    return [string]$RawValue
}

function Read-RegistryKeyRaw(
    [Microsoft.Win32.RegistryHive]$Hive,
    [Microsoft.Win32.RegistryView]$View,
    [string]$SubKey,
    [string]$Label
) {
    $entries = [ordered]@{}
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($Hive, $View)
    try {
        $key = $base.OpenSubKey($SubKey, $false)
        if ($null -eq $key) {
            return [PSCustomObject]@{
                Label   = $Label
                Exists  = $false
                Entries = $entries
            }
        }
        try {
            $names = @($key.GetValueNames() | Sort-Object)
            foreach ($name in $names) {
                $kind = $key.GetValueKind($name).ToString()
                $raw = $key.GetValue($name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                $entries[$name] = [PSCustomObject]@{
                    Name = $name
                    Kind = $kind
                    Raw  = (Format-RegRawValue $raw $kind)
                }
            }
        } finally {
            $key.Close()
        }
    } finally {
        $base.Close()
    }
    return [PSCustomObject]@{
        Label   = $Label
        Exists  = $true
        Entries = $entries
    }
}

# 快照系统与用户两处真实 Environment（及 cmd AutoRun）的未展开原文和注册表值类型。
function Get-EnvRegistrySnapshot {
    $targets = @(
        @{
            Label  = 'HKLM\Environment'
            Hive   = [Microsoft.Win32.RegistryHive]::LocalMachine
            View   = [Microsoft.Win32.RegistryView]::Registry64
            SubKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
        },
        @{
            Label  = 'HKCU\Environment'
            Hive   = [Microsoft.Win32.RegistryHive]::CurrentUser
            View   = [Microsoft.Win32.RegistryView]::Registry64
            SubKey = 'Environment'
        },
        @{
            Label  = 'HKLM\CommandProcessor'
            Hive   = [Microsoft.Win32.RegistryHive]::LocalMachine
            View   = [Microsoft.Win32.RegistryView]::Registry64
            SubKey = 'Software\Microsoft\Command Processor'
        },
        @{
            Label  = 'HKCU\CommandProcessor'
            Hive   = [Microsoft.Win32.RegistryHive]::CurrentUser
            View   = [Microsoft.Win32.RegistryView]::Registry64
            SubKey = 'Software\Microsoft\Command Processor'
        }
    )

    $keys = [ordered]@{}
    $sb = New-Object System.Text.StringBuilder
    foreach ($t in $targets) {
        $snap = Read-RegistryKeyRaw -Hive $t.Hive -View $t.View -SubKey $t.SubKey -Label $t.Label
        if ($t.Label -like '*CommandProcessor' -and $snap.Exists) {
            # Command Processor 只追踪 AutoRun 键值
            $filtered = [ordered]@{}
            foreach ($k in $snap.Entries.Keys) {
                if ($k -ieq 'AutoRun') {
                    $filtered[$k] = $snap.Entries[$k]
                }
            }
            $snap = [PSCustomObject]@{
                Label   = $snap.Label
                Exists  = $snap.Exists
                Entries = $filtered
            }
        }
        $keys[$t.Label] = $snap
        [void]$sb.AppendLine("[$($snap.Label)] exists=$($snap.Exists)")
        foreach ($vName in $snap.Entries.Keys) {
            $e = $snap.Entries[$vName]
            [void]$sb.AppendLine("  $($e.Name) ($($e.Kind)) = $($e.Raw)")
        }
    }

    $bytes = [System.Text.Encoding]::UTF8.GetBytes($sb.ToString())
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $hashBytes = $sha.ComputeHash($bytes)
    } finally {
        $sha.Dispose()
    }
    $hashHex = ([System.BitConverter]::ToString($hashBytes)).Replace('-', '').ToLowerInvariant()

    return [PSCustomObject]@{
        Hash = $hashHex
        Text = $sb.ToString()
        Keys = $keys
    }
}

function Compare-EnvRegistrySnapshots($Before, $After) {
    $diffs = New-Object System.Collections.Generic.List[string]
    foreach ($label in $Before.Keys.Keys) {
        $bKey = $Before.Keys[$label]
        $aKey = $After.Keys[$label]
        if ($bKey.Exists -ne $aKey.Exists) {
            $diffs.Add("${label}: Exists 从 $($bKey.Exists) 变为 $($aKey.Exists)")
            continue
        }
        foreach ($name in $bKey.Entries.Keys) {
            if (-not $aKey.Entries.Contains($name)) {
                $diffs.Add("${label}\${name}: 值被删除（原类型 $($bKey.Entries[$name].Kind)）")
                continue
            }
            $be = $bKey.Entries[$name]
            $ae = $aKey.Entries[$name]
            if ($be.Kind -cne $ae.Kind) {
                $diffs.Add("${label}\${name}: 类型从 [$($be.Kind)] 变为 [$($ae.Kind)]")
            }
            if ($be.Raw -cne $ae.Raw) {
                $diffs.Add("${label}\${name}: 原文改变，原为 [$($be.Raw)]，现为 [$($ae.Raw)]")
            }
        }
        foreach ($name in $aKey.Entries.Keys) {
            if (-not $bKey.Entries.Contains($name)) {
                $diffs.Add("${label}\${name}: 新增了值 [$($aKey.Entries[$name].Raw)] ($($aKey.Entries[$name].Kind))")
            }
        }
    }
    return ,$diffs.ToArray()
}

function Assert-EnvRegistryUnchanged([string]$Name, $BeforeSnapshot) {
    $after = Get-EnvRegistrySnapshot
    $diffs = Compare-EnvRegistrySnapshots -Before $BeforeSnapshot -After $after
    if ($BeforeSnapshot.Hash -ceq $after.Hash -and $diffs.Count -eq 0) {
        Pass-Check "$Name（SHA256=$($after.Hash.Substring(0, 12))...）"
    } else {
        Fail-Check $Name ($diffs -join ' | ')
    }
}

# 按 Windows CreateEnvironmentBlock 规则从真实注册表合成新终端的基准环境变量表。
function Get-CleanRegistryEnvMap {
    $map = @{}
    foreach ($preserve in @(
        'SystemRoot', 'windir', 'SystemDrive', 'ProgramFiles', 'ProgramFiles(x86)', 'ProgramW6432',
        'CommonProgramFiles', 'CommonProgramFiles(x86)', 'CommonProgramW6432', 'ALLUSERSPROFILE', 'ProgramData',
        'COMPUTERNAME', 'USERNAME', 'USERDOMAIN', 'USERPROFILE', 'HOMEDRIVE', 'HOMEPATH',
        'APPDATA', 'LOCALAPPDATA', 'PUBLIC', 'OS', 'NUMBER_OF_PROCESSORS',
        'PROCESSOR_ARCHITECTURE', 'PROCESSOR_IDENTIFIER', 'PROCESSOR_LEVEL', 'PROCESSOR_REVISION',
        'ComSpec', 'PATHEXT', 'TEMP', 'TMP'
    )) {
        $val = [System.Environment]::GetEnvironmentVariable($preserve, 'Process')
        if (-not [string]::IsNullOrEmpty($val)) {
            $map[$preserve] = $val
        }
    }

    $expandWith = {
        param([string]$Text, [hashtable]$Vars)
        [regex]::Replace($Text, '%([^%]+)%', {
            param($m)
            $varName = $m.Groups[1].Value
            foreach ($k in $Vars.Keys) {
                if ($k -ieq $varName) {
                    return [string]$Vars[$k]
                }
            }
            return $m.Value
        })
    }

    $hklmVars = @{}
    foreach ($rootVar in @('SystemRoot', 'windir', 'SystemDrive')) {
        if ($map.ContainsKey($rootVar)) {
            $hklmVars[$rootVar] = $map[$rootVar]
        }
    }

    $sysPath = ''
    $sysBase = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
    try {
        $sysKey = $sysBase.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $false)
        if ($null -ne $sysKey) {
            try {
                # 同键内先加载 REG_SZ，再展开 REG_EXPAND_SZ
                foreach ($pass in @('String', 'ExpandString')) {
                    foreach ($name in $sysKey.GetValueNames()) {
                        $kind = $sysKey.GetValueKind($name).ToString()
                        if ($kind -ne $pass) { continue }
                        $raw = [string]$sysKey.GetValue($name, '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                        $val = if ($kind -eq 'ExpandString') { & $expandWith $raw $hklmVars } else { $raw }
                        $hklmVars[$name] = $val
                        if ($name -ieq 'Path') {
                            $sysPath = $val
                        } else {
                            $map[$name] = $val
                        }
                    }
                }
            } finally {
                $sysKey.Close()
            }
        }
    } finally {
        $sysBase.Close()
    }

    $userPath = ''
    $usrBase = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::CurrentUser, [Microsoft.Win32.RegistryView]::Registry64)
    try {
        $usrKey = $usrBase.OpenSubKey('Environment', $false)
        if ($null -ne $usrKey) {
            try {
                foreach ($pass in @('String', 'ExpandString')) {
                    foreach ($name in $usrKey.GetValueNames()) {
                        $kind = $usrKey.GetValueKind($name).ToString()
                        if ($kind -ne $pass) { continue }
                        $raw = [string]$usrKey.GetValue($name, '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                        $val = if ($kind -eq 'ExpandString') { & $expandWith $raw $map } else { $raw }
                        if ($name -ieq 'Path') {
                            $userPath = $val
                        } else {
                            # 除 Path 外，用户变量直接覆盖系统变量（包括 PATHEXT）
                            $map[$name] = $val
                        }
                    }
                }
            } finally {
                $usrKey.Close()
            }
        }
    } finally {
        $usrBase.Close()
    }

    if (-not [string]::IsNullOrEmpty($sysPath) -and -not [string]::IsNullOrEmpty($userPath)) {
        $map['Path'] = ($sysPath.TrimEnd(';') + ';' + $userPath)
    } elseif (-not [string]::IsNullOrEmpty($sysPath)) {
        $map['Path'] = $sysPath
    } elseif (-not [string]::IsNullOrEmpty($userPath)) {
        $map['Path'] = $userPath
    }
    return $map
}

# 启动一个全新的 Windows PowerShell 5.1 子进程执行验收命令（不看 codamend 自身输出，由全新 shell 判断）。
function Invoke-FreshPowerShell {
    param(
        [Parameter(Mandatory = $true)][string]$Command,
        [string]$WorkingDirectory = $env:USERPROFILE,
        [hashtable]$ExtraEnv = @{},
        [switch]$UseRegistryBaseline,
        [switch]$LoadProfile,
        [int]$TimeoutMs = 180000
    )

    $psExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $wrapped = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; `$OutputEncoding = [System.Text.Encoding]::UTF8; " + $Command
    $encoded = [System.Convert]::ToBase64String([System.Text.Encoding]::Unicode.GetBytes($wrapped))

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $psExe
    $profileArg = if ($LoadProfile) { '' } else { '-NoProfile ' }
    $psi.Arguments = "${profileArg}-NonInteractive -ExecutionPolicy Bypass -EncodedCommand $encoded"
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    if ($UseRegistryBaseline) {
        $psi.EnvironmentVariables.Clear()
        $cleanMap = Get-CleanRegistryEnvMap
        foreach ($k in $cleanMap.Keys) {
            $psi.EnvironmentVariables[$k] = [string]$cleanMap[$k]
        }
    }
    foreach ($k in $ExtraEnv.Keys) {
        if ($null -eq $ExtraEnv[$k]) {
            $psi.EnvironmentVariables.Remove($k)
        } else {
            $psi.EnvironmentVariables[$k] = [string]$ExtraEnv[$k]
        }
    }

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit($TimeoutMs)) {
        try { $proc.Kill() } catch {}
        throw "Windows PowerShell 5.1 子进程超时（${TimeoutMs}ms）：$Command"
    }
    $proc.WaitForExit()
    return [PSCustomObject]@{
        ExitCode = $proc.ExitCode
        StdOut   = $outTask.GetAwaiter().GetResult()
        StdErr   = $errTask.GetAwaiter().GetResult()
    }
}

# 启动一个全新的 cmd.exe /d /c 子进程（带 /d 跳过损坏的 AutoRun）。
function Invoke-FreshCmd {
    param(
        [Parameter(Mandatory = $true)][string]$Command,
        [string]$WorkingDirectory = $env:USERPROFILE,
        [hashtable]$ExtraEnv = @{},
        [int]$TimeoutMs = 120000
    )

    $cmdExe = Join-Path $env:SystemRoot 'System32\cmd.exe'
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $cmdExe
    $psi.Arguments = "/d /s /c `"$Command`""
    $psi.WorkingDirectory = $WorkingDirectory
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true

    foreach ($k in $ExtraEnv.Keys) {
        if ($null -eq $ExtraEnv[$k]) {
            $psi.EnvironmentVariables.Remove($k)
        } else {
            $psi.EnvironmentVariables[$k] = [string]$ExtraEnv[$k]
        }
    }

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit($TimeoutMs)) {
        try { $proc.Kill() } catch {}
        throw "cmd.exe 子进程超时（${TimeoutMs}ms）：$Command"
    }
    $proc.WaitForExit()
    return [PSCustomObject]@{
        ExitCode = $proc.ExitCode
        StdOut   = $outTask.GetAwaiter().GetResult()
        StdErr   = $errTask.GetAwaiter().GetResult()
    }
}

# 在新开的 Windows PowerShell 5.1 默认管道下运行 codamend --json 并通过 ConvertFrom-Json 解析，
# 同时检验非 ASCII 字符转义与 PS 5.1 管道兼容性。
function Invoke-CodamendJson {
    param(
        [Parameter(Mandatory = $true)][string]$Bin,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [hashtable]$ExtraEnv = @{},
        [int[]]$AllowedExitCodes = @(0)
    )

    $escapedBin = $Bin.Replace("'", "''")
    $escapedArgs = ($Arguments | ForEach-Object { "'" + ([string]$_).Replace("'", "''") + "'" }) -join ' '
    $psCmd = @"
`$raw = & '$escapedBin' $escapedArgs
`$code = `$LASTEXITCODE
`$text = (`$raw -join "`n")
`$parsed = `$text | ConvertFrom-Json
if (`$null -eq `$parsed) { exit 91 }
[Console]::Out.WriteLine("EXIT_CODE=`$code")
[Console]::Out.WriteLine(`$text)
"@
    $res = Invoke-FreshPowerShell -Command $psCmd -ExtraEnv $ExtraEnv
    if ($res.ExitCode -ne 0) {
        throw "PowerShell 5.1 ConvertFrom-Json 解析失败（ExitCode=$($res.ExitCode)）：STDERR=$($res.StdErr) STDOUT=$($res.StdOut)"
    }
    $lines = $res.StdOut -split "`r?`n", 2
    $cmdExit = 0
    if ($lines[0] -match '^EXIT_CODE=(-?\d+)$') {
        $cmdExit = [int]$Matches[1]
    }
    if ($AllowedExitCodes -notcontains $cmdExit) {
        throw "codamend $($Arguments -join ' ') 返回非预期退出码 $cmdExit（允许：$($AllowedExitCodes -join ',')）：STDERR=$($res.StdErr)"
    }
    $jsonBody = if ($lines.Count -gt 1) { $lines[1] } else { '' }
    return [PSCustomObject]@{
        ExitCode = $cmdExit
        RawJson  = $jsonBody
        Data     = ($jsonBody | ConvertFrom-Json)
        StdErr   = $res.StdErr
    }
}

# 生成一个真实的 Windows PE .exe 哨兵陷阱程序：一旦被执行立即写入 $SentinelPath，
# 同时在二进制内部嵌入指定的版本特征字符串，供静态扫描识别版本。
function New-CanaryExe {
    param(
        [Parameter(Mandatory = $true)][string]$OutputPath,
        [Parameter(Mandatory = $true)][string]$SentinelPath,
        [string]$EmbeddedMarker = 'nodejs.org/download/release/v20.50.0',
        [string]$FileVersion = '20.50.0.0',
        [string]$PrintedVersion = 'v20.50.0'
    )

    $parent = Split-Path -Parent $OutputPath
    if (-not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $escSentinel = $SentinelPath.Replace('\', '\\').Replace('"', '\"')
    $escMarker = $EmbeddedMarker.Replace('\', '\\').Replace('"', '\"')
    $escVer = $FileVersion.Replace('"', '')
    $escPrint = $PrintedVersion.Replace('\', '\\').Replace('"', '\"')

    $source = @"
using System;
using System.IO;
using System.Reflection;
using System.Text;

[assembly: AssemblyVersion("$escVer")]
[assembly: AssemblyFileVersion("$escVer")]
[assembly: AssemblyInformationalVersion("$escPrint")]

public static class CanaryProgram {
    // 嵌入 ASCII 字节供 codamend 在不运行二进制的情况下静态读取版本号
    public static readonly byte[] StaticAsciiMarker = Encoding.ASCII.GetBytes("____${escMarker}____");

    public static int Main(string[] args) {
        try {
            File.AppendAllText("$escSentinel",
                AppDomain.CurrentDomain.FriendlyName + " " + string.Join(" ", args) + Environment.NewLine,
                Encoding.UTF8);
        } catch {}
        Console.WriteLine("$escPrint " + StaticAsciiMarker.Length);
        return 0;
    }
}
"@

    $provider = New-Object Microsoft.CSharp.CSharpCodeProvider
    try {
        $cp = New-Object System.CodeDom.Compiler.CompilerParameters
        $cp.GenerateExecutable = $true
        $cp.GenerateInMemory = $false
        $cp.OutputAssembly = $OutputPath
        $cp.CompilerOptions = '/optimize+ /platform:x64 /target:exe'
        [void]$cp.ReferencedAssemblies.Add('System.dll')
        $cr = $provider.CompileAssemblyFromSource($cp, $source)
        if ($cr.Errors.HasErrors) {
            $errs = ($cr.Errors | ForEach-Object { $_.ToString() }) -join '; '
            throw "编译哨兵 PE 程序失败：$errs"
        }
    } finally {
        $provider.Dispose()
    }
}

# 用原生 TCP 发送 HTTP 请求，不经过 HttpWebRequest 异常封装，便于验证 /proof/、CSP 响应头与 403 拦截。
function Invoke-RawHttp {
    param(
        [Parameter(Mandatory = $true)][int]$Port,
        [string]$Method = 'GET',
        [string]$Path = '/',
        [hashtable]$Headers = @{},
        [string]$Body = ''
    )

    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        if (-not $iar.AsyncWaitHandle.WaitOne(5000)) {
            throw "连接 127.0.0.1:$Port 超时"
        }
        $client.EndConnect($iar)
        $client.ReceiveTimeout = 30000
        $client.SendTimeout = 10000
        $stream = $client.GetStream()

        $bodyBytes = [System.Text.Encoding]::UTF8.GetBytes($Body)
        $reqBuilder = New-Object System.Text.StringBuilder
        [void]$reqBuilder.Append("$Method $Path HTTP/1.1`r`n")
        [void]$reqBuilder.Append("Host: 127.0.0.1:$Port`r`n")
        foreach ($hk in $Headers.Keys) {
            [void]$reqBuilder.Append("${hk}: $($Headers[$hk])`r`n")
        }
        if ($Method -eq 'POST' -or $bodyBytes.Length -gt 0) {
            [void]$reqBuilder.Append("Content-Type: application/json`r`n")
            [void]$reqBuilder.Append("Content-Length: $($bodyBytes.Length)`r`n")
        }
        [void]$reqBuilder.Append("Connection: close`r`n`r`n")
        $headBytes = [System.Text.Encoding]::ASCII.GetBytes($reqBuilder.ToString())

        $stream.Write($headBytes, 0, $headBytes.Length)
        if ($bodyBytes.Length -gt 0) {
            $stream.Write($bodyBytes, 0, $bodyBytes.Length)
        }
        $stream.Flush()

        $ms = New-Object System.IO.MemoryStream
        $buf = New-Object byte[] 8192
        while ($true) {
            $read = 0
            try {
                $read = $stream.Read($buf, 0, $buf.Length)
            } catch {
                break
            }
            if ($read -le 0) { break }
            $ms.Write($buf, 0, $read)
        }
        $allBytes = $ms.ToArray()
        if ($allBytes.Length -eq 0) {
            return [PSCustomObject]@{
                Dropped    = $true
                StatusCode = 0
                Headers    = @{}
                RawHead    = ''
                Body       = ''
                Json       = $null
            }
        }

        $rawText = [System.Text.Encoding]::UTF8.GetString($allBytes)
        $sepIdx = $rawText.IndexOf("`r`n`r`n")
        $rawHead = if ($sepIdx -ge 0) { $rawText.Substring(0, $sepIdx) } else { $rawText }
        $respBody = if ($sepIdx -ge 0) { $rawText.Substring($sepIdx + 4) } else { '' }

        $statusCode = 0
        $headLines = $rawHead -split "`r`n"
        if ($headLines.Count -gt 0 -and $headLines[0] -match '^HTTP/1\.[01]\s+(\d{3})') {
            $statusCode = [int]$Matches[1]
        }
        $respHeaders = @{}
        for ($i = 1; $i -lt $headLines.Count; $i++) {
            $colon = $headLines[$i].IndexOf(':')
            if ($colon -gt 0) {
                $hName = $headLines[$i].Substring(0, $colon).Trim().ToLowerInvariant()
                $hVal = $headLines[$i].Substring($colon + 1).Trim()
                $respHeaders[$hName] = $hVal
            }
        }

        $parsedJson = $null
        if ($respHeaders['content-type'] -like '*application/json*' -and -not [string]::IsNullOrWhiteSpace($respBody)) {
            try { $parsedJson = $respBody | ConvertFrom-Json } catch {}
        }

        return [PSCustomObject]@{
            Dropped    = $false
            StatusCode = $statusCode
            Headers    = $respHeaders
            RawHead    = $rawHead
            Body       = $respBody
            Json       = $parsedJson
        }
    } finally {
        $client.Close()
    }
}

function Start-CodamendWeb {
    param(
        [Parameter(Mandatory = $true)][string]$Bin,
        [Parameter(Mandatory = $true)][string]$CodamendHome,
        [int]$TimeoutSec = 20
    )

    if (-not (Test-Path -LiteralPath $CodamendHome)) {
        New-Item -ItemType Directory -Force -Path $CodamendHome | Out-Null
    }
    $openJsonPath = Join-Path $CodamendHome 'open.json'
    $logOut = Join-Path $CodamendHome 'web-stdout.log'
    $logErr = Join-Path $CodamendHome 'web-stderr.log'

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Bin
    $psi.Arguments = 'open --no-browser'
    $psi.WorkingDirectory = $env:USERPROFILE
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.EnvironmentVariables['CODAMEND_HOME'] = $CodamendHome
    $psi.EnvironmentVariables['NO_COLOR'] = '1'

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()

    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path -LiteralPath $openJsonPath) {
            try {
                $info = Get-Content -LiteralPath $openJsonPath -Raw -Encoding UTF8 | ConvertFrom-Json
                if ($null -ne $info -and $info.port -gt 0 -and -not [string]::IsNullOrEmpty($info.token)) {
                    $ping = Invoke-RawHttp -Port ([int]$info.port) -Method 'GET' -Path '/'
                    if ($ping.StatusCode -eq 200) {
                        return [PSCustomObject]@{
                            Process      = $proc
                            Port         = [int]$info.port
                            Token        = [string]$info.token
                            Version      = [string]$info.version
                            Url          = "http://127.0.0.1:$($info.port)/#$($info.token)"
                            CodamendHome = $CodamendHome
                            OpenJsonPath = $openJsonPath
                            LogOut       = $logOut
                            LogErr       = $logErr
                        }
                    }
                }
            } catch {}
        }
        if ($proc.HasExited) {
            $so = $proc.StandardOutput.ReadToEnd()
            $se = $proc.StandardError.ReadToEnd()
            throw "codamend open 提前退出（ExitCode=$($proc.ExitCode)）：STDOUT=$so STDERR=$se"
        }
        Start-Sleep -Milliseconds 150
    }
    try { $proc.Kill() } catch {}
    throw "等待 codamend open 启动超时（${TimeoutSec}s）"
}

function Get-WebViewData($Server) {
    # 主视图接口为 POST /api/overview；若同时开放了 /api/view 也一并支持核验
    $resp = Invoke-RawHttp -Port $Server.Port -Method 'POST' -Path '/api/overview' -Headers @{ 'X-Token' = $Server.Token } -Body '{}'
    if ($resp.StatusCode -eq 200 -and $null -ne $resp.Json) {
        return $resp.Json
    }
    $alt = Invoke-RawHttp -Port $Server.Port -Method 'POST' -Path '/api/view' -Headers @{ 'X-Token' = $Server.Token } -Body '{}'
    if ($alt.StatusCode -eq 200 -and $null -ne $alt.Json) {
        return $alt.Json
    }
    throw "获取网页视图数据失败：/api/overview status=$($resp.StatusCode) body=$($resp.Body)"
}

function Wait-WebOverview {
    param(
        [Parameter(Mandatory = $true)]$Server,
        [Parameter(Mandatory = $true)][scriptblock]$Predicate,
        [int]$TimeoutSec = 180
    )

    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    $lastView = $null
    while ((Get-Date) -lt $deadline) {
        try {
            $lastView = Get-WebViewData -Server $Server
            if ($null -ne $lastView) {
                $ok = & $Predicate $lastView
                if ($ok) {
                    return $lastView
                }
            }
        } catch {}
        Start-Sleep -Milliseconds 350
    }
    $stateResp = Invoke-RawHttp -Port $Server.Port -Method 'POST' -Path '/api/state' -Headers @{ 'X-Token' = $Server.Token } -Body '{}'
    throw "等待网页盘点状态超时（${TimeoutSec}s）：state=$($stateResp.Body)"
}

function Request-WebRescan($Server, [int]$TimeoutSec = 180) {
    $before = Get-WebViewData -Server $Server
    $prevAt = if ($null -ne $before -and $before.PSObject.Properties['at']) { [string]$before.at } else { '' }
    $scanResp = Invoke-RawHttp -Port $Server.Port -Method 'POST' -Path '/api/scan' -Headers @{ 'X-Token' = $Server.Token } -Body '{}'
    if ($scanResp.StatusCode -ne 200) {
        throw "触发 /api/scan 失败：$($scanResp.StatusCode) $($scanResp.Body)"
    }
    return (Wait-WebOverview -Server $Server -TimeoutSec $TimeoutSec -Predicate {
        param($o)
        (-not [string]::IsNullOrEmpty([string]$o.at)) -and ([string]$o.at -gt $prevAt)
    })
}

function Stop-CodamendWeb($Server, [int]$WaitSec = 15) {
    if ($null -eq $Server -or $null -eq $Server.Process) { return $true }
    if (-not $Server.Process.HasExited) {
        try {
            [void](Invoke-RawHttp -Port $Server.Port -Method 'POST' -Path '/api/quit' -Headers @{ 'X-Token' = $Server.Token } -Body '{}')
        } catch {}
        if (-not $Server.Process.WaitForExit($WaitSec * 1000)) {
            try { $Server.Process.Kill() } catch {}
            return $false
        }
    }
    return $true
}
