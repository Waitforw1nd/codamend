param(
    [ValidateSet('manual', 'winget', 'choco')]
    [string]$Mode = 'manual'
)

# 红线自拦：严禁在非一次性真机环境执行安装/卸载操作
if ($env:GITHUB_ACTIONS -ne 'true' -and $env:CODAMEND_EPHEMERAL -ne '1') {
    Write-Error "REFUSING TO RUN: probe-installers.ps1 modifies installed software and MUST only run in GitHub Actions (GITHUB_ACTIONS=true) or an ephemeral sandbox!"
    exit 1
}

$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$WorkDir = Join-Path $env:TEMP "codamend-probe-installers-$Mode"
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

Write-Output "================================================================"
Write-Output "CODAMEND INSTALLERS PROBE | MODE = $Mode | OS = $([Environment]::OSVersion)"
Write-Output "USER = $([Security.Principal.WindowsIdentity]::GetCurrent().Name)"
Write-Output "================================================================"

function ConvertTo-PackedGuid {
    param([string]$GuidText)
    if ($GuidText -notmatch '^\{([0-9A-Fa-f]{8})-([0-9A-Fa-f]{4})-([0-9A-Fa-f]{4})-([0-9A-Fa-f]{2})([0-9A-Fa-f]{2})-([0-9A-Fa-f]{12})\}$') {
        return $null
    }
    $rev = { param([string]$s) $arr = $s.ToCharArray(); [Array]::Reverse($arr); -join $arr }
    $p1 = & $rev $Matches[1]
    $p2 = & $rev $Matches[2]
    $p3 = & $rev $Matches[3]
    $p4 = (& $rev $Matches[4]) + (& $rev $Matches[5])
    $p5 = ''
    for ($i = 0; $i -lt 12; $i += 2) {
        $p5 += (& $rev $Matches[6].Substring($i, 2))
    }
    return ($p1 + $p2 + $p3 + $p4 + $p5).ToUpperInvariant()
}

function Get-UninstallSnapshot {
    $roots = @(
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Path = 'Software\Microsoft\Windows\CurrentVersion\Uninstall'; Label = 'HKLM64' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Path = 'Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall'; Label = 'HKLM_WOW6432' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Path = 'Software\Microsoft\Windows\CurrentVersion\Uninstall'; Label = 'HKCU' }
    )
    $map = @{}
    foreach ($r in $roots) {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($r.Hive, [Microsoft.Win32.RegistryView]::Registry64)
        $uk = $base.OpenSubKey($r.Path, $false)
        if ($null -ne $uk) {
            foreach ($sub in $uk.GetSubKeyNames()) {
                $sk = $uk.OpenSubKey($sub, $false)
                if ($null -eq $sk) { continue }
                $props = [ordered]@{}
                foreach ($vn in ($sk.GetValueNames() | Sort-Object)) {
                    $kind = $sk.GetValueKind($vn).ToString()
                    $raw = $sk.GetValue($vn, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                    if ($raw -is [array]) { $raw = ($raw -join ' | ') }
                    $dispName = if ($vn -eq '') { '(Default)' } else { $vn }
                    $props[$dispName] = "($kind) $raw"
                }
                $map["[$($r.Label)] $($r.Path)\$sub"] = $props
                $sk.Dispose()
            }
            $uk.Dispose()
        }
        $base.Dispose()
    }
    return $map
}

function Show-UninstallDiff {
    param($Before, $After, [string]$Title)
    Write-Output "`n>>> UNINSTALL REGISTRY DIFF: $Title <<<"
    $addedOrChanged = 0
    foreach ($k in ($After.Keys | Sort-Object)) {
        $isNew = -not $Before.ContainsKey($k)
        $isChanged = $false
        if (-not $isNew) {
            $bJson = ($Before[$k] | ConvertTo-Json -Compress)
            $aJson = ($After[$k] | ConvertTo-Json -Compress)
            $isChanged = ($bJson -ne $aJson)
        }
        if ($isNew -or $isChanged) {
            $addedOrChanged++
            $tag = if ($isNew) { 'NEW' } else { 'MODIFIED' }
            Write-Output "--- ($tag) $k ---"
            $props = $After[$k]
            foreach ($pn in $props.Keys) {
                Write-Output ("  {0} = {1}" -f $pn, $props[$pn])
            }
            # 若是 MSI GUID，同时查 Installer\UserData\S-1-5-18\Products\<Packed>\InstallProperties
            $leaf = ($k -split '\\')[-1]
            $packed = ConvertTo-PackedGuid $leaf
            if ($null -ne $packed) {
                $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
                $ip = $base.OpenSubKey("Software\Microsoft\Windows\CurrentVersion\Installer\UserData\S-1-5-18\Products\$packed\InstallProperties", $false)
                if ($null -ne $ip) {
                    $il = $ip.GetValue('InstallLocation', '<absent>')
                    $is = $ip.GetValue('InstallSource', '<absent>')
                    $lp = $ip.GetValue('LocalPackage', '<absent>')
                    Write-Output ("  [MSI UserData S-1-5-18\{0}] InstallLocation='{1}' | InstallSource='{2}' | LocalPackage='{3}'" -f $packed, $il, $is, $lp)
                    $ip.Dispose()
                }
                $base.Dispose()
            }
        }
    }
    if ($addedOrChanged -eq 0) {
        Write-Output "  (No new or modified Uninstall entries)"
    }
}

function Dump-RegKeyRecursive {
    param(
        [Microsoft.Win32.RegistryKey]$BaseKey,
        [string]$SubPath,
        [string]$Label,
        [int]$MaxDepth = 6,
        [int]$Depth = 0
    )
    if ($Depth -gt $MaxDepth) { return }
    $k = $BaseKey.OpenSubKey($SubPath, $false)
    if ($null -eq $k) { return }
    try {
        Write-Output "[$Label\$SubPath]"
        foreach ($vn in ($k.GetValueNames() | Sort-Object)) {
            $kind = $k.GetValueKind($vn)
            $raw = $k.GetValue($vn, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            if ($raw -is [array]) { $raw = ($raw -join ' | ') }
            $dispName = if ($vn -eq '') { '(Default)' } else { $vn }
            Write-Output ("  {0} ({1}) = {2}" -f $dispName, $kind, $raw)
        }
        foreach ($sk in ($k.GetSubKeyNames() | Sort-Object)) {
            if ($sk -in @('Classes', 'Clients', 'Policies', 'RegisteredApplications')) { continue }
            $childPath = if ($SubPath -eq '') { $sk } else { "$SubPath\$sk" }
            Dump-RegKeyRecursive -BaseKey $BaseKey -SubPath $childPath -Label $Label -MaxDepth $MaxDepth -Depth ($Depth + 1)
        }
    } finally {
        $k.Dispose()
    }
}

function Dump-VendorKeys {
    param([string]$Title)
    Write-Output "`n>>> VENDOR REGISTRY KEYS: $Title <<<"
    $swRoots = @(
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Label = 'HKLM'; Path = 'Software' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Label = 'HKLM'; Path = 'Software\WOW6432Node' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Label = 'HKCU'; Path = 'Software' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Label = 'HKCU'; Path = 'Software\WOW6432Node' }
    )
    $vendorPattern = '(?i)^(\bnode(\.js|js)?\b|openjs|python|pymanager|javasoft|eclipse|adoptium|adoptopenjdk|oracle|corretto|azul|zulu|bellsoft|go|golang|goprogramming.*|chocolatey)$'
    foreach ($sr in $swRoots) {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($sr.Hive, [Microsoft.Win32.RegistryView]::Registry64)
        $sk = $base.OpenSubKey($sr.Path, $false)
        if ($null -ne $sk) {
            foreach ($m in ($sk.GetSubKeyNames() | Where-Object { $_ -match $vendorPattern } | Sort-Object)) {
                Dump-RegKeyRecursive -BaseKey $base -SubPath "$($sr.Path)\$m" -Label $sr.Label -MaxDepth 6
            }
            foreach ($msSub in @('Microsoft\JDK', 'Microsoft\OpenJDK', 'Microsoft\WinGet')) {
                $testK = $base.OpenSubKey("$($sr.Path)\$msSub", $false)
                if ($null -ne $testK) {
                    $testK.Dispose()
                    Dump-RegKeyRecursive -BaseKey $base -SubPath "$($sr.Path)\$msSub" -Label $sr.Label -MaxDepth 5
                }
            }
            $sk.Dispose()
        }
        $base.Dispose()
    }
    # 同时检查 App Paths
    foreach ($hiveInfo in @(
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Label = 'HKLM' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Label = 'HKCU' }
    )) {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hiveInfo.Hive, [Microsoft.Win32.RegistryView]::Registry64)
        $ap = $base.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\App Paths', $false)
        if ($null -ne $ap) {
            foreach ($sub in ($ap.GetSubKeyNames() | Where-Object { $_ -match '(?i)(node|python|py|java|go|winget|choco)' } | Sort-Object)) {
                Dump-RegKeyRecursive -BaseKey $base -SubPath "Software\Microsoft\Windows\CurrentVersion\App Paths\$sub" -Label $hiveInfo.Label -MaxDepth 2
            }
            $ap.Dispose()
        }
        $base.Dispose()
    }
}

function Get-TopSoftwareNames {
    $set = [System.Collections.Generic.HashSet[string]]::new()
    foreach ($sr in @(
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Label = 'HKLM'; Path = 'Software' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Label = 'HKLM'; Path = 'Software\WOW6432Node' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Label = 'HKCU'; Path = 'Software' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Label = 'HKCU'; Path = 'Software\WOW6432Node' }
    )) {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($sr.Hive, [Microsoft.Win32.RegistryView]::Registry64)
        $sk = $base.OpenSubKey($sr.Path, $false)
        if ($null -ne $sk) {
            foreach ($n in $sk.GetSubKeyNames()) {
                [void]$set.Add("$($sr.Label)\$($sr.Path)\$n")
            }
            $sk.Dispose()
        }
        $base.Dispose()
    }
    return $set
}

function Show-NewTopSoftwareKeys {
    param($BeforeSet, $AfterSet, [string]$Title)
    $diff = @($AfterSet | Where-Object { -not $BeforeSet.Contains($_) } | Sort-Object)
    Write-Output ">>> NEW TOP-LEVEL SOFTWARE KEYS ($Title): $($diff -join ', ')"
    foreach ($entry in $diff) {
        if ($entry -match '^(HKLM|HKCU)\\(.+)$') {
            $hive = if ($Matches[1] -eq 'HKLM') { [Microsoft.Win32.RegistryHive]::LocalMachine } else { [Microsoft.Win32.RegistryHive]::CurrentUser }
            $sub = $Matches[2]
            $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hive, [Microsoft.Win32.RegistryView]::Registry64)
            Dump-RegKeyRecursive -BaseKey $base -SubPath $sub -Label $Matches[1] -MaxDepth 5
            $base.Dispose()
        }
    }
}

function Dump-EnvPaths {
    param([string]$Title)
    Write-Output "`n>>> REGISTRY ENVIRONMENT ($Title) <<<"
    foreach ($pair in @(
        @{ Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; Sub = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'; Label = 'HKLM_ENV' },
        @{ Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  Sub = 'Environment'; Label = 'HKCU_ENV' }
    )) {
        $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($pair.Hive, [Microsoft.Win32.RegistryView]::Registry64)
        $k = $base.OpenSubKey($pair.Sub, $false)
        if ($null -ne $k) {
            foreach ($vn in ($k.GetValueNames() | Where-Object { $_ -match '(?i)^(Path|JAVA_HOME|GOROOT|GOPATH|PYTHON.*)$' } | Sort-Object)) {
                $kind = $k.GetValueKind($vn)
                $raw = $k.GetValue($vn, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                Write-Output "  [$($pair.Label)] $vn ($kind) = $raw"
            }
            $k.Dispose()
        }
        $base.Dispose()
    }
}

function Dump-AllWingetInstalledDbs {
    param([string]$Title)
    Write-Output "`n>>> WINGET installed.db DUMP ($Title) <<<"
    $searchRoots = @(
        "$env:LOCALAPPDATA\Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState",
        "$env:LOCALAPPDATA\Microsoft\WinGet",
        "C:\ProgramData\Microsoft\WinGet",
        "C:\Windows\System32\config\systemprofile\AppData\Local\Microsoft\WinGet"
    )
    $dbs = @()
    foreach ($sr in $searchRoots) {
        if (Test-Path $sr) {
            $dbs += @(Get-ChildItem -Path $sr -Filter 'installed.db' -Recurse -Force -ErrorAction SilentlyContinue)
        }
    }
    if ($dbs.Count -eq 0) {
        Write-Output "  (No installed.db found under standard roots; searching $env:LOCALAPPDATA)"
        $dbs += @(Get-ChildItem -Path $env:LOCALAPPDATA -Filter 'installed.db' -Recurse -Force -ErrorAction SilentlyContinue)
    }
    $pyExe = @(where.exe python 2>$null | Where-Object { $_ -notmatch 'WindowsApps' } | Select-Object -First 1)
    if ($pyExe.Count -eq 0) {
        $pyExe = @(Get-ChildItem 'C:\hostedtoolcache\windows\Python\*\x64\python.exe' -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName)
    }
    $pyScript = Join-Path $WorkDir 'dump_winget_sqlite.py'
    $pyCode = @'
import sqlite3, sys
db = sys.argv[1]
conn = sqlite3.connect(db)
cur = conn.cursor()
print("SQLITE FILE:", db)
q = """
SELECT m.rowid, i.id, n.name, v.version,
       GROUP_CONCAT(DISTINCT pc.productcode) AS productcodes,
       GROUP_CONCAT(DISTINCT uc.upgradecode) AS upgradecodes,
       GROUP_CONCAT(DISTINCT mm.metadata || '=' || COALESCE(mm.value,'')) AS meta
FROM manifest m
LEFT JOIN ids i ON m.id = i.rowid
LEFT JOIN names n ON m.name = n.rowid
LEFT JOIN versions v ON m.version = v.rowid
LEFT JOIN productcodes_map pcm ON pcm.manifest = m.rowid
LEFT JOIN productcodes pc ON pcm.productcode = pc.rowid
LEFT JOIN upgradecodes_map ucm ON ucm.manifest = m.rowid
LEFT JOIN upgradecodes uc ON ucm.upgradecode = uc.rowid
LEFT JOIN manifest_metadata mm ON mm.manifest = m.rowid
GROUP BY m.rowid
ORDER BY m.rowid;
"""
for row in cur.execute(q):
    print("  ROW:", row)
for t in ['pfns', 'commands', 'pathparts']:
    rows = cur.execute(f"SELECT * FROM [{t}]").fetchall()
    if rows:
        print(f"  {t}:", rows[:30])
'@
    Set-Content -Path $pyScript -Value $pyCode -Encoding UTF8
    foreach ($db in ($dbs | Select-Object -Unique -ExpandProperty FullName)) {
        $copy = Join-Path $WorkDir ("copy_" + [Guid]::NewGuid().ToString('N') + ".db")
        Copy-Item -Path $db -Destination $copy -Force
        if ($pyExe.Count -gt 0) {
            & $pyExe[0] -B -I $pyScript $copy
        } else {
            Write-Output "  Found DB $db (Length=$((Get-Item $db).Length)) but no python for sqlite3"
        }
    }
}

function Remove-PreinstalledMsiByPattern {
    param([string]$NameRegex)
    $snap = Get-UninstallSnapshot
    foreach ($k in $snap.Keys) {
        $props = $snap[$k]
        $dn = [string]$props['DisplayName']
        $wi = [string]$props['WindowsInstaller']
        if ($dn -match $NameRegex -and $wi -match '1') {
            $leaf = ($k -split '\\')[-1]
            if ($leaf -match '^\{[0-9A-Fa-f\-]+\}$') {
                Write-Output "  Removing preinstalled MSI: $dn ($leaf)"
                $p = Start-Process -FilePath 'msiexec.exe' -ArgumentList @('/x', $leaf, '/qn', '/norestart') -Wait -PassThru
                Write-Output "  msiexec /x $leaf exited with $($p.ExitCode)"
            }
        }
    }
}

# 0. 基线观察：打印 windows-latest 预装与 Runtime 相关的 Uninstall 项
Write-Output "`n=== STEP 0: BASELINE PREINSTALLED RUNTIME UNINSTALL ENTRIES ==="
$baseSnap = Get-UninstallSnapshot
$rtRegex = '(?i)(\bnode(\.js|js)?\b|python|pymanager|java|jdk|jre|openjdk|temurin|adoptium|oracle|\bgo\b|golang)'
foreach ($k in ($baseSnap.Keys | Sort-Object)) {
    $dn = [string]$baseSnap[$k]['DisplayName']
    $il = [string]$baseSnap[$k]['InstallLocation']
    if ("$k $dn $il" -match $rtRegex) {
        Write-Output "--- $k ---"
        foreach ($pn in $baseSnap[$k].Keys) {
            Write-Output ("  {0} = {1}" -f $pn, $baseSnap[$k][$pn])
        }
    }
}
Dump-VendorKeys -Title "BASELINE"
Dump-AllWingetInstalledDbs -Title "BASELINE"

if ($Mode -eq 'manual') {
    Write-Output "`n==================== MODE: MANUAL OFFICIAL INSTALLERS ===================="

    # 清理预装的 Node.js 与 Go MSI，确保实测的是干净的官方 MSI 登记行为
    Remove-PreinstalledMsiByPattern -NameRegex '^(Node\.js|Go Programming Language)'

    # 1. Node.js 官方 .msi
    Write-Output "`n--- [MANUAL 1] Node.js Official .msi ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $nodeMsi = Join-Path $WorkDir 'node-v22.14.0-x64.msi'
    & curl.exe -fsSL -o $nodeMsi 'https://nodejs.org/dist/v22.14.0/node-v22.14.0-x64.msi'
    $p = Start-Process 'msiexec.exe' -ArgumentList @('/i', $nodeMsi, '/qn', '/norestart') -Wait -PassThru
    Write-Output "Node MSI exit code: $($p.ExitCode)"
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "Node.js v22.14.0 .msi"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Node.js v22.14.0 .msi"
    if (Test-Path 'C:\Program Files\nodejs') {
        Write-Output "C:\Program Files\nodejs contents:"
        Get-ChildItem 'C:\Program Files\nodejs' | ForEach-Object { Write-Output "  $($_.Name)" }
    }

    # 2. Go 官方 .msi
    Write-Output "`n--- [MANUAL 2] Go Official .msi ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $goMsi = Join-Path $WorkDir 'go1.24.1.windows-amd64.msi'
    & curl.exe -fsSL -o $goMsi 'https://go.dev/dl/go1.24.1.windows-amd64.msi'
    $p = Start-Process 'msiexec.exe' -ArgumentList @('/i', $goMsi, '/qn', '/norestart') -Wait -PassThru
    Write-Output "Go MSI exit code: $($p.ExitCode)"
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "Go 1.24.1 .msi"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Go 1.24.1 .msi"

    # 3A. Python 传统官方 .exe (Per-User: InstallAllUsers=0)
    Write-Output "`n--- [MANUAL 3A] Python Official .exe (InstallAllUsers=0 Per-User) ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $pyUserExe = Join-Path $WorkDir 'python-3.12.9-amd64.exe'
    & curl.exe -fsSL -o $pyUserExe 'https://www.python.org/ftp/python/3.12.9/python-3.12.9-amd64.exe'
    $p = Start-Process $pyUserExe -ArgumentList @('/quiet', 'InstallAllUsers=0', 'PrependPath=1', 'Include_test=0', 'Include_launcher=0') -Wait -PassThru
    Write-Output "Python 3.12.9 (Per-User) exit code: $($p.ExitCode)"
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "Python 3.12.9 .exe (InstallAllUsers=0)"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Python 3.12.9 .exe (InstallAllUsers=0)"

    # 3B. Python 传统官方 .exe (All-Users: InstallAllUsers=1)
    Write-Output "`n--- [MANUAL 3B] Python Official .exe (InstallAllUsers=1 Machine-Wide) ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $pySysExe = Join-Path $WorkDir 'python-3.11.9-amd64.exe'
    & curl.exe -fsSL -o $pySysExe 'https://www.python.org/ftp/python/3.11.9/python-3.11.9-amd64.exe'
    $p = Start-Process $pySysExe -ArgumentList @('/quiet', 'InstallAllUsers=1', 'PrependPath=1', 'Include_test=0', 'Include_launcher=1') -Wait -PassThru
    Write-Output "Python 3.11.9 (AllUsers=1) exit code: $($p.ExitCode)"
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "Python 3.11.9 .exe (InstallAllUsers=1)"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Python 3.11.9 .exe (InstallAllUsers=1)"

    # 3C. Python 新版安装管理器 (pymanager / PEP 773 / PEP 514)
    Write-Output "`n--- [MANUAL 3C] Python Install Manager (pymanager) Official .msi/.msix ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $idxHtml = & curl.exe -fsSL 'https://www.python.org/ftp/python/pymanager/'
    Write-Output "python.org/ftp/python/pymanager/ index links:"
    $msiLinks = @([regex]::Matches($idxHtml, 'href="(python-manager-[^"]+\.(msi|msix))"') | ForEach-Object { $_.Groups[1].Value })
    $msiLinks | ForEach-Object { Write-Output "  $_" }
    $latestMsiName = @($msiLinks | Where-Object { $_ -match '\.msi$' } | Select-Object -Last 1)
    if ($latestMsiName.Count -gt 0) {
        $pymMsi = Join-Path $WorkDir $latestMsiName[0]
        Write-Output "Downloading pymanager MSI: https://www.python.org/ftp/python/pymanager/$($latestMsiName[0])"
        & curl.exe -fsSL -o $pymMsi "https://www.python.org/ftp/python/pymanager/$($latestMsiName[0])"
        $p = Start-Process 'msiexec.exe' -ArgumentList @('/i', $pymMsi, '/qn', '/norestart') -Wait -PassThru
        Write-Output "pymanager MSI exit code: $($p.ExitCode)"
    }
    $latestMsixName = @($msiLinks | Where-Object { $_ -match '\.msix$' } | Select-Object -Last 1)
    $apx = @(Get-AppxPackage *Python* -ErrorAction SilentlyContinue)
    Write-Output "AppxPackage *Python* after MSI: $($apx | Format-List Name,PackageFullName,InstallLocation | Out-String)"
    if ($apx.Count -eq 0 -and $latestMsixName.Count -gt 0) {
        $pymMsix = Join-Path $WorkDir $latestMsixName[0]
        Write-Output "Also testing Add-AppxPackage with $($latestMsixName[0])"
        & curl.exe -fsSL -o $pymMsix "https://www.python.org/ftp/python/pymanager/$($latestMsixName[0])"
        Add-AppxPackage -Path $pymMsix -ErrorAction Continue
        $apx = @(Get-AppxPackage *Python* -ErrorAction SilentlyContinue)
        Write-Output "AppxPackage *Python* after MSIX: $($apx | Format-List Name,PackageFullName,InstallLocation | Out-String)"
    }
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "pymanager installer"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "pymanager installer"

    # 查找 pymanager.exe 并用它安装一个运行时 (如 3.13)
    $pymExe = @(
        "$env:LOCALAPPDATA\Microsoft\WindowsApps\pymanager.exe",
        "C:\Program Files\PythonManager\pymanager.exe"
    ) + @(Get-ChildItem 'C:\Program Files*' -Filter 'pymanager.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName) +
        @(Get-ChildItem "$env:LOCALAPPDATA" -Filter 'pymanager.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName)
    $pymExe = @($pymExe | Where-Object { Test-Path $_ } | Select-Object -Unique)
    Write-Output "Found pymanager.exe paths: $($pymExe -join ' | ')"
    if ($pymExe.Count -gt 0) {
        $u0 = Get-UninstallSnapshot
        Write-Output "Running: $($pymExe[0]) install -y 3.13"
        & $pymExe[0] install -y 3.13 2>&1 | ForEach-Object { Write-Output "  [pymanager] $_" }
        Write-Output "Running: $($pymExe[0]) list"
        & $pymExe[0] list 2>&1 | ForEach-Object { Write-Output "  [pymanager list] $_" }
        $u1 = Get-UninstallSnapshot
        Show-UninstallDiff -Before $u0 -After $u1 -Title "pymanager install -y 3.13"
        if (Test-Path "$env:LOCALAPPDATA\Python") {
            Write-Output "Tree of $env:LOCALAPPDATA\Python (depth 2):"
            Get-ChildItem "$env:LOCALAPPDATA\Python" -Force | ForEach-Object {
                Write-Output "  [D/F] $($_.FullName) (Attr=$($_.Attributes), LinkType=$($_.LinkType), Target=$($_.Target))"
                if ($_.PSIsContainer) {
                    Get-ChildItem $_.FullName -Force | Select-Object -First 25 | ForEach-Object {
                        Write-Output "    child: $($_.Name) (Attr=$($_.Attributes), LinkType=$($_.LinkType), Target=$($_.Target))"
                    }
                }
            }
        }
    }

    # 4A. Eclipse Temurin 21 官方 .msi (默认特性)
    Write-Output "`n--- [MANUAL 4A] Eclipse Temurin 21 Official .msi (Default Features) ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $tem21Msi = Join-Path $WorkDir 'temurin21.msi'
    & curl.exe -fsSL -o $tem21Msi 'https://api.adoptium.net/v3/binary/latest/21/ga/windows/x64/jdk/hotspot/normal/eclipse?project=jdk'
    $p = Start-Process 'msiexec.exe' -ArgumentList @('/i', $tem21Msi, '/qn', '/norestart') -Wait -PassThru
    Write-Output "Temurin 21 MSI (default) exit code: $($p.ExitCode)"
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "Eclipse Temurin 21 .msi (Default Features)"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Eclipse Temurin 21 .msi"

    # 4B. Eclipse Temurin 17 官方 .msi (开启 FeatureJavaHome + FeatureOracleJavaSoft)
    Write-Output "`n--- [MANUAL 4B] Eclipse Temurin 17 Official .msi (With FeatureOracleJavaSoft) ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $tem17Msi = Join-Path $WorkDir 'temurin17.msi'
    & curl.exe -fsSL -o $tem17Msi 'https://api.adoptium.net/v3/binary/latest/17/ga/windows/x64/jdk/hotspot/normal/eclipse?project=jdk'
    $p = Start-Process 'msiexec.exe' -ArgumentList @('/i', $tem17Msi, 'ADDLOCAL=FeatureMain,FeatureEnvironment,FeatureJarFileRunWith,FeatureJavaHome,FeatureOracleJavaSoft', '/qn', '/norestart') -Wait -PassThru
    Write-Output "Temurin 17 MSI (FeatureOracleJavaSoft) exit code: $($p.ExitCode)"
    $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
    Show-UninstallDiff -Before $u0 -After $u1 -Title "Eclipse Temurin 17 .msi (FeatureOracleJavaSoft)"
    Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Eclipse Temurin 17 .msi"

    # 4C. Oracle JDK 21 官方 .exe (/s)
    Write-Output "`n--- [MANUAL 4C] Oracle JDK 21 Official .exe (/s) ---"
    $u0 = Get-UninstallSnapshot; $s0 = Get-TopSoftwareNames
    $oraExe = Join-Path $WorkDir 'jdk-21_windows-x64_bin.exe'
    & curl.exe -fsSL -o $oraExe 'https://download.oracle.com/java/21/latest/jdk-21_windows-x64_bin.exe'
    if (Test-Path $oraExe) {
        $p = Start-Process $oraExe -ArgumentList @('/s') -Wait -PassThru
        Write-Output "Oracle JDK 21 .exe /s exit code: $($p.ExitCode)"
        $u1 = Get-UninstallSnapshot; $s1 = Get-TopSoftwareNames
        Show-UninstallDiff -Before $u0 -After $u1 -Title "Oracle JDK 21 .exe (/s)"
        Show-NewTopSoftwareKeys -BeforeSet $s0 -AfterSet $s1 -Title "Oracle JDK 21 .exe (/s)"
    }

    # 全量打印安装后的自家 Vendor 注册表项与环境变量
    Dump-VendorKeys -Title "AFTER ALL MANUAL INSTALLS"
    Dump-EnvPaths -Title "AFTER ALL MANUAL INSTALLS"

    # 关键归属对照实验：运行 winget list 后，手动装的 MSI/EXE 会不会污染 installed.db？
    Dump-AllWingetInstalledDbs -Title "MANUAL MODE - BEFORE winget list"
    Write-Output "`nRunning 'winget list --accept-source-agreements' to check if ARP correlation modifies installed.db..."
    & winget.exe list --accept-source-agreements | Select-String -Pattern '(Node|Python|Go|Temurin|Java|JDK)' | ForEach-Object { Write-Output "  [winget list] $_" }
    Dump-AllWingetInstalledDbs -Title "MANUAL MODE - AFTER winget list"
}

elseif ($Mode -eq 'winget') {
    Write-Output "`n==================== MODE: WINGET INSTALL ATTRIBUTION ===================="
    Remove-PreinstalledMsiByPattern -NameRegex '^(Node\.js|Go Programming Language)'

    $pkgs = @(
        'OpenJS.NodeJS.LTS',
        'GoLang.Go',
        'Python.Python.3.12',
        'Python.PythonInstallManager',
        'EclipseAdoptium.Temurin.21.JDK',
        'Oracle.JDK.21'
    )
    foreach ($id in $pkgs) {
        Write-Output "`n--- [WINGET] Installing $id ---"
        $u0 = Get-UninstallSnapshot
        & winget.exe install --id $id --exact --silent --accept-source-agreements --accept-package-agreements 2>&1 | Select-Object -Last 15 | ForEach-Object { Write-Output "  $_" }
        Write-Output "winget install $id LASTEXITCODE=$LASTEXITCODE"
        $u1 = Get-UninstallSnapshot
        Show-UninstallDiff -Before $u0 -After $u1 -Title "winget install $id"
    }

    Dump-VendorKeys -Title "AFTER WINGET INSTALLS"
    Dump-AllWingetInstalledDbs -Title "AFTER WINGET INSTALLS"

    Write-Output "`n>>> WINGET DIRECTORIES CHECK <<<"
    foreach ($d in @("$env:LOCALAPPDATA\Microsoft\WinGet\Packages", "$env:LOCALAPPDATA\Microsoft\WinGet\Links", "C:\Program Files\WinGet\Packages")) {
        if (Test-Path $d) {
            Write-Output "DIR: $d"
            Get-ChildItem $d -Force | ForEach-Object { Write-Output "  $($_.Name) (Attr=$($_.Attributes), LinkType=$($_.LinkType), Target=$($_.Target))" }
        }
    }

    # 验证卸载命令（无交互静默卸载）
    Write-Output "`n--- [WINGET UNINSTALL VERIFY] OpenJS.NodeJS.LTS ---"
    & winget.exe uninstall --id 'OpenJS.NodeJS.LTS' --exact --silent --accept-source-agreements 2>&1 | Select-Object -Last 15 | ForEach-Object { Write-Output "  $_" }
    Write-Output "winget uninstall OpenJS.NodeJS.LTS exit=$LASTEXITCODE | node.exe still exists? $(Test-Path 'C:\Program Files\nodejs\node.exe')"
    Dump-AllWingetInstalledDbs -Title "AFTER WINGET UNINSTALL OpenJS.NodeJS.LTS"
}

elseif ($Mode -eq 'choco') {
    Write-Output "`n==================== MODE: CHOCOLATEY INSTALL ATTRIBUTION ===================="
    Remove-PreinstalledMsiByPattern -NameRegex '^(Node\.js|Go Programming Language)'

    Write-Output "Pre-existing C:\ProgramData\chocolatey\lib packages:"
    if (Test-Path 'C:\ProgramData\chocolatey\lib') {
        (Get-ChildItem 'C:\ProgramData\chocolatey\lib' -Directory | Select-Object -ExpandProperty Name) -join ', ' | Write-Output
    }
    $preLib = @(Get-ChildItem 'C:\ProgramData\chocolatey\lib' -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name)
    $preDot = @(Get-ChildItem 'C:\ProgramData\chocolatey\.chocolatey' -Directory -Force -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name)
    $preBin = @(Get-ChildItem 'C:\ProgramData\chocolatey\bin' -File -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name)

    $chocoPkgs = @('nodejs-lts', 'golang', 'python312', 'temurin21')
    foreach ($cp in $chocoPkgs) {
        Write-Output "`n--- [CHOCO] Installing $cp ---"
        $u0 = Get-UninstallSnapshot
        & choco.exe install $cp -y --no-progress 2>&1 | Select-Object -Last 20 | ForEach-Object { Write-Output "  $_" }
        Write-Output "choco install $cp LASTEXITCODE=$LASTEXITCODE"
        $u1 = Get-UninstallSnapshot
        Show-UninstallDiff -Before $u0 -After $u1 -Title "choco install $cp"
    }

    Write-Output "`n>>> CHOCO NEW LIB PACKAGES <<<"
    $postLib = @(Get-ChildItem 'C:\ProgramData\chocolatey\lib' -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $preLib })
    foreach ($dir in $postLib) {
        Write-Output "=== LIB DIR: $($dir.FullName) ==="
        Get-ChildItem $dir.FullName -Recurse -Force | ForEach-Object {
            Write-Output "  file: $($_.FullName.Substring($dir.FullName.Length))"
        }
        $nuspec = @(Get-ChildItem $dir.FullName -Filter '*.nuspec' | Select-Object -First 1)
        if ($nuspec.Count -gt 0) {
            Write-Output "  --- $($nuspec[0].Name) ---"
            Get-Content $nuspec[0].FullName | Select-String -Pattern '(<id>|<version>|<dependency )' | ForEach-Object { Write-Output "    $($_.Line.Trim())" }
        }
        $installPs1 = Join-Path $dir.FullName 'tools\chocolateyInstall.ps1'
        if (Test-Path $installPs1) {
            Write-Output "  --- tools\chocolateyInstall.ps1 ---"
            Get-Content $installPs1 | Select-Object -First 35 | ForEach-Object { Write-Output "    $_" }
        }
    }

    Write-Output "`n>>> CHOCO NEW .chocolatey TRACKING METADATA <<<"
    $postDot = @(Get-ChildItem 'C:\ProgramData\chocolatey\.chocolatey' -Directory -Force -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $preDot })
    foreach ($dd in $postDot) {
        Write-Output "=== .chocolatey DIR: $($dd.FullName) ==="
        foreach ($f in (Get-ChildItem $dd.FullName -Force)) {
            $bytes = [System.IO.File]::ReadAllBytes($f.FullName)
            $hexHead = ($bytes | Select-Object -First 16 | ForEach-Object { $_.ToString('X2') }) -join ' '
            Write-Output "  file: $($f.Name) (Length=$($bytes.Length) B, Magic=$hexHead)"
            # 检查是否为 GZip (1F 8B) 或明文 UTF-8/UTF-16
            if ($bytes.Length -ge 2 -and $bytes[0] -eq 0x1F -and $bytes[1] -eq 0x8B) {
                $ms = [System.IO.MemoryStream]::new($bytes)
                $gz = [System.IO.Compression.GZipStream]::new($ms, [System.IO.Compression.CompressionMode]::Decompress)
                $sr = [System.IO.StreamReader]::new($gz, [System.Text.Encoding]::UTF8)
                $dec = $sr.ReadToEnd()
                $sr.Dispose(); $gz.Dispose(); $ms.Dispose()
                Write-Output "    [GZIP DECOMPRESSED]:"
                ($dec -split "`r?`n" | Select-Object -First 40) | ForEach-Object { Write-Output "      $_" }
            } else {
                $txt = [System.Text.Encoding]::UTF8.GetString($bytes)
                if ($txt -match '[\x20-\x7E]{4,}') {
                    Write-Output "    [TEXT PREVIEW]:"
                    ($txt -split "`r?`n" | Select-Object -First 40) | ForEach-Object { Write-Output "      $_" }
                }
            }
        }
    }

    Write-Output "`n>>> CHOCO NEW BIN SHIMS <<<"
    $postBin = @(Get-ChildItem 'C:\ProgramData\chocolatey\bin' -File -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $preBin })
    Write-Output "New shims in C:\ProgramData\chocolatey\bin: $(($postBin | Select-Object -ExpandProperty Name) -join ', ')"

    # 关键卸载实测：元包 (nodejs-lts) vs 实际安装包 (nodejs-lts.install)
    Write-Output "`n--- [CHOCO UNINSTALL TEST 1] choco uninstall nodejs-lts -y ---"
    & choco.exe uninstall nodejs-lts -y --no-progress 2>&1 | Select-Object -Last 15 | ForEach-Object { Write-Output "  $_" }
    Write-Output "After 'choco uninstall nodejs-lts -y': C:\Program Files\nodejs\node.exe exists? $(Test-Path 'C:\Program Files\nodejs\node.exe') | lib\nodejs-lts.install exists? $(Test-Path 'C:\ProgramData\chocolatey\lib\nodejs-lts.install')"

    if (Test-Path 'C:\Program Files\nodejs\node.exe') {
        Write-Output "`n--- [CHOCO UNINSTALL TEST 2] choco uninstall nodejs-lts.install -y ---"
        & choco.exe uninstall nodejs-lts.install -y --no-progress 2>&1 | Select-Object -Last 15 | ForEach-Object { Write-Output "  $_" }
        Write-Output "After 'choco uninstall nodejs-lts.install -y': C:\Program Files\nodejs\node.exe exists? $(Test-Path 'C:\Program Files\nodejs\node.exe')"
    }

    Write-Output "`n--- [CHOCO UNINSTALL TEST 3] choco uninstall golang -x -y (remove dependencies) ---"
    & choco.exe uninstall golang -x -y --no-progress 2>&1 | Select-Object -Last 15 | ForEach-Object { Write-Output "  $_" }
    Write-Output "After 'choco uninstall golang -x -y': C:\Program Files\Go\bin\go.exe exists? $(Test-Path 'C:\Program Files\Go\bin\go.exe')"
}

Write-Output "`n================================================================"
Write-Output "PROBE COMPLETE ($Mode)"
Write-Output "================================================================"
