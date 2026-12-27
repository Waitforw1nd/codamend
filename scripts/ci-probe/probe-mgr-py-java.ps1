#Requires -Version 5.1
# 仅限在 GitHub Actions windows-latest 或一次性沙盒/虚拟机中运行！
if ($env:GITHUB_ACTIONS -ne 'true' -and $env:CODAMEND_DISPOSABLE_VM -ne '1') {
    Write-Error "REFUSING TO RUN: probe-mgr-py-java.ps1 modifies registry/PATH and installs software. Disposable VM only!"
    exit 1
}

$ErrorActionPreference = 'Continue'
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

$WorkDir = Join-Path $env:TEMP "codamend-probe-py-java"
New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null

function Write-Header([string]$Title) {
    Write-Output ""
    Write-Output "======================================================================"
    Write-Output "=== $Title"
    Write-Output "======================================================================"
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$Exe,
        [string[]]$Arguments = @()
    )
    Write-Output ">> EXEC: $Exe $($Arguments -join ' ')"
    $oldEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $out = & $Exe @Arguments 2>&1
        $code = $LASTEXITCODE
        foreach ($line in $out) {
            Write-Output "   $line"
        }
        Write-Output "   [ExitCode=$code]"
        return $code
    } catch {
        Write-Output "   [Exception: $($_.Exception.Message)]"
        return -1
    } finally {
        $ErrorActionPreference = $oldEap
    }
}

function Dump-RegKeyRaw([string]$HiveName, [Microsoft.Win32.RegistryKey]$RootKey, [string]$SubPath) {
    Write-Output "--- Registry: $HiveName\$SubPath ---"
    $key = $RootKey.OpenSubKey($SubPath, $false)
    if ($null -eq $key) {
        Write-Output "  (Key does not exist)"
        return
    }
    try {
        foreach ($name in ($key.GetValueNames() | Sort-Object)) {
            $kind = $key.GetValueKind($name)
            $raw = $key.GetValue($name, $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $dispName = if ([string]::IsNullOrEmpty($name)) { "(Default)" } else { $name }
            Write-Output "  [$kind] $dispName = $raw"
        }
    } finally {
        $key.Close()
    }
}

function Dump-EnvSnapshot([string]$Label) {
    Write-Output "*** Env/Registry Snapshot: $Label ***"
    Dump-RegKeyRaw "HKCU" ([Microsoft.Win32.Registry]::CurrentUser) "Environment"
    Dump-RegKeyRaw "HKCU" ([Microsoft.Win32.Registry]::CurrentUser) "Software\Microsoft\Command Processor"
    Dump-RegKeyRaw "HKLM" ([Microsoft.Win32.Registry]::LocalMachine) "Software\Microsoft\Command Processor"
    $profiles = @(
        "$env:USERPROFILE\Documents\WindowsPowerShell\Microsoft.PowerShell_profile.ps1",
        "$env:USERPROFILE\Documents\WindowsPowerShell\profile.ps1",
        "$env:USERPROFILE\Documents\PowerShell\Microsoft.PowerShell_profile.ps1",
        "$env:USERPROFILE\Documents\PowerShell\profile.ps1"
    )
    foreach ($p in $profiles) {
        if (Test-Path -LiteralPath $p) {
            Write-Output "--- Profile EXISTS: $p ---"
            Get-Content -LiteralPath $p | ForEach-Object { Write-Output "  | $_" }
        }
    }
}

function Get-UninstallSnapshot {
    $snap = @{}
    $roots = @(
        @{ Name = "HKLM"; Hive = [Microsoft.Win32.Registry]::LocalMachine; Path = "Software\Microsoft\Windows\CurrentVersion\Uninstall" },
        @{ Name = "HKLM_WOW64"; Hive = [Microsoft.Win32.Registry]::LocalMachine; Path = "Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall" },
        @{ Name = "HKCU"; Hive = [Microsoft.Win32.Registry]::CurrentUser; Path = "Software\Microsoft\Windows\CurrentVersion\Uninstall" }
    )
    foreach ($r in $roots) {
        $k = $r.Hive.OpenSubKey($r.Path, $false)
        if ($null -ne $k) {
            foreach ($sub in $k.GetSubKeyNames()) {
                $sk = $k.OpenSubKey($sub, $false)
                if ($null -ne $sk) {
                    $dn = $sk.GetValue("DisplayName")
                    $dv = $sk.GetValue("DisplayVersion")
                    $il = $sk.GetValue("InstallLocation")
                    $us = $sk.GetValue("UninstallString")
                    $qus = $sk.GetValue("QuietUninstallString")
                    $snap["$($r.Name)\$sub"] = "DisplayName=$dn | Version=$dv | InstallLocation=$il | UninstallString=$us | QuietUninstallString=$qus"
                    $sk.Close()
                }
            }
            $k.Close()
        }
    }
    return $snap
}

function Dump-UninstallDiff($Before, $After, [string]$Label) {
    Write-Output "--- Uninstall Registry Diff ($Label) ---"
    $added = 0
    foreach ($k in ($After.Keys | Sort-Object)) {
        if (-not $Before.ContainsKey($k)) {
            Write-Output "  + [$k] $($After[$k])"
            $added++
        }
    }
    if ($added -eq 0) {
        Write-Output "  (No new Uninstall entries)"
    }
}

function Dump-Pep514 {
    Write-Output "--- PEP 514 Software\Python Check ---"
    foreach ($hivePath in @("HKCU:\Software\Python", "HKLM:\Software\Python", "HKLM:\Software\WOW6432Node\Software\Python")) {
        if (Test-Path $hivePath) {
            Get-ChildItem -Path $hivePath -Recurse -ErrorAction SilentlyContinue | ForEach-Object {
                Write-Output "  Key: $($_.Name)"
                $props = Get-ItemProperty -LiteralPath $_.PSPath -ErrorAction SilentlyContinue
                if ($props) {
                    foreach ($p in $props.PSObject.Properties) {
                        if ($p.Name -notmatch '^PS') {
                            Write-Output "    $($p.Name) = $($p.Value)"
                        }
                    }
                }
            }
        }
    }
}

function Dump-Tree([string]$RootPath, [int]$MaxDepth = 2) {
    Write-Output "--- DirTree (depth<=$MaxDepth): $RootPath ---"
    if (-not (Test-Path -LiteralPath $RootPath)) {
        Write-Output "  (Does not exist)"
        return
    }
    function Walk-Dir([string]$Cur, [int]$Depth, [string]$Prefix) {
        $items = Get-ChildItem -LiteralPath $Cur -Force -ErrorAction SilentlyContinue | Sort-Object { -not $_.PSIsContainer }, Name
        foreach ($it in $items) {
            $linkInfo = ""
            if ($it.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
                $linkInfo = " [Reparse=$($it.LinkType) -> $($it.Target -join ',')]"
            }
            $len = if ($it.PSIsContainer) { "<DIR>" } else { "$($it.Length)B" }
            Write-Output "$Prefix$($it.Mode) $len $($it.Name)$linkInfo"
            if ($it.PSIsContainer -and $Depth -lt $MaxDepth -and -not ($it.Attributes -band [System.IO.FileAttributes]::ReparsePoint)) {
                Walk-Dir $it.FullName ($Depth + 1) ("  " + $Prefix)
            }
        }
    }
    $rootItem = Get-Item -LiteralPath $RootPath -Force
    if ($rootItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        Write-Output "  [ROOT REPARSE: $($rootItem.LinkType) -> $($rootItem.Target -join ',')]"
    }
    Walk-Dir $RootPath 1 "  "
}

# ==============================================================================
# 0. Baseline
# ==============================================================================
Write-Header "0. BASELINE ON WINDOWS-LATEST"
Write-Output "USERPROFILE=$env:USERPROFILE"
Write-Output "APPDATA=$env:APPDATA"
Write-Output "LOCALAPPDATA=$env:LOCALAPPDATA"
Write-Output "ProgramData=$env:ProgramData"
Write-Output "CONDA env var=$env:CONDA"
Write-Output "JAVA_HOME env var=$env:JAVA_HOME"
Dump-EnvSnapshot "Baseline"
$baseUninstall = Get-UninstallSnapshot

if ($env:CONDA -and (Test-Path -LiteralPath $env:CONDA)) {
    Write-Output "--- Pre-installed CONDA at $env:CONDA ---"
    Dump-Tree $env:CONDA 1
    $histFile = Join-Path $env:CONDA "conda-meta\history"
    if (Test-Path -LiteralPath $histFile) {
        Write-Output "--- Pre-installed C:\Miniconda\conda-meta\history (first 30 lines & all '# cmd:' lines) ---"
        Get-Content -LiteralPath $histFile -TotalCount 30 | ForEach-Object { Write-Output "  $_" }
        Write-Output "  [All # cmd: lines in pre-installed CONDA]:"
        Select-String -LiteralPath $histFile -Pattern '^# cmd:' | ForEach-Object { Write-Output "    $($_.Line)" }
    }
}

# ==============================================================================
# 1. pyenv-win
# ==============================================================================
Write-Header "1. PYENV-WIN"
try {
    $uBefore = Get-UninstallSnapshot
    $pyenvInstaller = Join-Path $WorkDir "install-pyenv-win.ps1"
    Invoke-WebRequest -UseBasicParsing -Uri "https://raw.githubusercontent.com/pyenv-win/pyenv-win/master/pyenv-win/install-pyenv-win.ps1" -OutFile $pyenvInstaller
    Write-Output "--- Running official install-pyenv-win.ps1 ---"
    Invoke-Native "powershell.exe" @("-NonInteractive", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $pyenvInstaller)

    Dump-EnvSnapshot "After install-pyenv-win.ps1"
    $uAfter = Get-UninstallSnapshot
    Dump-UninstallDiff $uBefore $uAfter "install-pyenv-win.ps1"

    $pyenvRootDir = "$env:USERPROFILE\.pyenv"
    $pyenvWinDir = "$env:USERPROFILE\.pyenv\pyenv-win"
    Dump-Tree $pyenvRootDir 2
    Dump-Tree "$pyenvWinDir\bin" 1
    Dump-Tree "$pyenvWinDir\libexec" 1

    # Inspect bin\pyenv.bat and bin\pyenv.ps1 to see how PYENV / PYENV_ROOT / PYENV_HOME and shell switching work
    foreach ($bf in @("$pyenvWinDir\bin\pyenv.bat", "$pyenvWinDir\bin\pyenv.ps1", "$pyenvWinDir\bin\pyenv")) {
        if (Test-Path -LiteralPath $bf) {
            Write-Output "--- Content of $bf ---"
            Get-Content -LiteralPath $bf | ForEach-Object { Write-Output "  | $_" }
        }
    }

    # Sync env vars set by installer into current session
    $hkcuEnv = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $false)
    foreach ($vn in @("PYENV", "PYENV_HOME", "PYENV_ROOT")) {
        $val = $hkcuEnv.GetValue($vn, $null)
        if ($val) {
            [Environment]::SetEnvironmentVariable($vn, $val, "Process")
            Write-Output "Synced process env $vn = $val"
        }
    }
    $hkcuEnv.Close()
    $env:PATH = "$pyenvWinDir\bin;$pyenvWinDir\shims;$env:PATH"

    $pyenvBat = "$pyenvWinDir\bin\pyenv.bat"
    $pyenvPs1 = "$pyenvWinDir\bin\pyenv.ps1"
    Invoke-Native $pyenvBat @("--version")

    # Find available 3.11 and 3.12 versions dynamically from pyenv install --list
    $listOut = & $pyenvBat install --list 2>&1 | ForEach-Object { "$_".Trim() }
    $v311 = ($listOut | Where-Object { $_ -match '^3\.11\.\d+$' } | Select-Object -Last 1)
    $v312 = ($listOut | Where-Object { $_ -match '^3\.12\.\d+$' } | Select-Object -Last 1)
    if (-not $v311) { $v311 = "3.11.9" }
    if (-not $v312) { $v312 = "3.12.8" }
    Write-Output "Selected pyenv-win test versions: v311=$v311, v312=$v312"

    $uBeforePy = Get-UninstallSnapshot
    Invoke-Native $pyenvBat @("install", "-q", $v311)
    Invoke-Native $pyenvBat @("install", "-q", $v312)
    $uAfterPy = Get-UninstallSnapshot
    Dump-UninstallDiff $uBeforePy $uAfterPy "pyenv install $v311 & $v312"
    Dump-Pep514

    Dump-Tree "$pyenvWinDir\versions" 2
    Dump-Tree "$pyenvWinDir\versions\$v312" 1
    Dump-Tree "$pyenvWinDir\versions\$v312\Scripts" 1
    if (Test-Path "$pyenvWinDir\versions\$v312\include\patchlevel.h") {
        Write-Output "--- patchlevel.h PY_VERSION in pyenv-win $v312 ---"
        Select-String -LiteralPath "$pyenvWinDir\versions\$v312\include\patchlevel.h" -Pattern "PY_VERSION" | ForEach-Object { Write-Output "  $($_.Line)" }
    }

    # Check shims generated
    Invoke-Native $pyenvBat @("rehash")
    Dump-Tree "$pyenvWinDir\shims" 1
    foreach ($sf in @("python.bat", "python", "python.ps1", "pip.bat", "pip3.bat")) {
        $sp = Join-Path "$pyenvWinDir\shims" $sf
        if (Test-Path -LiteralPath $sp) {
            Write-Output "--- Shim content: $sp ---"
            Get-Content -LiteralPath $sp | ForEach-Object { Write-Output "  | $_" }
        } else {
            Write-Output "--- Shim NOT PRESENT: $sp ---"
        }
    }

    # Version switching: global, local, shell
    Invoke-Native $pyenvBat @("global", $v312)
    Write-Output "--- pyenv-win\version file after 'pyenv global $v312' ---"
    if (Test-Path "$pyenvWinDir\version") {
        Get-Content -LiteralPath "$pyenvWinDir\version" | ForEach-Object { Write-Output "  | $_" }
    }
    Invoke-Native "$pyenvWinDir\shims\python.bat" @("-c", "import sys; print('GLOBAL:', sys.executable, sys.version.split()[0])")

    $projDir = Join-Path $WorkDir "pyenv-proj"
    New-Item -ItemType Directory -Path $projDir -Force | Out-Null
    Push-Location $projDir
    Invoke-Native $pyenvBat @("local", $v311)
    Write-Output ".python-version content: $(Get-Content .python-version)"
    Invoke-Native "$pyenvWinDir\shims\python.bat" @("-c", "import sys; print('LOCAL:', sys.executable, sys.version.split()[0])")

    # Test pyenv shell in cmd.exe and PowerShell
    Write-Output "--- Testing 'pyenv shell' in cmd.exe ---"
    Invoke-Native "cmd.exe" @("/d", "/c", "`"$pyenvBat`" shell $v312 && echo PYENV_VERSION=%PYENV_VERSION% && `"$pyenvWinDir\shims\python.bat`" -c `"import sys; print('CMD_SHELL:', sys.executable)`" && `"$pyenvBat`" shell --unset && echo AFTER_UNSET=%PYENV_VERSION%")

    Write-Output "--- Testing 'pyenv shell' in PowerShell via pyenv.ps1 ---"
    if (Test-Path -LiteralPath $pyenvPs1) {
        Invoke-Native "powershell.exe" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", "& '$pyenvPs1' shell $v312; Write-Output `"PS_PYENV_VERSION=`$env:PYENV_VERSION`"; & '$pyenvWinDir\shims\python.bat' -c 'import sys; print(`"PS_SHELL:`", sys.executable)'")
    }
    Pop-Location

    # Relocation test: test PYENV_ROOT alone, PYENV alone, PYENV_HOME alone, and all three!
    Write-Output "--- Testing pyenv-win relocation env vars individually (PYENV_ROOT vs PYENV vs PYENV_HOME) ---"
    $customPyenv = "C:\custom-pyenv\pyenv-win"
    New-Item -ItemType Directory -Path "C:\custom-pyenv" -Force | Out-Null
    Copy-Item -LiteralPath $pyenvWinDir -Destination $customPyenv -Recurse -Force
    Invoke-Native "cmd.exe" @("/d", "/c", "set PYENV=&& set PYENV_HOME=&& set PYENV_ROOT=$customPyenv&& `"$customPyenv\bin\pyenv.bat`" versions && `"$customPyenv\shims\python.bat`" -c `"import sys; print('ONLY_PYENV_ROOT:', sys.executable)`"")
    Invoke-Native "cmd.exe" @("/d", "/c", "set PYENV=$customPyenv&& set PYENV_HOME=&& set PYENV_ROOT=&& `"$customPyenv\bin\pyenv.bat`" versions && `"$customPyenv\shims\python.bat`" -c `"import sys; print('ONLY_PYENV:', sys.executable)`"")
    Invoke-Native "cmd.exe" @("/d", "/c", "set PYENV=&& set PYENV_HOME=$customPyenv&& set PYENV_ROOT=&& `"$customPyenv\bin\pyenv.bat`" versions && `"$customPyenv\shims\python.bat`" -c `"import sys; print('ONLY_PYENV_HOME:', sys.executable)`"")
    Invoke-Native "cmd.exe" @("/d", "/c", "set PYENV=$customPyenv&& set PYENV_HOME=$customPyenv&& set PYENV_ROOT=$customPyenv&& `"$customPyenv\bin\pyenv.bat`" versions && `"$customPyenv\shims\python.bat`" -c `"import sys; print('ALL_THREE:', sys.executable)`"")

    # Inspect pyenv-uninstall script & test both 'pyenv uninstall -f <ver>' and 'pyenv uninstall <ver>' (with <NUL so stdin never hangs)
    foreach ($uf in (Get-ChildItem "$pyenvWinDir\libexec\pyenv-uninstall*" -ErrorAction SilentlyContinue)) {
        Write-Output "--- Content of $($uf.FullName) ---"
        Get-Content -LiteralPath $uf.FullName | Select-Object -First 100 | ForEach-Object { Write-Output "  | $_" }
    }
    Write-Output "--- Testing 'pyenv uninstall -f $v311' (<NUL) ---"
    Invoke-Native "cmd.exe" @("/d", "/c", "`"$pyenvBat`" uninstall -f $v311 <NUL")
    Write-Output "Does versions\$v311 still exist after -f? $(Test-Path "$pyenvWinDir\versions\$v311")"
    if (Test-Path "$pyenvWinDir\versions\$v311") {
        Write-Output "--- Now testing 'pyenv uninstall $v311' (without -f, <NUL) ---"
        Invoke-Native "cmd.exe" @("/d", "/c", "`"$pyenvBat`" uninstall $v311 <NUL")
        Write-Output "Does versions\$v311 still exist without -f (<NUL)? $(Test-Path "$pyenvWinDir\versions\$v311")"
    }
} catch {
    Write-Output "SECTION 1 ERROR: $_"
}

# ==============================================================================
# 2. uv
# ==============================================================================
Write-Header "2. UV"
try {
    $uBefore = Get-UninstallSnapshot
    $uvInstaller = Join-Path $WorkDir "install-uv.ps1"
    Invoke-WebRequest -UseBasicParsing -Uri "https://astral.sh/uv/install.ps1" -OutFile $uvInstaller
    Write-Output "--- Running official uv install.ps1 ---"
    & $uvInstaller 2>&1 | ForEach-Object { Write-Output "  $_" }

    Dump-EnvSnapshot "After uv install.ps1"
    $uAfter = Get-UninstallSnapshot
    Dump-UninstallDiff $uBefore $uAfter "uv install.ps1"

    $uvExe = "$env:USERPROFILE\.local\bin\uv.exe"
    if (-not (Test-Path -LiteralPath $uvExe)) {
        $foundUv = Get-Command uv -ErrorAction SilentlyContinue
        if ($foundUv) { $uvExe = $foundUv.Source }
    }
    Write-Output "uvExe=$uvExe"
    Dump-Tree "$env:USERPROFILE\.local\bin" 1
    Dump-Tree "$env:APPDATA\uv" 2
    Dump-Tree "$env:LOCALAPPDATA\uv" 1

    Invoke-Native $uvExe @("--version")
    Invoke-Native $uvExe @("python", "dir")
    Invoke-Native $uvExe @("python", "dir", "--bin")
    Invoke-Native $uvExe @("tool", "dir")
    Invoke-Native $uvExe @("tool", "dir", "--bin")
    Invoke-Native $uvExe @("cache", "dir")

    # Install Python 3.11 and 3.12 via uv
    Invoke-Native $uvExe @("python", "install", "3.11", "3.12")
    Dump-Tree "$env:APPDATA\uv\python" 1
    Dump-Tree "$env:USERPROFILE\.local\bin" 1

    $uvPyDirs = Get-ChildItem -LiteralPath "$env:APPDATA\uv\python" -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^cpython-3\.12\.\d+-' -and -not ($_.Attributes -band [System.IO.FileAttributes]::ReparsePoint) }
    $uvPy312 = $uvPyDirs | Select-Object -First 1
    if ($uvPy312) {
        Dump-Tree $uvPy312.FullName 1
        Dump-Tree (Join-Path $uvPy312.FullName "Scripts") 1
        Dump-Tree (Join-Path $uvPy312.FullName "Lib\site-packages") 1
        # Run codamend PYTHON_ARGS health probe on fresh uv python
        $pyCheck = "import sys,importlib.util as u;print(sys.version.split()[0],sys.implementation.name,*['no-'+n for m,n in [('_ssl','ssl'),('_sqlite3','sqlite3'),('zlib','zlib'),('_ctypes','ctypes'),('ensurepip','venv'),('pip','pip')] if u.find_spec(m) is None])"
        Invoke-Native (Join-Path $uvPy312.FullName "python.exe") @("-B", "-I", "-c", $pyCheck)
    }

    # Test uv python install --default
    Write-Output "--- Testing 'uv python install 3.12 --default' ---"
    Invoke-Native $uvExe @("python", "install", "3.12", "--default")
    Dump-Tree "$env:USERPROFILE\.local\bin" 1

    # Inspect trampoline binary in .local\bin\python.exe & python3.12.exe
    foreach ($tName in @("python.exe", "python3.exe", "python3.12.exe")) {
        $tp = Join-Path "$env:USERPROFILE\.local\bin" $tName
        if (Test-Path -LiteralPath $tp) {
            $tb = [System.IO.File]::ReadAllBytes($tp)
            $tAscii = [System.Text.Encoding]::ASCII.GetString($tb)
            $isTramp = $tAscii.Contains('name="uv.Trampoline"')
            $targetMatch = [regex]::Match($tAscii, '[A-Za-z]:\\[^\x00-\x1f<>:"|?*]+\\python\.exe')
            Write-Output "  Trampoline check [$tName]: Size=$($tb.Length)B, IsUvTrampoline=$isTramp, EmbeddedTarget=$($targetMatch.Value)"
        }
    }

    # Test uv tool install (pure rust binary tool 'ruff' + python script tool 'pycowsay')
    Invoke-Native $uvExe @("tool", "install", "ruff")
    Invoke-Native $uvExe @("tool", "install", "pycowsay")
    Dump-Tree "$env:APPDATA\uv\tools" 2
    foreach ($toolName in @("ruff", "pycowsay")) {
        $rcpt = "$env:APPDATA\uv\tools\$toolName\uv-receipt.toml"
        $cfg = "$env:APPDATA\uv\tools\$toolName\pyvenv.cfg"
        if (Test-Path $cfg) {
            Write-Output "--- $toolName pyvenv.cfg ---"
            Get-Content $cfg | ForEach-Object { Write-Output "  | $_" }
        }
        if (Test-Path $rcpt) {
            Write-Output "--- $toolName uv-receipt.toml ---"
            Get-Content $rcpt | ForEach-Object { Write-Output "  | $_" }
        }
        $binExe = "$env:USERPROFILE\.local\bin\$toolName.exe"
        if (Test-Path $binExe) {
            $bb = [System.IO.File]::ReadAllBytes($binExe)
            $bAscii = [System.Text.Encoding]::ASCII.GetString($bb)
            Write-Output "  Tool bin [$toolName.exe]: Size=$($bb.Length)B, IsUvTrampoline=$($bAscii.Contains('name="uv.Trampoline"'))"
        }
    }

    # Test uv python uninstall <ver> and relocation via UV_PYTHON_INSTALL_DIR
    $uvPy311 = Get-ChildItem -LiteralPath "$env:APPDATA\uv\python" -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match '^cpython-3\.11\.\d+-' -and -not ($_.Attributes -band [System.IO.FileAttributes]::ReparsePoint) } |
        Select-Object -First 1
    if ($uvPy311) {
        $ver311 = ($uvPy311.Name -split '-')[1]
        Write-Output "--- Testing 'uv python uninstall $ver311' ---"
        Invoke-Native $uvExe @("python", "uninstall", $ver311)
        Dump-Tree "$env:APPDATA\uv\python" 1
        Dump-Tree "$env:USERPROFILE\.local\bin" 1
    }

    Write-Output "--- Testing relocated UV_PYTHON_INSTALL_DIR=C:\custom-uv-py ---"
    $env:UV_PYTHON_INSTALL_DIR = "C:\custom-uv-py"
    $env:UV_PYTHON_BIN_DIR = "C:\custom-uv-bin"
    Invoke-Native $uvExe @("python", "install", "3.11")
    Dump-Tree "C:\custom-uv-py" 1
    Dump-Tree "C:\custom-uv-bin" 1
    Invoke-Native $uvExe @("python", "uninstall", "3.11")
    Dump-Tree "C:\custom-uv-py" 1
    Remove-Item Env:UV_PYTHON_INSTALL_DIR -ErrorAction SilentlyContinue
    Remove-Item Env:UV_PYTHON_BIN_DIR -ErrorAction SilentlyContinue
} catch {
    Write-Output "SECTION 2 ERROR: $_"
}

# ==============================================================================
# 3. conda (Miniconda3 + Miniforge3 + Micromamba)
# ==============================================================================
Write-Header "3. CONDA (MINICONDA3, MINIFORGE3, MICROMAMBA)"
try {
    $env:CONDA_PLUGINS_AUTO_ACCEPT_TOS = "yes"
    $uBefore = Get-UninstallSnapshot

    $mcExeInstaller = Join-Path $WorkDir "Miniconda3-Windows-x86_64.exe"
    $mfExeInstaller = Join-Path $WorkDir "Miniforge3-Windows-x86_64.exe"
    $mcRoot = "$env:USERPROFILE\miniconda3"
    $mfRoot = "$env:USERPROFILE\miniforge3"

    Write-Output "--- Downloading Miniconda3 & Miniforge3 installers ---"
    Invoke-WebRequest -UseBasicParsing -Uri "https://repo.anaconda.com/miniconda/Miniconda3-latest-Windows-x86_64.exe" -OutFile $mcExeInstaller
    Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/conda-forge/miniforge/releases/latest/download/Miniforge3-Windows-x86_64.exe" -OutFile $mfExeInstaller

    Write-Output "--- Installing Miniconda3 silently to $mcRoot ---"
    $p1 = Start-Process -FilePath $mcExeInstaller -ArgumentList @("/InstallationType=JustMe", "/RegisterPython=0", "/AddToPath=0", "/S", "/D=$mcRoot") -Wait -PassThru
    Write-Output "Miniconda3 installer ExitCode=$($p1.ExitCode)"

    Write-Output "--- Installing Miniforge3 silently to $mfRoot ---"
    $p2 = Start-Process -FilePath $mfExeInstaller -ArgumentList @("/InstallationType=JustMe", "/RegisterPython=0", "/AddToPath=0", "/S", "/D=$mfRoot") -Wait -PassThru
    Write-Output "Miniforge3 installer ExitCode=$($p2.ExitCode)"

    $uAfter = Get-UninstallSnapshot
    Dump-UninstallDiff $uBefore $uAfter "Miniconda3 + Miniforge3 silent install"
    Dump-Pep514

    # Directory layouts of base environments
    foreach ($cRoot in @($mcRoot, $mfRoot)) {
        Write-Output "=== Layout of $cRoot ==="
        Dump-Tree $cRoot 1
        Dump-Tree "$cRoot\condabin" 1
        Write-Output "--- Key executables in $cRoot\Scripts ---"
        Get-ChildItem "$cRoot\Scripts" -ErrorAction SilentlyContinue | Where-Object { $_.Name -match 'conda|mamba|pip|wheel|activate' } | ForEach-Object {
            Write-Output "  $($_.Mode) $($_.Length)B $($_.Name)"
        }
        Write-Output "--- Key executables in $cRoot\Library\bin ---"
        Get-ChildItem "$cRoot\Library\bin" -ErrorAction SilentlyContinue | Where-Object { $_.Name -match 'conda|mamba|libssl|libcrypto|sqlite3|zlib' } | ForEach-Object {
            Write-Output "  $($_.Mode) $($_.Length)B $($_.Name)"
        }
        Write-Output "--- Base site-packages & patchlevel.h check ---"
        Write-Output "  Lib\site-packages exists: $(Test-Path "$cRoot\Lib\site-packages")"
        Write-Output "  include\patchlevel.h exists: $(Test-Path "$cRoot\include\patchlevel.h")"

        # Test clean environment execution (simulating scan.rs clean() with stripped PATH!)
        $pyExe = Join-Path $cRoot "python.exe"
        if (Test-Path $pyExe) {
            $pyCheck = "import sys,importlib.util as u;print(sys.version.split()[0],sys.implementation.name,*['no-'+n for m,n in [('_ssl','ssl'),('_sqlite3','sqlite3'),('zlib','zlib'),('_ctypes','ctypes'),('ensurepip','venv'),('pip','pip')] if u.find_spec(m) is None])"
            $psi = New-Object System.Diagnostics.ProcessStartInfo($pyExe, "-B -I -c `"$pyCheck`"")
            $psi.RedirectStandardOutput = $true
            $psi.RedirectStandardError = $true
            $psi.UseShellExecute = $false
            $psi.EnvironmentVariables.Clear()
            $psi.EnvironmentVariables["SystemRoot"] = $env:SystemRoot
            $psi.EnvironmentVariables["PATH"] = "$env:SystemRoot\System32"
            $proc = [System.Diagnostics.Process]::Start($psi)
            $proc.WaitForExit()
            Write-Output "  [clean() env test with PATH=System32 only]: Exit=$($proc.ExitCode) Out=$($proc.StandardOutput.ReadToEnd().Trim()) Err=$($proc.StandardError.ReadToEnd().Trim())"
        }
    }

    # Create named & custom-prefix environments across Miniconda3, Miniforge3 (conda & mamba), and micromamba
    Write-Output "--- Creating environments to inspect conda-meta\history '# cmd:' lines ---"
    Invoke-Native "$mcRoot\condabin\conda.bat" @("create", "-y", "-n", "mc_bat", "python=3.11", "--override-channels", "-c", "conda-forge")
    Invoke-Native "$mcRoot\Scripts\conda.exe" @("create", "-y", "-n", "mc_exe", "python=3.11", "--override-channels", "-c", "conda-forge")
    Invoke-Native "$mfRoot\condabin\conda.bat" @("create", "-y", "-n", "mf_conda", "python=3.11", "pip")
    if (Test-Path "$mfRoot\condabin\mamba.bat") {
        Invoke-Native "$mfRoot\condabin\mamba.bat" @("create", "-y", "-n", "mf_mamba", "python=3.11")
    } elseif (Test-Path "$mfRoot\Library\bin\mamba.exe") {
        Invoke-Native "$mfRoot\Library\bin\mamba.exe" @("create", "-y", "-n", "mf_mamba", "python=3.11")
    }
    Invoke-Native "$mfRoot\condabin\conda.bat" @("create", "-y", "-p", "C:\custom-conda-envs\ext_env", "python=3.12")

    # Also test micromamba
    $umTar = Join-Path $WorkDir "micromamba.tar.bz2"
    $umDir = Join-Path $WorkDir "umamba-bin"
    New-Item -ItemType Directory -Path $umDir -Force | Out-Null
    Invoke-Native "curl.exe" @("-Ls", "https://micro.mamba.pm/api/micromamba/win-64/latest", "-o", $umTar)
    if (Test-Path $umTar) {
        Invoke-Native "tar.exe" @("-xjf", $umTar, "-C", $umDir)
        $umExe = Join-Path $umDir "Library\bin\micromamba.exe"
        if (-not (Test-Path $umExe)) {
            $umFound = Get-ChildItem $umDir -Recurse -Filter "micromamba.exe" | Select-Object -First 1
            if ($umFound) { $umExe = $umFound.FullName }
        }
        if (Test-Path $umExe) {
            Invoke-Native $umExe @("create", "-y", "-r", "C:\custom-umamba", "-n", "um_env", "python=3.11", "-c", "conda-forge")
        }
    }

    # Dump named env layout (mf_conda)
    Dump-Tree "$mfRoot\envs\mf_conda" 1
    Dump-Tree "$mfRoot\envs\mf_conda\Scripts" 1

    # Dump conda-meta\history for EVERY base and created environment!
    $historyTargets = @(
        @{ Label = "Miniconda3 base"; Path = "$mcRoot\conda-meta\history" },
        @{ Label = "Miniforge3 base"; Path = "$mfRoot\conda-meta\history" },
        @{ Label = "Miniconda3 condabin\conda.bat env (mc_bat)"; Path = "$mcRoot\envs\mc_bat\conda-meta\history" },
        @{ Label = "Miniconda3 Scripts\conda.exe env (mc_exe)"; Path = "$mcRoot\envs\mc_exe\conda-meta\history" },
        @{ Label = "Miniforge3 condabin\conda.bat env (mf_conda)"; Path = "$mfRoot\envs\mf_conda\conda-meta\history" },
        @{ Label = "Miniforge3 mamba env (mf_mamba)"; Path = "$mfRoot\envs\mf_mamba\conda-meta\history" },
        @{ Label = "Miniforge3 -p external env (ext_env)"; Path = "C:\custom-conda-envs\ext_env\conda-meta\history" },
        @{ Label = "Micromamba env (um_env)"; Path = "C:\custom-umamba\envs\um_env\conda-meta\history" }
    )
    foreach ($ht in $historyTargets) {
        Write-Output "=== conda-meta\history: $($ht.Label) [$($ht.Path)] ==="
        if (Test-Path -LiteralPath $ht.Path) {
            Get-Content -LiteralPath $ht.Path -TotalCount 15 | ForEach-Object { Write-Output "  | $_" }
            Write-Output "  [All # cmd: lines]:"
            Select-String -LiteralPath $ht.Path -Pattern '^# cmd:' | ForEach-Object { Write-Output "    $($_.Line)" }
        } else {
            Write-Output "  (Not found)"
        }
    }

    # Dump ~/.conda/environments.txt
    $envTxt = "$env:USERPROFILE\.conda\environments.txt"
    Write-Output "=== $envTxt ==="
    if (Test-Path -LiteralPath $envTxt) {
        Get-Content -LiteralPath $envTxt | ForEach-Object { Write-Output "  | $_" }
    } else {
        Write-Output "  (Does not exist)"
    }

    # Test conda init powershell & conda init cmd.exe
    Write-Output "--- Running 'conda init powershell' and 'conda init cmd.exe' (Miniforge3) ---"
    Invoke-Native "$mfRoot\condabin\conda.bat" @("init", "powershell", "cmd.exe")
    Dump-EnvSnapshot "After conda init powershell cmd.exe"

    # Test actual activation in cmd.exe and PowerShell + conda run
    Write-Output "--- Testing 'conda activate mf_conda' in cmd.exe ---"
    Invoke-Native "cmd.exe" @("/c", "conda activate mf_conda && set CONDA && echo PATH=%PATH% && where python")

    Write-Output "--- Testing 'conda activate mf_conda' in PowerShell ---"
    Invoke-Native "powershell.exe" @("-ExecutionPolicy", "Bypass", "-Command", "conda activate mf_conda; Get-ChildItem Env:CONDA* | ForEach-Object { `"$($_.Name)=$($_.Value)`" }; Write-Output `"PATH=`$env:PATH`"; (Get-Command python).Source")

    Write-Output "--- Testing 'conda run -n mf_conda' env vars ---"
    Invoke-Native "$mfRoot\condabin\conda.bat" @("run", "-n", "mf_conda", "cmd.exe", "/d", "/c", "set CONDA")

    # Check .condarc search paths via 'conda info --json' / 'conda config --show-sources'
    Invoke-Native "$mfRoot\condabin\conda.bat" @("info")
    Invoke-Native "$mfRoot\condabin\conda.bat" @("config", "--show", "envs_dirs", "pkgs_dirs")

    # Test uninstalling single conda env via 'conda env remove -y -p <path>'
    Write-Output "--- Testing 'conda env remove -y -p C:\custom-conda-envs\ext_env' ---"
    Invoke-Native "$mfRoot\condabin\conda.bat" @("env", "remove", "-y", "-p", "C:\custom-conda-envs\ext_env")
    Write-Output "Does C:\custom-conda-envs\ext_env still exist? $(Test-Path 'C:\custom-conda-envs\ext_env')"
    Write-Output "environments.txt after remove:"
    if (Test-Path -LiteralPath $envTxt) {
        Get-Content -LiteralPath $envTxt | ForEach-Object { Write-Output "  | $_" }
    }
} catch {
    Write-Output "SECTION 3 ERROR: $_"
}

# ==============================================================================
# 4. jabba
# ==============================================================================
Write-Header "4. JABBA"
try {
    $uBefore = Get-UninstallSnapshot
    $jabbaInstaller = Join-Path $WorkDir "install-jabba.ps1"
    Invoke-WebRequest -UseBasicParsing -Uri "https://github.com/jabba-Team/jabba/raw/main/install.ps1" -OutFile $jabbaInstaller
    Write-Output "--- Content of jabba install.ps1 ---"
    Get-Content -LiteralPath $jabbaInstaller | ForEach-Object { Write-Output "  | $_" }

    Write-Output "--- Running jabba install.ps1 ---"
    Invoke-Native "powershell.exe" @("-NonInteractive", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $jabbaInstaller)

    $jabbaHome = "$env:USERPROFILE\.jabba"
    $jabbaExe = "$jabbaHome\bin\jabba.exe"
    if (-not (Test-Path -LiteralPath $jabbaExe)) {
        Write-Output "Fallback: fetching latest jabba windows-amd64 binary from GitHub releases API..."
        $rel = Invoke-RestMethod -UseBasicParsing -Uri "https://api.github.com/repos/jabba-Team/jabba/releases/latest"
        $asset = $rel.assets | Where-Object { $_.name -match 'windows-amd64\.exe$' } | Select-Object -First 1
        if ($asset) {
            New-Item -ItemType Directory -Path "$jabbaHome\bin" -Force | Out-Null
            Invoke-WebRequest -UseBasicParsing -Uri $asset.browser_download_url -OutFile $jabbaExe
        }
    }

    Dump-EnvSnapshot "After jabba install.ps1"
    $uAfter = Get-UninstallSnapshot
    Dump-UninstallDiff $uBefore $uAfter "jabba install.ps1"

    Dump-Tree $jabbaHome 2
    foreach ($jf in @("$jabbaHome\jabba.ps1", "$jabbaHome\jabba.sh")) {
        if (Test-Path -LiteralPath $jf) {
            Write-Output "--- Content of $jf ---"
            Get-Content -LiteralPath $jf | ForEach-Object { Write-Output "  | $_" }
        }
    }

    Invoke-Native $jabbaExe @("--version")

    # Dynamically select an available JDK from jabba ls-remote with fallback across vendors
    $remoteJdk = & $jabbaExe ls-remote 2>&1 | ForEach-Object { "$_".Trim() } | Where-Object { $_ -match '^[a-z0-9-]+@' }
    Write-Output "--- Sample jabba ls-remote entries (first 30) ---"
    $remoteJdk | Select-Object -First 30 | ForEach-Object { Write-Output "  $_" }

    $candidates = @()
    foreach ($pat in @('^zulu@(1\.)?(21|17)\.', '^temurin@(1\.)?(21|17)\.', '^openjdk@(1\.)?(21|17)\.', '^amazon-corretto@(1\.)?(21|17)\.', '^(zulu|openjdk|temurin)@')) {
        $m = ($remoteJdk | Where-Object { $_ -match $pat } | Select-Object -First 1)
        if ($m -and ($candidates -notcontains $m)) { $candidates += $m }
    }
    Write-Output "Candidate jabba JDKs: $($candidates -join ', ')"

    $jdk1 = $null
    foreach ($cand in $candidates) {
        $ec = Invoke-Native $jabbaExe @("install", $cand)
        if ($ec -eq 0 -and (Get-ChildItem -LiteralPath "$jabbaHome\jdk" -Directory -ErrorAction SilentlyContinue)) {
            $jdk1 = $cand
            break
        }
    }

    if ($jdk1) {
        Dump-Tree "$jabbaHome\jdk" 3

        $installedDir = Get-ChildItem -LiteralPath "$jabbaHome\jdk" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($installedDir) {
            $dirName = $installedDir.Name
            Write-Output "Installed JDK directory name: $dirName"
            Dump-Tree $installedDir.FullName 1
            Dump-Tree (Join-Path $installedDir.FullName "bin") 1
            if (Test-Path (Join-Path $installedDir.FullName "release")) {
                Write-Output "--- JDK release file ---"
                Get-Content -LiteralPath (Join-Path $installedDir.FullName "release") | Select-Object -First 20 | ForEach-Object { Write-Output "  | $_" }
            }

            # Test jabba alias default
            Invoke-Native $jabbaExe @("alias", "default", $dirName)
            Dump-Tree "$jabbaHome\alias" 1
            if (Test-Path "$jabbaHome\alias\default") {
                Write-Output "alias\default content: $(Get-Content -LiteralPath "$jabbaHome\alias\default")"
            }

            # Test what raw jabba.exe outputs on 'use' (which jabba.ps1 evaluates)
            Write-Output "--- Raw 'jabba.exe use $dirName' output ---"
            Invoke-Native $jabbaExe @("use", $dirName)

            # Test 'jabba use' inside PowerShell with jabba.ps1 sourced
            Write-Output "--- Testing 'jabba use $dirName' and 'jabba deactivate' in PowerShell ---"
            Invoke-Native "powershell.exe" @("-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", ". '$jabbaHome\jabba.ps1'; Write-Output `"BEFORE JAVA_HOME=`$env:JAVA_HOME`"; jabba use '$dirName'; Write-Output `"AFTER JAVA_HOME=`$env:JAVA_HOME`"; Write-Output `"AFTER PATH TOP=$(($env:PATH -split ';')[0..2] -join ';')`"; & java -version; jabba deactivate; Write-Output `"DEACTIVATED JAVA_HOME=`$env:JAVA_HOME`"")

            # Test JABBA_HOME relocation
            Write-Output "--- Testing JABBA_HOME=C:\custom-jabba relocation ---"
            New-Item -ItemType Directory -Path "C:\custom-jabba\jdk" -Force | Out-Null
            Copy-Item -LiteralPath $installedDir.FullName -Destination "C:\custom-jabba\jdk\$dirName" -Recurse -Force
            Copy-Item -LiteralPath "$jabbaHome\bin" -Destination "C:\custom-jabba\bin" -Recurse -Force
            $env:JABBA_HOME = "C:\custom-jabba"
            Invoke-Native "C:\custom-jabba\bin\jabba.exe" @("ls")
            Invoke-Native "C:\custom-jabba\bin\jabba.exe" @("uninstall", $dirName)
            Write-Output "Does C:\custom-jabba\jdk\$dirName exist after relocated uninstall? $(Test-Path "C:\custom-jabba\jdk\$dirName")"
            Remove-Item Env:JABBA_HOME -ErrorAction SilentlyContinue

            # Test jabba uninstall in default JABBA_HOME
            Write-Output "--- Testing 'jabba uninstall $dirName' in default JABBA_HOME ---"
            Invoke-Native $jabbaExe @("uninstall", $dirName)
            Write-Output "Does $jabbaHome\jdk\$dirName exist after uninstall? $(Test-Path "$jabbaHome\jdk\$dirName")"
        }
    }
} catch {
    Write-Output "SECTION 4 ERROR: $_"
}

Write-Header "ALL PROBES COMPLETED"
