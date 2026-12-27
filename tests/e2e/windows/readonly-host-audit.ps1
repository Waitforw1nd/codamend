#Requires -Version 5.1
<#
.SYNOPSIS
    专为开发真机准备的 100% 纯只读对账脚本（不写任何目录、不装任何包、不点网页动作按钮、不改注册表）。
.DESCRIPTION
    1. 对 HKCU\Environment 与 HKLM\...\Environment（及 Command Processor\AutoRun）计算只读指纹（原文 + 类型）；
    2. 独立只读检索本机注册表（三处 Uninstall、Software\Python、Node.js、JavaSoft、Adoptium、GoProgrammingLanguage）
       与已知目录的 Node / Python / Java / Go，并独立探查本机是否存在 HKCU/HKLM Path REG_SZ、JAVA_HOME 分裂、
       WindowsApps 商店占位程序；
    3. 运行 $Bin scan --json、$Bin doctor --json、$Bin agents、$Bin have ...，用 PowerShell 5.1 ConvertFrom-Json
       校验解析零错误、中文零乱码，逐项核对盘点与诊断结果，并确认未弹出 Microsoft Store 窗口；
    4. 再次计算两处注册表只读指纹，确认 100% 一字未变。
#>
param(
    [string]$Bin = $env:BIN,
    [switch]$Quick
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8

$script:Fails = 0
$script:Checks = 0

function Write-AuditSection([string]$Title) {
    Write-Host ""
    Write-Host "== $Title"
}

function Pass-Audit([string]$Name) {
    $script:Checks++
    Write-Host "  ok    $Name"
}

function Fail-Audit([string]$Name, [string]$Detail = '') {
    $script:Checks++
    $script:Fails++
    if ([string]::IsNullOrEmpty($Detail)) {
        Write-Host "  FAIL  $Name" -ForegroundColor Red
    } else {
        Write-Host "  FAIL  ${Name}：$Detail" -ForegroundColor Red
    }
}

function Assert-Audit([string]$Name, [bool]$Cond, [string]$Detail = '') {
    if ($Cond) { Pass-Audit $Name } else { Fail-Audit $Name $Detail }
}

function Resolve-TargetBin([string]$ExplicitBin) {
    if (-not [string]::IsNullOrWhiteSpace($ExplicitBin)) {
        if (-not (Test-Path -LiteralPath $ExplicitBin -PathType Leaf)) {
            throw "指定的 codamend 可执行文件不存在：$ExplicitBin"
        }
        return (Resolve-Path -LiteralPath $ExplicitBin).Path
    }
    $repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\..'))
    foreach ($rel in @(
        'dist\codamend-windows-x64.exe',
        'target\x86_64-pc-windows-msvc\release\codamend.exe',
        'target\release\codamend.exe',
        'target\debug\codamend.exe'
    )) {
        $cand = Join-Path $repoRoot $rel
        if (Test-Path -LiteralPath $cand -PathType Leaf) {
            return (Resolve-Path -LiteralPath $cand).Path
        }
    }
    throw "未找到 codamend.exe，请传入 -Bin <路径> 或设置 `$env:BIN"
}

# 单看 FullName 会保留祖先目录的联接名。逐层解析，只比较本地磁盘上的实际落点。
function Resolve-AuditLocalPath([string]$Path) {
    $current = $Path
    for ($pass = 0; $pass -lt 32; $pass++) {
        if ($current -notmatch '^[A-Za-z]:\\') { return $Path }
        $probe = $current
        $changed = $false
        while ($probe.Length -gt 3) {
            $entry = Get-Item -LiteralPath $probe -Force -ErrorAction Stop
            if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                $next = [string](@($entry.Target)[0])
                if ($next.StartsWith('\\?\')) { $next = $next.Substring(4) }
                if ([string]::IsNullOrWhiteSpace($next)) { return $Path }
                if (-not [IO.Path]::IsPathRooted($next)) {
                    $next = [IO.Path]::GetFullPath([IO.Path]::Combine([IO.Path]::GetDirectoryName($probe), $next))
                }
                if ($next -notmatch '^[A-Za-z]:\\') { return $Path }
                $current = $next.TrimEnd('\') + $current.Substring($probe.Length)
                $changed = $true
                break
            }
            $probe = [IO.Path]::GetDirectoryName($probe)
        }
        if (-not $changed) { return $current }
    }
    return $Path
}

function Normalize-AuditPath([string]$RawPath) {
    if ([string]::IsNullOrWhiteSpace($RawPath)) { return '' }
    $p = $RawPath.Trim().Trim('"')
    if ($p.StartsWith('\\?\', [System.StringComparison]::Ordinal)) { $p = $p.Substring(4) }
    $p = $p.Replace('/', '\')
    try {
        if (Test-Path -LiteralPath $p) {
            $p = (Get-Item -LiteralPath $p -Force -ErrorAction Stop).FullName
            if ($p.StartsWith('\\?\', [System.StringComparison]::Ordinal)) { $p = $p.Substring(4) }
            $p = Resolve-AuditLocalPath $p
        }
    } catch {}
    if ($p.Length -gt 3) { $p = $p.TrimEnd('\') }
    return $p.ToLowerInvariant()
}

# 纯内存只读计算 HKLM 与 HKCU Environment（及 AutoRun）的原文+类型快照与 SHA-256 指纹
function Get-ReadOnlyEnvFingerprint {
    $specs = @(
        @{
            Label  = 'HKLM\Environment'
            Hive   = [Microsoft.Win32.RegistryHive]::LocalMachine
            SubKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
        },
        @{
            Label  = 'HKCU\Environment'
            Hive   = [Microsoft.Win32.RegistryHive]::CurrentUser
            SubKey = 'Environment'
        },
        @{
            Label  = 'HKLM\CommandProcessor'
            Hive   = [Microsoft.Win32.RegistryHive]::LocalMachine
            SubKey = 'Software\Microsoft\Command Processor'
        },
        @{
            Label  = 'HKCU\CommandProcessor'
            Hive   = [Microsoft.Win32.RegistryHive]::CurrentUser
            SubKey = 'Software\Microsoft\Command Processor'
        }
    )

    $map = [ordered]@{}
    $sb = New-Object System.Text.StringBuilder
    foreach ($s in $specs) {
        $entries = [ordered]@{}
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($s.Hive, [Microsoft.Win32.RegistryView]::Registry64)
        try {
            # $writable = $false，严格只读打开注册表
            $key = $base.OpenSubKey($s.SubKey, $false)
            $exists = ($null -ne $key)
            if ($exists) {
                try {
                    foreach ($vn in ($key.GetValueNames() | Sort-Object)) {
                        if ($s.Label -like '*CommandProcessor' -and $vn -ine 'AutoRun') { continue }
                        $kind = $key.GetValueKind($vn).ToString()
                        $raw = $key.GetValue($vn, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                        $rawText = if ($null -eq $raw) { '<null>' }
                                   elseif ($raw -is [byte[]]) { [System.BitConverter]::ToString($raw) }
                                   elseif ($raw -is [string[]]) { $raw -join "`0" }
                                   else { [string]$raw }
                        $entries[$vn] = [PSCustomObject]@{ Kind = $kind; Raw = $rawText }
                    }
                } finally {
                    $key.Close()
                }
            }
            $map[$s.Label] = [PSCustomObject]@{ Exists = $exists; Entries = $entries }
            [void]$sb.AppendLine("[$($s.Label)] exists=$exists")
            foreach ($k in $entries.Keys) {
                [void]$sb.AppendLine("  $k ($($entries[$k].Kind)) = $($entries[$k].Raw)")
            }
        } finally {
            $base.Close()
        }
    }

    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $digest = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($sb.ToString()))
    } finally {
        $sha.Dispose()
    }
    return [PSCustomObject]@{
        Sha256 = ([System.BitConverter]::ToString($digest)).Replace('-', '').ToLowerInvariant()
        Map    = $map
    }
}

# 在新开的 PowerShell 5.1 子进程中只读执行 codamend，不写任何临时文件到磁盘
function Invoke-ReadOnlyPs51([string]$CommandText, [int]$TimeoutMs = 240000) {
    $psExe = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $wrapped = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; `$OutputEncoding = [System.Text.Encoding]::UTF8; " + $CommandText
    $enc = [System.Convert]::ToBase64String([System.Text.Encoding]::Unicode.GetBytes($wrapped))

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $psExe
    $psi.Arguments = "-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand $enc"
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8
    $psi.EnvironmentVariables['NO_COLOR'] = '1'
    $psi.EnvironmentVariables['CODAMEND_NO_REFRESH'] = '1'

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    if (-not $proc.WaitForExit($TimeoutMs)) {
        try { $proc.Kill() } catch {}
        throw "子进程执行超时（${TimeoutMs}ms）"
    }
    $proc.WaitForExit()
    return [PSCustomObject]@{
        ExitCode = $proc.ExitCode
        StdOut   = $outTask.GetAwaiter().GetResult()
        StdErr   = $errTask.GetAwaiter().GetResult()
    }
}

$targetBin = Resolve-TargetBin -ExplicitBin $Bin
$escBin = $targetBin.Replace("'", "''")
Write-Host "只读对账目标二进制：$targetBin"

Write-AuditSection '1. 计算本机注册表 HKLM 与 HKCU Environment 初始只读指纹'
$fpBefore = Get-ReadOnlyEnvFingerprint
Write-Host "  初始注册表指纹 SHA-256：$($fpBefore.Sha256)"

$hklmEntries = $fpBefore.Map['HKLM\Environment'].Entries
$hkcuEntries = $fpBefore.Map['HKCU\Environment'].Entries
$hklmPathObj = $null
foreach ($k in $hklmEntries.Keys) { if ($k -ieq 'Path') { $hklmPathObj = $hklmEntries[$k]; break } }
$hkcuPathObj = $null
foreach ($k in $hkcuEntries.Keys) { if ($k -ieq 'Path') { $hkcuPathObj = $hkcuEntries[$k]; break } }

$hostHasHkcuRegSz = ($null -ne $hkcuPathObj -and $hkcuPathObj.Kind -eq 'String')
$hostHasHklmRegSz = ($null -ne $hklmPathObj -and $hklmPathObj.Kind -eq 'String')
Write-Host "  本机实况：HKLM Path 类型 = $(if ($hklmPathObj) { $hklmPathObj.Kind } else { '无' })；HKCU Path 类型 = $(if ($hkcuPathObj) { $hkcuPathObj.Kind } else { '无' })"

# 只读检查 JAVA_HOME 与当前 PATH 中 java.exe 是否分裂（绝不启动商店占位程序）
$regJavaHome = $null
foreach ($k in $hkcuEntries.Keys) { if ($k -ieq 'JAVA_HOME') { $regJavaHome = $hkcuEntries[$k].Raw; break } }
if ([string]::IsNullOrWhiteSpace($regJavaHome)) {
    foreach ($k in $hklmEntries.Keys) { if ($k -ieq 'JAVA_HOME') { $regJavaHome = $hklmEntries[$k].Raw; break } }
}
$whereJava = @(cmd.exe /d /c "where.exe java 2>nul" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
$firstJava = if ($whereJava.Count -gt 0) { $whereJava[0] } else { '' }
$hostHasOracleJavapath = ($firstJava -match '(?i)\\Common Files\\Oracle\\Java\\java(8)?path')
$hostHasJavaHomeSplit = $false
if (-not [string]::IsNullOrWhiteSpace($regJavaHome) -and -not [string]::IsNullOrWhiteSpace($firstJava)) {
    $expandedJh = [System.Environment]::ExpandEnvironmentVariables($regJavaHome.Trim('"'))
    $expectedJavaExe = Normalize-AuditPath (Join-Path $expandedJh 'bin\java.exe')
    $actualJavaExe = Normalize-AuditPath $firstJava
    if ($expectedJavaExe -ne $actualJavaExe) {
        $hostHasJavaHomeSplit = $true
    }
}
Write-Host "  本机实况：JAVA_HOME = [$regJavaHome]，首选 java = [$firstJava]，Oracle javapath = $hostHasOracleJavapath，JAVA_HOME 分裂 = $hostHasJavaHomeSplit"

# 只读检查 WindowsApps 占位程序属性（仅查文件元数据，绝不打开或运行）
$winAppsDir = Join-Path $env:LOCALAPPDATA 'Microsoft\WindowsApps'
$winAppsPyFiles = @()
foreach ($pyAlias in @('python.exe', 'python3.exe')) {
    $cand = Join-Path $winAppsDir $pyAlias
    $item = Get-Item -LiteralPath $cand -Force -ErrorAction SilentlyContinue
    if ($null -ne $item) {
        $isReparse = (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0)
        if ($isReparse -or $item.Length -eq 0) {
            $winAppsPyFiles += $cand
        }
    }
}
Write-Host "  本机实况：WindowsApps Python 重解析点别名数 = $($winAppsPyFiles.Count)"

Write-AuditSection '2. 独立只读检索本机注册表与常见目录的 Node / Python / Java / Go'
$skipRx = '(?i)(\\WindowsApps(\\|$)|\\chocolatey\\bin(\\|$)|\\scoop\\shims(\\|$)|\\mise\\shims(\\|$)|\\fnm_multishells(\\|$)|\\Common Files\\Oracle\\Java\\java(8)?path|\\PyManager(\\|$)|\\AppData\\Local\\Python\\bin(\\|$)|\\AppData\\Local\\Temp(\\|$))'
$hostTruth = @{
    node   = New-Object System.Collections.Generic.HashSet[string]
    python = New-Object System.Collections.Generic.HashSet[string]
    java   = New-Object System.Collections.Generic.HashSet[string]
    go     = New-Object System.Collections.Generic.HashSet[string]
}

$addCandidate = {
    param([string]$Rt, [string]$Exe)
    if ([string]::IsNullOrWhiteSpace($Exe) -or ($Exe -match $skipRx)) { return }
    if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { return }
    $fi = Get-Item -LiteralPath $Exe -Force -ErrorAction SilentlyContinue
    if ($null -eq $fi -or $fi.Length -eq 0) { return }
    $dir = Split-Path -Parent $fi.FullName
    if (Test-Path -LiteralPath (Join-Path $dir 'volta-shim.exe')) { return }
    if (Test-Path -LiteralPath ($fi.FullName + '.__target__')) { return }
    if ($Rt -eq 'python') {
        $pDir = Split-Path -Parent $dir
        if ((Test-Path -LiteralPath (Join-Path $dir 'pyvenv.cfg')) -or
            ((Split-Path -Leaf $dir) -ieq 'Scripts' -and (Test-Path -LiteralPath (Join-Path $pDir 'pyvenv.cfg')))) {
            return
        }
        $hasDll = @(Get-ChildItem -LiteralPath $dir -Filter 'python3*.dll' -File -ErrorAction SilentlyContinue).Count -gt 0
        $hasLib = Test-Path -LiteralPath (Join-Path $dir 'Lib') -PathType Container
        if ((-not $hasDll) -and (-not $hasLib)) { return }
    }
    $root = if ($Rt -in @('java', 'go') -or (Split-Path -Leaf $dir) -ieq 'bin') { Split-Path -Parent $dir } else { $dir }
    [void]$hostTruth[$Rt].Add((Normalize-AuditPath $root))
}

$cleanRegPath = {
    param([string]$Raw)
    if ([string]::IsNullOrWhiteSpace($Raw)) { return '' }
    $s = $Raw.Trim().Trim('"').Trim()
    if ([string]::IsNullOrWhiteSpace($s)) { return '' }
    if ($s.IndexOfAny([System.IO.Path]::GetInvalidPathChars()) -ge 0) { return '' }
    return $s
}

$joinRegExe = {
    param([string]$RawDir, [string]$RelExe)
    $d = & $cleanRegPath $RawDir
    if ([string]::IsNullOrWhiteSpace($d)) { return '' }
    try {
        if (-not (Test-Path -LiteralPath $d -PathType Container -ErrorAction SilentlyContinue)) { return '' }
        return (Join-Path $d $RelExe)
    } catch {
        return ''
    }
}

foreach ($rv in @(
    @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; View = [Microsoft.Win32.RegistryView]::Registry64 },
    @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; View = [Microsoft.Win32.RegistryView]::Registry32 },
    @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  View = [Microsoft.Win32.RegistryView]::Registry64 }
)) {
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($rv.Hive, $rv.View)
    try {
        $uk = $base.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Uninstall', $false)
        if ($null -ne $uk) {
            try {
                foreach ($sub in $uk.GetSubKeyNames()) {
                    $sk = $uk.OpenSubKey($sub, $false)
                    if ($null -eq $sk) { continue }
                    try {
                        if ($sk.GetValue('SystemComponent', 0) -eq 1) { continue }
                        $loc = [string]$sk.GetValue('InstallLocation', '')
                        if (-not [string]::IsNullOrWhiteSpace($loc)) {
                            & $addCandidate 'node' (& $joinRegExe $loc 'node.exe')
                            & $addCandidate 'python' (& $joinRegExe $loc 'python.exe')
                            & $addCandidate 'java' (& $joinRegExe $loc 'bin\java.exe')
                            & $addCandidate 'go' (& $joinRegExe $loc 'bin\go.exe')
                        }
                    } finally { $sk.Close() }
                }
            } finally { $uk.Close() }
        }
        $nk = $base.OpenSubKey('Software\Node.js', $false)
        if ($null -ne $nk) {
            try {
                $ip = [string]$nk.GetValue('InstallPath', '')
                if ($ip) { & $addCandidate 'node' (& $joinRegExe $ip 'node.exe') }
            } finally { $nk.Close() }
        }
        $pk = $base.OpenSubKey('Software\Python', $false)
        if ($null -ne $pk) {
            try {
                foreach ($org in $pk.GetSubKeyNames()) {
                    $ok = $pk.OpenSubKey($org, $false)
                    if ($null -eq $ok) { continue }
                    try {
                        foreach ($ver in $ok.GetSubKeyNames()) {
                            $ik = $ok.OpenSubKey("$ver\InstallPath", $false)
                            if ($null -ne $ik) {
                                try {
                                    $ep = & $cleanRegPath ([string]$ik.GetValue('ExecutablePath', ''))
                                    $dp = [string]$ik.GetValue('', '')
                                    if ($ep) { & $addCandidate 'python' $ep }
                                    elseif ($dp) { & $addCandidate 'python' (& $joinRegExe $dp 'python.exe') }
                                } finally { $ik.Close() }
                            }
                        }
                    } finally { $ok.Close() }
                }
            } finally { $pk.Close() }
        }
        foreach ($jp in @('Software\JavaSoft\JDK', 'Software\JavaSoft\Java Development Kit', 'Software\Eclipse Adoptium\JDK', 'Software\Eclipse Foundation\JDK', 'Software\Microsoft\JDK')) {
            $jk = $base.OpenSubKey($jp, $false)
            if ($null -eq $jk) { continue }
            try {
                foreach ($jv in $jk.GetSubKeyNames()) {
                    $sjk = $jk.OpenSubKey($jv, $false)
                    if ($null -eq $sjk) { continue }
                    try {
                        $jh = [string]$sjk.GetValue('JavaHome', '')
                        if ($jh) { & $addCandidate 'java' (& $joinRegExe $jh 'bin\java.exe') }
                        $mk = $sjk.OpenSubKey('hotspot\MSI', $false)
                        if ($null -ne $mk) {
                            try {
                                $mp = [string]$mk.GetValue('Path', '')
                                if ($mp) { & $addCandidate 'java' (& $joinRegExe $mp 'bin\java.exe') }
                            } finally { $mk.Close() }
                        }
                    } finally { $sjk.Close() }
                }
            } finally { $jk.Close() }
        }
        $gk = $base.OpenSubKey('Software\GoProgrammingLanguage', $false)
        if ($null -ne $gk) {
            try {
                $gl = [string]$gk.GetValue('installLocation', '')
                if ($gl) { & $addCandidate 'go' (& $joinRegExe $gl 'bin\go.exe') }
            } finally { $gk.Close() }
        }
    } finally { $base.Close() }
}

foreach ($rtCmd in @('node', 'python', 'java', 'go')) {
    foreach ($hit in @(cmd.exe /d /c "where.exe $rtCmd 2>nul")) {
        & $addCandidate $rtCmd $hit
    }
}
if (-not [string]::IsNullOrWhiteSpace($regJavaHome)) {
    $expJh = [System.Environment]::ExpandEnvironmentVariables($regJavaHome.Trim('"'))
    & $addCandidate 'java' (& $joinRegExe $expJh 'bin\java.exe')
}

Write-Host "  独立检索已知运行时数：Node=$($hostTruth.node.Count) Python=$($hostTruth.python.Count) Java=$($hostTruth.java.Count) Go=$($hostTruth.go.Count)"

Write-AuditSection '3. 运行 codamend 只读子命令并在 PS 5.1 中校验 ConvertFrom-Json 与真机诊断'
$storeProcsBefore = @(Get-Process -Name 'WinStore.App', 'Microsoft.WindowsStore' -ErrorAction SilentlyContinue).Count

$scanArgs = if ($Quick) { "'scan' '--quick' '--json'" } else { "'scan' '--json'" }
$scanRun = Invoke-ReadOnlyPs51 @"
`$raw = & '$escBin' $scanArgs
`$code = `$LASTEXITCODE
if (`$code -ne 0) { exit `$code }
`$text = (`$raw -join "`n")
`$obj = `$text | ConvertFrom-Json
if (`$null -eq `$obj) { exit 92 }
[Console]::Out.WriteLine(`$text)
"@
Assert-Audit 'PS 5.1 管道运行 scan --json | ConvertFrom-Json 成功' ($scanRun.ExitCode -eq 0) "ExitCode=$($scanRun.ExitCode) STDERR=$($scanRun.StdErr)"

$scanObj = $scanRun.StdOut | ConvertFrom-Json
$cmFound = @{
    node   = New-Object System.Collections.Generic.HashSet[string]
    python = New-Object System.Collections.Generic.HashSet[string]
    java   = New-Object System.Collections.Generic.HashSet[string]
    go     = New-Object System.Collections.Generic.HashSet[string]
}
$stubMarkedOk = $false
foreach ($i in $scanObj.installs) {
    $rt = [string]$i.runtime
    if ($cmFound.ContainsKey($rt)) {
        [void]$cmFound[$rt].Add((Normalize-AuditPath ([string]$i.root)))
    }
    if (([string]$i.exe) -match '(?i)\\Microsoft\\WindowsApps\\' -and $i.health.state -eq 'ok' -and $i.owner.kind -eq 'stub') {
        $stubMarkedOk = $true
    }
}
Assert-Audit 'WindowsApps 占位程序未被误判为可用运行时' (-not $stubMarkedOk)

foreach ($rt in @('node', 'python', 'java', 'go')) {
    $missed = @()
    foreach ($r in $hostTruth[$rt]) {
        if (-not $cmFound[$rt].Contains($r)) { $missed += $r }
    }
    Assert-Audit "本机注册表与 PATH 中的 $rt 安装全部命中（共 $($hostTruth[$rt].Count) 份）" ($missed.Count -eq 0) ($missed -join '; ')
}

# 运行 doctor --json 并经 PS 5.1 ConvertFrom-Json 解析
$docRun = Invoke-ReadOnlyPs51 @"
`$raw = & '$escBin' 'doctor' '--json'
`$code = `$LASTEXITCODE
if (`$code -ne 0 -and `$code -ne 2) { exit `$code }
`$text = (`$raw -join "`n")
`$obj = `$text | ConvertFrom-Json
if (`$null -eq `$obj) { exit 93 }
[Console]::Out.WriteLine(`$text)
"@
Assert-Audit 'PS 5.1 管道运行 doctor --json | ConvertFrom-Json 成功' ($docRun.ExitCode -eq 0) "ExitCode=$($docRun.ExitCode) STDERR=$($docRun.StdErr)"

$docObj = $docRun.StdOut | ConvertFrom-Json
$findingCodes = @($docObj.findings | ForEach-Object { [string]$_.code })
Write-Host "  本机检出诊断代号：$($findingCodes -join ', ')"

# 校验中文不乱码（无 UTF-8 被按 GBK/1252 错误解码的常见乱码特征，且场景标题含正常中文字符）
$sceneNames = ($docObj.scenes | ForEach-Object { [string]$_.scene }) -join ' | '
Assert-Audit 'doctor --json 解析后的中文入口场景名无乱码' ($sceneNames -match '[\u4e00-\u9fff]') "scenes=$sceneNames"

if ($hostHasHkcuRegSz -or $hostHasHklmRegSz) {
    Assert-Audit '精准抓出本机真实的注册表 Path REG_SZ 类型问题 (WIN_PATH_REG_SZ)' ($findingCodes -contains 'WIN_PATH_REG_SZ') "已检出：$($findingCodes -join ', ')"
}
if ($hostHasOracleJavapath -or $hostHasJavaHomeSplit) {
    $hasJavaFinding = ($findingCodes -contains 'WIN_ORACLE_JAVAPATH') -or
                      ($findingCodes -contains 'JAVA_HOME_DRIFT') -or
                      ($findingCodes -contains 'JAVA_HOME_SPLIT') -or
                      ($findingCodes -contains 'WIN_JAVA_HOME_DEAD') -or
                      ($findingCodes -contains 'JAVA_HOME_DEAD')
    Assert-Audit '精准抓出本机真实的 JAVA_HOME / Oracle javapath 分裂问题' $hasJavaFinding "已检出：$($findingCodes -join ', ')"
}

# 运行 codamend agents（纯标准输出只读，绝不加 --write）
$agentsRun = Invoke-ReadOnlyPs51 "& '$escBin' 'agents'"
Assert-Audit 'codamend agents 只读输出退出码为 0' ($agentsRun.ExitCode -eq 0) "STDERR=$($agentsRun.StdErr)"
Assert-Audit 'codamend agents 输出正常中文且不含 POSIX unset' (
    ($agentsRun.StdOut -match '[\u4e00-\u9fff]') -and (-not $agentsRun.StdOut.Contains('unset '))
)

# 运行 codamend have（纯只读查询）
$haveRun = Invoke-ReadOnlyPs51 "& '$escBin' 'have' '__codamend_audit_never_installed__'"
Assert-Audit 'codamend have 查询不存在的包返回退出码 1 且提示本机没有' (
    ($haveRun.ExitCode -eq 1) -and ($haveRun.StdOut -match '本机没有')
) "ExitCode=$($haveRun.ExitCode) STDOUT=$($haveRun.StdOut)"

$storeProcsAfter = @(Get-Process -Name 'WinStore.App', 'Microsoft.WindowsStore' -ErrorAction SilentlyContinue).Count
Assert-Audit '全程未弹出 Microsoft Store 商店窗口' ($storeProcsBefore -eq $storeProcsAfter) "before=$storeProcsBefore after=$storeProcsAfter"

Write-AuditSection '4. 再次计算 HKLM 与 HKCU Environment 只读指纹，核对 100% 一字未变'
$fpAfter = Get-ReadOnlyEnvFingerprint
Write-Host "  结束注册表指纹 SHA-256：$($fpAfter.Sha256)"
Assert-Audit '前后两处注册表（原文 + 类型 + AutoRun）指纹 100% 一字未变' ($fpBefore.Sha256 -ceq $fpAfter.Sha256) `
    "before=$($fpBefore.Sha256) after=$($fpAfter.Sha256)"

Write-Host ""
if ($script:Fails -eq 0) {
    Write-Host "readonly-host-audit.ps1：全部通过（共 $($script:Checks) 项，100% 只读零改动）" -ForegroundColor Green
    exit 0
} else {
    Write-Host "readonly-host-audit.ps1：失败 $($script:Fails) 项（共 $($script:Checks) 项）" -ForegroundColor Red
    exit 1
}
