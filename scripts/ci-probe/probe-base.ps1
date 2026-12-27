#Requires -Version 5.1
# 红线自拦：不在一次性环境中（或检测到本地开发机工作区 e:\codamend）立即拒绝运行
if (($env:GITHUB_ACTIONS -ne 'true' -and $env:CODAMEND_DISPOSABLE -ne '1') -or (Test-Path -LiteralPath 'e:\codamend')) {
    [Console]::Error.WriteLine('REFUSING TO RUN: probe-base.ps1 mutates HKLM Environment, local users, and services. Disposable CI VM only!')
    exit 1
}

$ErrorActionPreference = 'Continue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$outDir = Join-Path (Get-Location) "probe-out"
New-Item -ItemType Directory -Force -Path $outDir | Out-Null

function Section($title) {
    Write-Host ""
    Write-Host "================================================================"
    Write-Host "=== $title"
    Write-Host "================================================================"
}

Section "1. OS & Runner Identity / Admin Privilege Check"
Get-CimInstance Win32_OperatingSystem | Select-Object Caption, Version, BuildNumber, OSArchitecture | Format-List | Out-String | Write-Host
Write-Host "whoami: $(whoami)"
$id = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($id)
$isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Write-Host "IsAdministrator: $isAdmin"
Write-Host "User SID: $($id.User.Value)"
Write-Host "--- whoami /groups ---"
whoami /groups | Out-String | Write-Host

Section "2. Registry HKLM & HKCU Environment Raw Read & Direct HKLM Write Test"
function Dump-EnvRegKey([Microsoft.Win32.RegistryHive]$hive, [string]$subKey, [string]$label) {
    Write-Host "--- $label ---"
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hive, [Microsoft.Win32.RegistryView]::Registry64)
    $key = $base.OpenSubKey($subKey, $false)
    if ($null -eq $key) {
        Write-Host "Key not found: $subKey"
        return
    }
    $rows = foreach ($name in ($key.GetValueNames() | Sort-Object)) {
        $kind = $key.GetValueKind($name)
        $raw = $key.GetValue($name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $exp = $key.GetValue($name, $null, [Microsoft.Win32.RegistryValueOptions]::None)
        [PSCustomObject]@{
            Name     = $name
            Kind     = $kind.ToString()
            RawValue = [string]$raw
            Expanded = [string]$exp
        }
    }
    $rows | ConvertTo-Json -Depth 4 | Set-Content -Encoding UTF8 (Join-Path $outDir "$label.json")
    foreach ($r in $rows) {
        Write-Host "[$($r.Kind)] $($r.Name) = $($r.RawValue)"
    }
    $key.Close()
    $base.Close()
}

Dump-EnvRegKey ([Microsoft.Win32.RegistryHive]::LocalMachine) "SYSTEM\CurrentControlSet\Control\Session Manager\Environment" "hklm-env"
Dump-EnvRegKey ([Microsoft.Win32.RegistryHive]::CurrentUser) "Environment" "hkcu-env"

Write-Host "--- Testing direct write/read/delete on HKLM Environment ---"
try {
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
    $sysEnv = $base.OpenSubKey("SYSTEM\CurrentControlSet\Control\Session Manager\Environment", $true)
    $testName = "CODAMEND_CI_PROBE_TEST"
    $testRaw = "%SystemRoot%\codamend-ci-probe"
    $sysEnv.SetValue($testName, $testRaw, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    $readKind = $sysEnv.GetValueKind($testName)
    $readRaw = $sysEnv.GetValue($testName, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $readExp = $sysEnv.GetValue($testName, $null, [Microsoft.Win32.RegistryValueOptions]::None)
    Write-Host "HKLM Write SUCCESS: Kind=$readKind | Raw=$readRaw | Expanded=$readExp"
    $sysEnv.DeleteValue($testName, $true)
    $existsAfter = $sysEnv.GetValueNames() -contains $testName
    Write-Host "HKLM Delete SUCCESS: ExistsAfter=$existsAfter"
    $sysEnv.Close()
    $base.Close()
} catch {
    Write-Host "HKLM Write FAILED: $($_.Exception.GetType().FullName): $($_.Exception.Message)"
}

Section "3. Non-Admin Standard User Creation & Unprivileged Subprocess Execution"
$stdUser = "codamend_std"
$stdPassPlain = "C0damend!Pr0be#26"
Write-Host "--- Creating standard user $stdUser via net user ---"
net user $stdUser $stdPassPlain /add 2>&1 | Out-String | Write-Host
Write-Host "net user exit code: $LASTEXITCODE"
Write-Host "--- Checking localgroup memberships ---"
Write-Host "Administrators group members:"
net localgroup Administrators | Out-String | Write-Host
Write-Host "Users group members:"
net localgroup Users | Out-String | Write-Host

Write-Host "--- Checking seclogon (Secondary Logon) service status ---"
$secSvc = Get-Service -Name seclogon -ErrorAction SilentlyContinue
if ($null -ne $secSvc) {
    Write-Host "seclogon initial: Status=$($secSvc.Status) StartType=$($secSvc.StartType)"
    if ($secSvc.Status -ne 'Running') {
        Set-Service -Name seclogon -StartupType Manual
        Start-Service -Name seclogon
        $secSvc = Get-Service -Name seclogon
        Write-Host "seclogon after Start-Service: Status=$($secSvc.Status)"
    }
}

$childScriptPath = "C:\Windows\Temp\codamend-std-check.ps1"
@'
$ErrorActionPreference = 'Continue'
$id = [Security.Principal.WindowsIdentity]::GetCurrent()
$p = New-Object Security.Principal.WindowsPrincipal($id)
Write-Output "CHILD_WHOAMI=$(whoami)"
Write-Output "CHILD_SID=$($id.User.Value)"
Write-Output "CHILD_IS_ADMIN=$($p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator))"
Write-Output "CHILD_USERPROFILE=$env:USERPROFILE"
Write-Output "CHILD_LOCALAPPDATA=$env:LOCALAPPDATA"

# Check HKCU Environment access (isolated to codamend_std)
try {
    $hkcu = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    $hkcu.SetValue("CODAMEND_STD_USER_VAR", "std_ok", [Microsoft.Win32.RegistryValueKind]::String)
    $val = $hkcu.GetValue("CODAMEND_STD_USER_VAR")
    $hkcu.DeleteValue("CODAMEND_STD_USER_VAR", $false)
    $hkcu.Close()
    Write-Output "CHILD_HKCU_WRITE=SUCCESS ($val)"
} catch {
    Write-Output "CHILD_HKCU_WRITE=FAILED ($($_.Exception.GetType().Name): $($_.Exception.Message))"
}

# Check HKLM Environment write must be denied
try {
    $hklm = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey("SYSTEM\CurrentControlSet\Control\Session Manager\Environment", $true)
    if ($null -eq $hklm) {
        Write-Output "CHILD_HKLM_WRITE=DENIED_NULL"
    } else {
        $hklm.SetValue("CODAMEND_SHOULD_FAIL", "fail")
        Write-Output "CHILD_HKLM_WRITE=UNEXPECTED_SUCCESS"
    }
} catch {
    Write-Output "CHILD_HKLM_WRITE=DENIED ($($_.Exception.GetType().Name): $($_.Exception.Message))"
}

# Check Program Files write must be denied
try {
    Set-Content -Path "C:\Program Files\codamend-should-fail.txt" -Value "x" -ErrorAction Stop
    Write-Output "CHILD_PROGFILES_WRITE=UNEXPECTED_SUCCESS"
} catch {
    Write-Output "CHILD_PROGFILES_WRITE=DENIED ($($_.Exception.GetType().Name))"
}

# Check commands visible to standard user
foreach ($cmd in @('node', 'python', 'java', 'go')) {
    $found = (where.exe $cmd 2>$null) -join '; '
    Write-Output "CHILD_WHERE_$cmd=$found"
}
'@ | Set-Content -Encoding UTF8 -Path $childScriptPath

try {
    $secPass = ConvertTo-SecureString $stdPassPlain -AsPlainText -Force
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = "C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
    $psi.Arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$childScriptPath`""
    $psi.UserName = $stdUser
    $psi.Password = $secPass
    $psi.Domain = $env:COMPUTERNAME
    $psi.UseShellExecute = $false
    $psi.LoadUserProfile = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    $stdout = $proc.StandardOutput.ReadToEnd()
    $stderr = $proc.StandardError.ReadToEnd()
    $proc.WaitForExit()
    Write-Host "ProcessStartInfo (CreateProcessWithLogonW) ExitCode: $($proc.ExitCode)"
    Write-Host "--- Child STDOUT ---"
    Write-Host $stdout
    if ($stderr) {
        Write-Host "--- Child STDERR ---"
        Write-Host $stderr
    }
} catch {
    Write-Host "ProcessStartInfo as $stdUser FAILED: $($_.Exception.GetType().FullName): $($_.Exception.Message)"
}

Section "4. Process Environment Variables Relevant to Runtimes & Toolcaches"
Get-ChildItem Env: | Sort-Object Name | ForEach-Object {
    [PSCustomObject]@{ Name = $_.Name; Value = $_.Value }
} | ConvertTo-Json -Depth 3 | Set-Content -Encoding UTF8 (Join-Path $outDir "process-env.json")

Get-ChildItem Env: | Where-Object {
    $_.Name -match '^(PATH|PATHEXT|JAVA|JDK|GOROOT|GOPATH|PYTHON|PIP|UV|CONDA|NVM|FNM|VOLTA|NODE|NPM|PNPM|YARN|CARGO|RUST|RUNNER_TOOL|AGENT_TOOLS|CHOCO|VCPKG)'
} | Sort-Object Name | ForEach-Object {
    Write-Host "$($_.Name) = $($_.Value)"
}

Section "5. Command Resolution (where.exe) & Active Versions"
$cmds = @('node', 'npm', 'npx', 'corepack', 'yarn', 'pnpm', 'bun', 'python', 'python3', 'py', 'pip', 'pip3', 'uv', 'conda', 'mamba', 'java', 'javac', 'mvn', 'gradle', 'go', 'winget', 'choco', 'scoop', 'gh', 'git', 'pwsh', 'powershell', 'bash')
foreach ($c in $cmds) {
    $paths = @(where.exe $c 2>$null)
    if ($paths.Count -gt 0) {
        Write-Host "where $c -> $($paths -join ' | ')"
    } else {
        Write-Host "where $c -> (NOT FOUND)"
    }
}

Write-Host "--- Active Runtime Version Outputs ---"
foreach ($pair in @(
    @('node', '-v'),
    @('npm.cmd', '-v'),
    @('python', '--version'),
    @('py', '--list-paths'),
    @('java', '-version'),
    @('go', 'version'),
    @('conda', '--version'),
    @('choco', '--version'),
    @('winget', '--version')
)) {
    $exe = $pair[0]
    $arg = $pair[1]
    if (Get-Command $exe -ErrorAction SilentlyContinue) {
        $out = & $exe $arg 2>&1 | Out-String
        Write-Host "[$exe $arg]: $($out.Trim())"
    }
}

Section "6. Full Disk Inventory of HostedToolCache & Standard Runtime Locations"
$toolCache = "C:\hostedtoolcache\windows"
if (Test-Path $toolCache) {
    Write-Host "--- C:\hostedtoolcache\windows top-level tools & versions ---"
    Get-ChildItem $toolCache -Directory | ForEach-Object {
        $tool = $_.Name
        $vers = (Get-ChildItem $_.FullName -Directory -ErrorAction SilentlyContinue | ForEach-Object {
            $archs = (Get-ChildItem $_.FullName -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name) -join ','
            "$($_.Name)[$archs]"
        }) -join ', '
        Write-Host "  ${tool}: $vers"
    }
}

$searchRoots = @(
    "C:\hostedtoolcache\windows",
    "C:\Program Files",
    "C:\Program Files (x86)",
    "C:\ProgramData\chocolatey",
    "C:\ProgramData\miniconda3",
    "C:\Miniconda",
    "C:\tools",
    "$env:USERPROFILE",
    "$env:LOCALAPPDATA\Programs",
    "$env:LOCALAPPDATA\Microsoft\WindowsApps"
) | Where-Object { Test-Path $_ }

Write-Host "--- Scanning for node.exe, python.exe, java.exe, go.exe ---"
$targets = @('node.exe', 'python.exe', 'java.exe', 'go.exe')
$foundExes = [System.Collections.Generic.List[object]]::new()
foreach ($root in $searchRoots) {
    Get-ChildItem -Path $root -Recurse -File -Include $targets -ErrorAction SilentlyContinue | ForEach-Object {
        $f = $_
        # Skip deeply nested node_modules or build caches
        if ($f.FullName -notmatch '\\node_modules\\|\\WinSxS\\') {
            $attrs = $f.Attributes.ToString()
            $foundExes.Add([PSCustomObject]@{
                Name       = $f.Name
                FullName   = $f.FullName
                Length     = $f.Length
                Attributes = $attrs
            })
        }
    }
}
$foundExes | Sort-Object Name, FullName -Unique | ConvertTo-Json -Depth 3 | Set-Content -Encoding UTF8 (Join-Path $outDir "found-runtimes.json")
foreach ($item in ($foundExes | Sort-Object Name, FullName -Unique)) {
    Write-Host "  [$($item.Name)] $($item.FullName) (Size=$($item.Length), Attrs=$($item.Attributes))"
}

Section "7. Three Uninstall Registry Locations Dump"
$uninstallSpecs = @(
    @{ Label = "HKLM64_Uninstall"; Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; View = [Microsoft.Win32.RegistryView]::Registry64; Path = "Software\Microsoft\Windows\CurrentVersion\Uninstall" },
    @{ Label = "HKLM32_WOW6432_Uninstall"; Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; View = [Microsoft.Win32.RegistryView]::Registry32; Path = "Software\Microsoft\Windows\CurrentVersion\Uninstall" },
    @{ Label = "HKCU_Uninstall"; Hive = [Microsoft.Win32.RegistryHive]::CurrentUser; View = [Microsoft.Win32.RegistryView]::Registry64; Path = "Software\Microsoft\Windows\CurrentVersion\Uninstall" }
)

$allUninstall = [System.Collections.Generic.List[object]]::new()
foreach ($spec in $uninstallSpecs) {
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($spec.Hive, $spec.View)
    $uKey = $base.OpenSubKey($spec.Path, $false)
    if ($null -ne $uKey) {
        foreach ($sub in $uKey.GetSubKeyNames()) {
            $sk = $uKey.OpenSubKey($sub, $false)
            if ($null -ne $sk) {
                $dn = [string]$sk.GetValue("DisplayName", "")
                if ($dn -ne "" -or $sub -match '(?i)node|python|java|jdk|temurin|adopt|go|conda|uv|choco') {
                    $entry = [PSCustomObject]@{
                        Source               = $spec.Label
                        KeyName              = $sub
                        DisplayName          = $dn
                        DisplayVersion       = [string]$sk.GetValue("DisplayVersion", "")
                        Publisher            = [string]$sk.GetValue("Publisher", "")
                        InstallLocation      = [string]$sk.GetValue("InstallLocation", "")
                        InstallSource        = [string]$sk.GetValue("InstallSource", "")
                        UninstallString      = [string]$sk.GetValue("UninstallString", "")
                        QuietUninstallString = [string]$sk.GetValue("QuietUninstallString", "")
                        WindowsInstaller     = [string]$sk.GetValue("WindowsInstaller", "")
                        DisplayIcon          = [string]$sk.GetValue("DisplayIcon", "")
                    }
                    $allUninstall.Add($entry)
                }
                $sk.Close()
            }
        }
        $uKey.Close()
    }
    $base.Close()
}
$allUninstall | ConvertTo-Json -Depth 4 | Set-Content -Encoding UTF8 (Join-Path $outDir "uninstall-all.json")
Write-Host "Total Uninstall entries recorded: $($allUninstall.Count)"
Write-Host "--- Runtime/Package-Manager Relevant Uninstall Entries ---"
$allUninstall | Where-Object {
    $_.DisplayName -match '(?i)(node|python|java|jdk|jre|temurin|adopt|openjdk|oracle|go programming|golang|conda|miniconda|anaconda|chocolatey|pip|strawberry|msys|git|rust|visual studio)' -or
    $_.KeyName -match '(?i)(node|python|java|jdk|temurin|adopt|golang|conda)'
} | ForEach-Object {
    Write-Host "[$($_.Source)] Key=$($_.KeyName) | Name='$($_.DisplayName)' | Ver='$($_.DisplayVersion)' | Loc='$($_.InstallLocation)' | WI=$($_.WindowsInstaller) | Uninstall='$($_.UninstallString)' | Quiet='$($_.QuietUninstallString)'"
}

Section "8. Vendor-Specific Registry Trees (Python PEP 514, JavaSoft, Adoptium, Go, Node.js)"
function Dump-RegTree([Microsoft.Win32.RegistryKey]$rootKey, [string]$relPath, [string]$prefix, [System.Collections.Generic.List[object]]$sink) {
    $k = $rootKey.OpenSubKey($relPath, $false)
    if ($null -eq $k) { return }
    $vals = [ordered]@{}
    foreach ($vn in $k.GetValueNames()) {
        $labelName = if ($vn -eq "") { "(Default)" } else { $vn }
        $vals[$labelName] = "$($k.GetValue($vn)) [$($k.GetValueKind($vn))]"
    }
    $obj = [PSCustomObject]@{
        Path   = "$prefix\$relPath"
        Values = $vals
    }
    $sink.Add($obj)
    foreach ($valKey in $vals.Keys) {
        Write-Host "  $prefix\$relPath :: $valKey = $($vals[$valKey])"
    }
    if ($vals.Count -eq 0) {
        Write-Host "  $prefix\$relPath (key exists, 0 values)"
    }
    foreach ($child in $k.GetSubKeyNames()) {
        Dump-RegTree $rootKey "$relPath\$child" $prefix $sink
    }
    $k.Close()
}

$vendorPaths = @(
    "Software\Python",
    "Software\JavaSoft",
    "Software\Eclipse Adoptium",
    "Software\Eclipse Foundation",
    "Software\AdoptOpenJDK",
    "Software\Azul Systems",
    "Software\Go",
    "Software\Golang",
    "Software\Node.js",
    "Software\ContinuumAnalytics",
    "Software\Anaconda"
)

$vendorDump = [System.Collections.Generic.List[object]]::new()
foreach ($hiveSpec in @(
    @{ Prefix = "HKLM64"; Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; View = [Microsoft.Win32.RegistryView]::Registry64 },
    @{ Prefix = "HKLM32"; Hive = [Microsoft.Win32.RegistryHive]::LocalMachine; View = [Microsoft.Win32.RegistryView]::Registry32 },
    @{ Prefix = "HKCU";   Hive = [Microsoft.Win32.RegistryHive]::CurrentUser;  View = [Microsoft.Win32.RegistryView]::Registry64 }
)) {
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hiveSpec.Hive, $hiveSpec.View)
    foreach ($vp in $vendorPaths) {
        Dump-RegTree $base $vp $hiveSpec.Prefix $vendorDump
    }
    $base.Close()
}
$vendorDump | ConvertTo-Json -Depth 6 | Set-Content -Encoding UTF8 (Join-Path $outDir "vendor-registry.json")

Section "9. Default Cache Paths on windows-latest"
if (Get-Command go -ErrorAction SilentlyContinue) { Write-Host "go env GOCACHE=$(go env GOCACHE) | GOMODCACHE=$(go env GOMODCACHE)" }
if (Get-Command npm.cmd -ErrorAction SilentlyContinue) { Write-Host "npm cache=$(npm.cmd config get cache)" }
if (Get-Command pip -ErrorAction SilentlyContinue) { Write-Host "pip cache dir=$(pip cache dir 2>&1)" }
if (Get-Command yarn.cmd -ErrorAction SilentlyContinue) { Write-Host "yarn cache dir=$(yarn.cmd cache dir 2>&1)" }

Section "DONE"
