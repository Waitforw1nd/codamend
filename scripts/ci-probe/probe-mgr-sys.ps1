#Requires -Version 5.1
# Disposable-environment empirical probe for Windows system package managers:
# Scoop, Chocolatey, and winget (installing Node.js, Python, JDK, Go).
# STRICT SAFETY GUARD: refuses to run outside GitHub Actions / explicit disposable VM.

$ErrorActionPreference = 'Continue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$OutputEncoding = [System.Text.Encoding]::UTF8

if ($env:GITHUB_ACTIONS -ne 'true' -and $env:CODAMEND_DISPOSABLE -ne '1') {
    Write-Error "REFUSED: probe-mgr-sys.ps1 mutates packages, registry, and PATH. Only run in GitHub Actions or disposable VM!"
    exit 1
}
if (Test-Path -LiteralPath 'e:\codamend\AGENTS.md') {
    Write-Error "REFUSED: Detected developer workstation e:\codamend!"
    exit 1
}

function Write-Section([string]$Title) {
    Write-Host ""
    Write-Host ("=" * 88)
    Write-Host ">>> $Title"
    Write-Host ("=" * 88)
}

function Get-PeInfo([string]$ExePath) {
    if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) { return "NOT_A_FILE" }
    try {
        $fs = [System.IO.File]::OpenRead($ExePath)
        try {
            $len = $fs.Length
            if ($len -lt 64) { return "LEN=$len (too small for PE)" }
            $br = New-Object System.IO.BinaryReader($fs)
            $mz = $br.ReadUInt16()
            if ($mz -ne 0x5A4D) { return "LEN=$len (not MZ: 0x$($mz.ToString('X4')))" }
            $fs.Seek(0x3C, [System.IO.SeekOrigin]::Begin) | Out-Null
            $peOffset = $br.ReadInt32()
            if ($peOffset -lt 0 -or ($peOffset + 26 + 70) -gt $len) { return "LEN=$len (bad peOffset=$peOffset)" }
            $fs.Seek($peOffset, [System.IO.SeekOrigin]::Begin) | Out-Null
            $sig = $br.ReadUInt32()
            if ($sig -ne 0x00004550) { return "LEN=$len (not PE)" }
            $machine = $br.ReadUInt16()
            # Skip NumberOfSections(2) + TimeDateStamp(4) + PtrToSym(4) + NumSym(4) + SizeOfOptHdr(2) + Characteristics(2) = 18 bytes
            $fs.Seek(18, [System.IO.SeekOrigin]::Current) | Out-Null
            $magic = $br.ReadUInt16() # 0x10b = PE32, 0x20b = PE32+
            # Subsystem is at offset 68 from start of OptionalHeader (we already read 2 bytes of OptionalHeader -> seek +66)
            $fs.Seek(66, [System.IO.SeekOrigin]::Current) | Out-Null
            $subsys = $br.ReadUInt16()
            $mName = switch ($machine) { 0x8664 { 'x64' } 0xAA64 { 'arm64' } 0x014C { 'x86' } default { "0x$($machine.ToString('X4'))" } }
            $sName = switch ($subsys) { 2 { 'GUI(2)' } 3 { 'CUI(3)' } default { "$subsys" } }
            return "LEN=$len ARCH=$mName SUBSYS=$sName"
        } finally {
            $fs.Dispose()
        }
    } catch {
        return "ERR=$($_.Exception.Message)"
    }
}

function Show-ReparseInfo([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) {
        Write-Host "  [MISSING] $Path"
        return
    }
    $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
    $lt = $item.LinkType
    $tgt = ($item.Target -join ', ')
    Write-Host "  [ITEM] $Path | Attr=$($item.Attributes) | LinkType=$lt | Target=$tgt"
    if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        $fsOut = & cmd.exe /c "fsutil reparsepoint query `"$Path`"" 2>&1
        ($fsOut | Select-Object -First 6) | ForEach-Object { Write-Host "    fsutil: $_" }
    }
}

function Show-RawEnv([string]$Label) {
    Write-Host "--- Raw Registry Environment [$Label] ---"
    $targets = @(
        @{ Name = 'HKLM_SYS'; Root = [Microsoft.Win32.Registry]::LocalMachine; Sub = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment' },
        @{ Name = 'HKCU_USR'; Root = [Microsoft.Win32.Registry]::CurrentUser;  Sub = 'Environment' }
    )
    foreach ($t in $targets) {
        $key = $t.Root.OpenSubKey($t.Sub, $false)
        if ($null -eq $key) { continue }
        try {
            foreach ($vName in ($key.GetValueNames() | Sort-Object)) {
                if ($vName -match '^(Path|PATHEXT|JAVA_HOME|JDK_HOME|JRE_HOME|GOROOT|GOPATH|PYTHON.*|NODE.*|NPM.*|SCOOP.*|Chocolatey.*)$') {
                    $kind = $key.GetValueKind($vName)
                    $raw = $key.GetValue($vName, '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                    if ($vName -ieq 'Path') {
                        Write-Host "  [$($t.Name)] $vName ($kind):"
                        ($raw -split ';') | ForEach-Object { Write-Host "    - $_" }
                    } else {
                        Write-Host "  [$($t.Name)] $vName ($kind) = $raw"
                    }
                }
            }
        } finally {
            $key.Dispose()
        }
    }
}

function Get-ArpSnapshot {
    $snap = @{}
    $roots = @(
        @{ Tag = 'HKLM_64'; Path = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall' },
        @{ Tag = 'HKLM_32'; Path = 'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall' },
        @{ Tag = 'HKCU';    Path = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall' }
    )
    foreach ($r in $roots) {
        if (-not (Test-Path $r.Path)) { continue }
        Get-ChildItem $r.Path -ErrorAction SilentlyContinue | ForEach-Object {
            $id = "$($r.Tag)|$($_.PSChildName)"
            $props = Get-ItemProperty $_.PSPath -ErrorAction SilentlyContinue
            $dict = [ordered]@{}
            if ($null -ne $props) {
                foreach ($p in ($props.PSObject.Properties | Sort-Object Name)) {
                    if ($p.Name -notlike 'PS*') {
                        $dict[$p.Name] = "$($p.Value)"
                    }
                }
            }
            $snap[$id] = $dict
        }
    }
    return $snap
}

function Show-ArpDiff($Before, $After, [string]$Label) {
    Write-Host "--- ARP Uninstall Registry Diff [$Label] ---"
    $added = 0
    foreach ($k in ($After.Keys | Sort-Object)) {
        if (-not $Before.ContainsKey($k)) {
            $added++
            Write-Host "  [+ARP ADDED] $k"
            foreach ($pn in $After[$k].Keys) {
                Write-Host "      $pn = $($After[$k][$pn])"
            }
        } else {
            # Check if DisplayVersion or InstallLocation or WinGet* changed
            $b = $Before[$k]
            $a = $After[$k]
            $diffs = @()
            foreach ($pn in $a.Keys) {
                if (-not $b.ContainsKey($pn) -or $b[$pn] -ne $a[$pn]) {
                    $diffs += "${pn}: '$($b[$pn])' -> '$($a[$pn])'"
                }
            }
            if ($diffs.Count -gt 0) {
                Write-Host "  [~ARP MODIFIED] $k"
                $diffs | ForEach-Object { Write-Host "      $_" }
            }
        }
    }
    foreach ($k in ($Before.Keys | Sort-Object)) {
        if (-not $After.ContainsKey($k)) {
            Write-Host "  [-ARP REMOVED] $k (was DisplayName=$($Before[$k]['DisplayName']))"
        }
    }
    if ($added -eq 0) {
        Write-Host "  (0 new ARP Uninstall entries added)"
    }
}

# Helper Python script directory for SQLite & Chocolatey deflate inspection
$workDir = Join-Path $env:TEMP "codamend-probe-mgr-sys"
New-Item -ItemType Directory -Path $workDir -Force | Out-Null

$pyExe = (Get-Command python.exe -ErrorAction SilentlyContinue).Source
if (-not $pyExe) {
    $pyCandidates = Get-ChildItem "C:\hostedtoolcache\windows\Python\*\x64\python.exe" -ErrorAction SilentlyContinue
    if ($pyCandidates) { $pyExe = ($pyCandidates | Select-Object -Last 1).FullName }
}
Write-Host "Helper Python for SQLite/Deflate decoding: $pyExe"

$dumpSqlitePy = Join-Path $workDir "dump_winget_sqlite.py"
@'
import os, shutil, sqlite3, sys
sys.stdout.reconfigure(encoding="utf-8")

roots = [
    os.path.join(os.environ.get("LOCALAPPDATA", ""), r"Packages\Microsoft.DesktopAppInstaller_8wekyb3d8bbwe\LocalState"),
    os.path.join(os.environ.get("LOCALAPPDATA", ""), r"Microsoft\WinGet"),
    os.path.join(os.environ.get("ProgramData", r"C:\ProgramData"), r"Microsoft\WinGet"),
    r"C:\Program Files\WinGet",
    r"C:\Program Files (x86)\WinGet",
    r"C:\Windows\System32\config\systemprofile\AppData\Local\Microsoft\WinGet",
]

found = []
for r in roots:
    if os.path.exists(r):
        for dirpath, _, filenames in os.walk(r):
            for fn in filenames:
                if fn.endswith(".db") and ("installed" in fn.lower() or "packages" in dirpath.lower()):
                    found.append(os.path.join(dirpath, fn))

print(f"Found {len(found)} WinGet tracking/portable .db files:")
for idx, db_path in enumerate(sorted(set(found))):
    print(f"  DB[{idx}]: {db_path} (size={os.path.getsize(db_path)})")
    tmp = os.path.join(os.environ["TEMP"], f"wg_copy_{os.getpid()}_{idx}.db")
    shutil.copy2(db_path, tmp)
    con = sqlite3.connect(tmp)
    try:
        cur = con.cursor()
        tables = [r[0] for r in cur.execute("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name").fetchall()]
        print(f"    Tables: {tables}")
        if "manifest" in tables and "ids" in tables:
            q = """
            SELECT m.rowid, i.id, n.name, v.version, mo.moniker
            FROM manifest m
            LEFT JOIN ids i ON m.id = i.rowid
            LEFT JOIN names n ON m.name = n.rowid
            LEFT JOIN versions v ON m.version = v.rowid
            LEFT JOIN monikers mo ON m.moniker = mo.rowid
            ORDER BY m.rowid
            """
            for row in cur.execute(q).fetchall():
                m_id = row[0]
                pcs = [r[0] for r in cur.execute("SELECT p.productcode FROM productcodes_map pm JOIN productcodes p ON pm.productcode=p.rowid WHERE pm.manifest=?", (m_id,)).fetchall()]
                ucs = [r[0] for r in cur.execute("SELECT u.upgradecode FROM upgradecodes_map um JOIN upgradecodes u ON um.upgradecode=u.rowid WHERE um.manifest=?", (m_id,)).fetchall()]
                cmds = [r[0] for r in cur.execute("SELECT c.command FROM commands_map cm JOIN commands c ON cm.command=c.rowid WHERE cm.manifest=?", (m_id,)).fetchall()]
                meta = cur.execute("SELECT metadata, value FROM manifest_metadata WHERE manifest=?", (m_id,)).fetchall()
                print(f"    MANIFEST[{m_id}]: id={row[1]} | name={row[2]} | ver={row[3]} | moniker={row[4]}")
                print(f"      productcodes={pcs} | upgradecodes={ucs} | commands={cmds} | meta={meta}")
        if "portable" in tables:
            for row in cur.execute("SELECT filepath, filetype, symlinktarget FROM portable").fetchall():
                print(f"    PORTABLE: path={row[0]} | type={row[1]} | target={row[2]}")
    finally:
        con.close()
        os.remove(tmp)
'@ | Set-Content -LiteralPath $dumpSqlitePy -Encoding UTF8

$decodeChocoPy = Join-Path $workDir "decode_choco_meta.py"
@'
import gzip, os, sys, zlib
sys.stdout.reconfigure(encoding="utf-8")

meta_root = sys.argv[1]
if not os.path.exists(meta_root):
    print("Meta root not found:", meta_root)
    sys.exit(0)

def decode_blob(raw):
    # Chocolatey often stores .registry / .files compressed with raw deflate or gzip, or plain UTF-8/UTF-16
    for mode, fn in [
        ("gzip", lambda b: gzip.decompress(b)),
        ("raw_deflate", lambda b: zlib.decompress(b, -15)),
        ("zlib", lambda b: zlib.decompress(b)),
        ("plain", lambda b: b),
    ]:
        try:
            out = fn(raw)
            for enc in ("utf-8-sig", "utf-16", "utf-8", "latin1"):
                try:
                    txt = out.decode(enc)
                    if any(k in txt for k in ("<?xml", "registry", "file", "key", "Install", "/")):
                        return mode + "/" + enc, txt
                except Exception:
                    pass
        except Exception:
            pass
    return "hex", raw[:200].hex()

for entry in sorted(os.listdir(meta_root)):
    if not any(k in entry.lower() for k in ("node", "python", "temurin", "openjdk", "golang", "go.")):
        continue
    pdir = os.path.join(meta_root, entry)
    if not os.path.isdir(pdir):
        continue
    print(f"  [.chocolatey/{entry}] files={sorted(os.listdir(pdir))}")
    for fn in sorted(os.listdir(pdir)):
        fpath = os.path.join(pdir, fn)
        if not os.path.isfile(fpath):
            continue
        raw = open(fpath, "rb").read()
        fmt, txt = decode_blob(raw)
        preview = txt.strip().replace("\r\n", "\n")
        if len(preview) > 1600:
            preview = preview[:1600] + "\n... [truncated]"
        print(f"    --- {fn} (raw_len={len(raw)}, fmt={fmt}) ---")
        for line in preview.split("\n"):
            print(f"      {line}")
'@ | Set-Content -LiteralPath $decodeChocoPy -Encoding UTF8

function Resolve-WinGetExe {
    $cmd = Get-Command winget.exe -ErrorAction SilentlyContinue
    if ($cmd) {
        $ver = & $cmd.Source --version 2>$null
        if ($LASTEXITCODE -eq 0 -and $ver) { return $cmd.Source }
    }
    $appx = Get-ChildItem "C:\Program Files\WindowsApps\Microsoft.DesktopAppInstaller_*_x64__8wekyb3d8bbwe\winget.exe" -ErrorAction SilentlyContinue |
        Sort-Object FullName | Select-Object -Last 1
    if ($appx) { return $appx.FullName }
    return $null
}

# ==============================================================================
# SECTION 0: BASELINE
# ==============================================================================
Write-Section "SECTION 0: BASELINE ON WINDOWS-LATEST"
$wgExe = Resolve-WinGetExe
Write-Host "Resolved winget.exe: $wgExe"
if ($wgExe) {
    & $wgExe --version
    & $wgExe --info
}
$chocoExe = (Get-Command choco.exe -ErrorAction SilentlyContinue).Source
Write-Host "Resolved choco.exe: $chocoExe"
if ($chocoExe) { & $chocoExe --version }

Show-RawEnv "BASELINE"
$arpBase = Get-ArpSnapshot
Write-Host "Baseline ARP Uninstall count: $($arpBase.Count)"

if ($pyExe -and $wgExe) {
    Write-Host "--- WinGet DBs BEFORE `winget list` ---"
    & $pyExe -I -B $dumpSqlitePy
    Write-Host "--- Running `winget list --accept-source-agreements` (first 25 lines) ---"
    (& $wgExe list --accept-source-agreements --disable-interactivity 2>&1 | Select-Object -First 25) | ForEach-Object { Write-Host "  $_" }
    Write-Host "--- WinGet DBs AFTER `winget list` (proving `winget list` does NOT pollute installed.db!) ---"
    & $pyExe -I -B $dumpSqlitePy
}

# Save raw HKLM & HKCU Path so we can isolate Scoop from Choco/WinGet
$regHklmEnv = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true)
$regHkcuEnv = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
$origSysPath = $regHklmEnv.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$origSysKind = $regHklmEnv.GetValueKind('Path')
$origUsrPath = $regHkcuEnv.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$origUsrKind = $regHkcuEnv.GetValueKind('Path')

# ==============================================================================
# SECTION 1: SCOOP
# ==============================================================================
Write-Section "SECTION 1: SCOOP (DEFAULT ~\scoop, SCOOP_GLOBAL, CUSTOM SCOOP, SHIMS & MULTI-VERSION RESET)"
$arpBeforeScoop = Get-ArpSnapshot

if (-not (Get-Command scoop -ErrorAction SilentlyContinue)) {
    $scoopInstaller = Join-Path $workDir "install-scoop.ps1"
    Invoke-RestMethod -Uri "https://get.scoop.sh" -OutFile $scoopInstaller
    & $scoopInstaller -RunAsAdmin
}
$env:PATH = "$env:USERPROFILE\scoop\shims;$env:PATH"
Write-Host "Scoop version:"
& scoop --version
$scoopCfg = "$env:USERPROFILE\.config\scoop\config.json"
if (Test-Path $scoopCfg) {
    Write-Host "Scoop config.json ($scoopCfg):"
    Get-Content $scoopCfg | ForEach-Object { Write-Host "  $_" }
}
Show-RawEnv "AFTER SCOOP SELF-INSTALL"

& scoop bucket add java
& scoop bucket add versions

Write-Host "--- Installing Node (nodejs-lts + nodejs), Python (python + python311), JDK (temurin21-jdk + temurin17-jdk), Go (go) via Scoop ---"
& scoop install nodejs-lts
& scoop install nodejs
& scoop install python
& scoop install python311
& scoop install temurin21-jdk
& scoop install temurin17-jdk
& scoop install go

Show-RawEnv "AFTER SCOOP RUNTIME INSTALLS"
$arpAfterScoop = Get-ArpSnapshot
Show-ArpDiff $arpBeforeScoop $arpAfterScoop "SCOOP INSTALLS"

Write-Host "--- Inspecting ~\scoop\apps\<pkg> layouts, current junctions, manifest.json & install.json ---"
$scoopRoot = "$env:USERPROFILE\scoop"
foreach ($pkg in @('nodejs-lts', 'nodejs', 'python', 'python311', 'temurin21-jdk', 'temurin17-jdk', 'go')) {
    $pkgDir = Join-Path "$scoopRoot\apps" $pkg
    Write-Host "=== Scoop Package: $pkg ($pkgDir) ==="
    if (-not (Test-Path $pkgDir)) { Write-Host "  [NOT INSTALLED]"; continue }
    Get-ChildItem -LiteralPath $pkgDir -Force | ForEach-Object {
        Write-Host "  Child: $($_.Name) | Mode=$($_.Mode) | LinkType=$($_.LinkType) | Target=$($_.Target -join ',')"
    }
    $curDir = Join-Path $pkgDir "current"
    Show-ReparseInfo $curDir
    if (Test-Path $curDir) {
        Write-Host "  Files in current (top + bin + Scripts):"
        Get-ChildItem -LiteralPath $curDir -Force | Select-Object Name, Mode, Length, LinkType, Target | ForEach-Object {
            Write-Host "    [root] $($_.Name) | Mode=$($_.Mode) | Len=$($_.Length) | Link=$($_.LinkType) -> $($_.Target -join ',')"
        }
        foreach ($sub in @('bin', 'Scripts')) {
            $sd = Join-Path $curDir $sub
            if (Test-Path $sd) {
                Get-ChildItem -LiteralPath $sd -Force | Select-Object -First 20 | ForEach-Object {
                    Write-Host "    [$sub] $($_.Name) | Mode=$($_.Mode) | Len=$($_.Length) | Link=$($_.LinkType) -> $($_.Target -join ',')"
                }
            }
        }
        foreach ($meta in @('install.json', 'manifest.json')) {
            $mp = Join-Path $curDir $meta
            if (Test-Path $mp) {
                $json = Get-Content $mp -Raw | ConvertFrom-Json
                if ($meta -eq 'install.json') {
                    Write-Host "  install.json: $($json | ConvertTo-Json -Compress)"
                } else {
                    $picked = [ordered]@{
                        version      = $json.version
                        bin          = $json.bin
                        env_add_path = $json.env_add_path
                        env_set      = $json.env_set
                        persist      = $json.persist
                    }
                    Write-Host "  manifest.json (key fields): $($picked | ConvertTo-Json -Compress -Depth 5)"
                }
            }
        }
    }
}

Write-Host "--- Inspecting ~\scoop\shims (.exe PE subsystem + .shim + .cmd + .ps1 contents) ---"
$shimsDir = "$scoopRoot\shims"
Get-ChildItem -LiteralPath $shimsDir -Force |
    Where-Object { $_.Name -match '^(node|npm|npx|corepack|python|pip|java|javac|javaw|jar|go|gofmt)(\.|3|$)' } |
    Sort-Object Name |
    ForEach-Object {
        if ($_.Extension -ieq '.exe') {
            $pe = Get-PeInfo $_.FullName
            Write-Host "  [SHIM EXE] $($_.Name) | $pe"
        } else {
            $content = (Get-Content -LiteralPath $_.FullName -Raw -ErrorAction SilentlyContinue).Trim()
            Write-Host "  [SHIM FILE] $($_.Name) ($($_.Length)B):"
            ($content -split "`r?`n") | ForEach-Object { Write-Host "      $_" }
        }
    }

Write-Host "--- Testing Scoop Multi-Version Switching (`scoop reset`) ---"
Write-Host "1) Before `scoop reset python311`: python.shim ="
Get-Content "$shimsDir\python.shim" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "    $_" }
& "$shimsDir\python.exe" --version
& scoop reset python311
Write-Host "   After `scoop reset python311`: python.shim ="
Get-Content "$shimsDir\python.shim" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "    $_" }
& "$shimsDir\python.exe" --version

Write-Host "2) Before `scoop reset temurin21-jdk`: java.shim & HKCU JAVA_HOME ="
& scoop reset temurin17-jdk
Show-RawEnv "AFTER scoop reset temurin17-jdk"
Get-Content "$shimsDir\java.shim" -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "    $_" }
& "$shimsDir\java.exe" -version 2>&1 | ForEach-Object { Write-Host "    $_" }
& scoop reset temurin21-jdk
Show-RawEnv "AFTER scoop reset temurin21-jdk"

Write-Host "3) Edge case: What happens if active reset version (python311) is uninstalled while `python` is still installed?"
& scoop uninstall python311
Write-Host "   ExitCode=$LASTEXITCODE | Test-Path python.exe shim = $(Test-Path "$shimsDir\python.exe") | Test-Path python3.exe shim = $(Test-Path "$shimsDir\python3.exe")"
if (Test-Path "$shimsDir\python.shim") {
    Get-Content "$shimsDir\python.shim" | ForEach-Object { Write-Host "    remaining python.shim: $_" }
}
& scoop reset python
Write-Host "   After `scoop reset python`: $(& "$shimsDir\python.exe" --version 2>&1)"

Write-Host "--- Testing Global Scoop (`scoop install -g` / SCOOP_GLOBAL) & Custom SCOOP env var ---"
& scoop install -g go
Show-RawEnv "AFTER scoop install -g go"
Show-ReparseInfo "C:\ProgramData\scoop\apps\go\current"
if (Test-Path "C:\ProgramData\scoop\shims\go.shim") {
    Write-Host "  Global go.shim: $(Get-Content 'C:\ProgramData\scoop\shims\go.shim' -Raw)"
}
& scoop uninstall -g go

Write-Host "--- Testing Custom SCOOP=C:\custom-scoop relocation ---"
$env:SCOOP = "C:\custom-scoop"
$customInst = Join-Path $workDir "install-scoop-custom.ps1"
Copy-Item (Join-Path $workDir "install-scoop.ps1") $customInst -Force
& powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "`$env:SCOOP='C:\custom-scoop'; & '$customInst' -RunAsAdmin; & 'C:\custom-scoop\shims\scoop.cmd' install go; Get-ChildItem 'C:\custom-scoop\apps\go' -Force | Select-Object Name,LinkType,Target | Format-List; Get-Content 'C:\custom-scoop\shims\go.shim'"
Remove-Item Env:\SCOOP -ErrorAction SilentlyContinue

# Restore clean baseline PATH before Chocolatey section
$regHklmEnv.SetValue('Path', $origSysPath, $origSysKind)
$regHkcuEnv.SetValue('Path', $origUsrPath, $origUsrKind)
$regHkcuEnv.DeleteValue('JAVA_HOME', $false)
$regHkcuEnv.DeleteValue('GOPATH', $false)

# ==============================================================================
# SECTION 2: CHOCOLATEY
# ==============================================================================
Write-Section "SECTION 2: CHOCOLATEY (PORTABLE vs OFFICIAL MSI WRAPPER, SHIMGEN, .chocolatey METADATA & META-PKG UNINSTALL)"
$env:PATH = "C:\ProgramData\chocolatey\bin;$origSysPath;$origUsrPath"
Write-Host "ChocolateyInstall = $env:ChocolateyInstall"
Write-Host "Pre-existing packages in C:\ProgramData\chocolatey\lib:"
if (Test-Path "C:\ProgramData\chocolatey\lib") {
    (Get-ChildItem "C:\ProgramData\chocolatey\lib" -Directory | Select-Object -ExpandProperty Name) -join ', ' | Write-Host
}

$arpBeforeChoco = Get-ArpSnapshot

Write-Host "--- Installing Chocolatey Portable vs MSI Wrapper packages ---"
# 1. Portable Node (zip extracted into C:\ProgramData\chocolatey\lib\nodejs.portable\tools + shimgen .exe in chocolatey\bin)
& choco install nodejs.portable -y --no-progress
Write-Host "nodejs.portable install exit=$LASTEXITCODE"

# 2. MSI-wrapped Node (nodejs-lts -> nodejs-lts.install -> C:\Program Files\nodejs)
& choco install nodejs-lts -y --force --no-progress
Write-Host "nodejs-lts install exit=$LASTEXITCODE"

# 3. Python multi-version via Chocolatey (python311 + python312)
& choco install python311 -y --force --no-progress
& choco install python312 -y --force --no-progress

# 4. JDK via Chocolatey (temurin17 -> MSI) & portable/zip OpenJDK (`openjdk` on Choco)
& choco install temurin17 -y --force --no-progress
& choco install openjdk -y --force --no-progress

# 5. Go via Chocolatey (`golang`)
& choco install golang -y --force --no-progress

Show-RawEnv "AFTER CHOCOLATEY INSTALLS"
$arpAfterChoco = Get-ArpSnapshot
Show-ArpDiff $arpBeforeChoco $arpAfterChoco "CHOCOLATEY INSTALLS"

Write-Host "--- Inspecting C:\ProgramData\chocolatey\lib\<pkg> contents (.nuspec, chocolateyInstall.ps1, .ignore, tools) ---"
Get-ChildItem "C:\ProgramData\chocolatey\lib" -Directory |
    Where-Object { $_.Name -match '^(node|python|temurin|openjdk|golang)' } |
    Sort-Object Name |
    ForEach-Object {
        Write-Host "=== Choco lib/$($_.Name) ==="
        Get-ChildItem $_.FullName -Recurse -Depth 2 -Force | ForEach-Object {
            $rel = $_.FullName.Substring("C:\ProgramData\chocolatey\lib\".Length)
            Write-Host "  $rel | Mode=$($_.Mode) | Len=$($_.Length)"
        }
        $instPs1 = Join-Path $_.FullName "tools\chocolateyInstall.ps1"
        if (Test-Path $instPs1) {
            Write-Host "  [chocolateyInstall.ps1]:"
            (Get-Content $instPs1 | Select-Object -First 35) | ForEach-Object { Write-Host "    $_" }
        }
    }

Write-Host "--- Inspecting C:\ProgramData\chocolatey\bin shims & `--shimgen-noop` output ---"
Get-ChildItem "C:\ProgramData\chocolatey\bin" -Force |
    Where-Object { $_.Name -match '^(node|npm|npx|python|pip|py|java|javac|javaw|go|gofmt)' } |
    Sort-Object Name |
    ForEach-Object {
        $pe = Get-PeInfo $_.FullName
        Write-Host "  [CHOCO BIN] $($_.Name) | $pe"
        if ($_.Extension -ieq '.exe') {
            $noop = & $_.FullName --shimgen-noop 2>&1
            ($noop | Select-Object -First 8) | ForEach-Object { Write-Host "      shimgen-noop: $_" }
        }
    }

Write-Host "--- Decoding C:\ProgramData\chocolatey\.chocolatey\<pkg.ver>\ (.registry / .files / .arguments) ---"
if ($pyExe) {
    & $pyExe -I -B $decodeChocoPy "C:\ProgramData\chocolatey\.chocolatey"
}

Write-Host "--- Testing Chocolatey Meta-Package Uninstall Trap (`nodejs-lts` vs `nodejs-lts.install` / `-x`) ---"
Write-Host "Before `choco uninstall nodejs-lts -y`: C:\Program Files\nodejs\node.exe exists = $(Test-Path 'C:\Program Files\nodejs\node.exe')"
& choco uninstall nodejs-lts -y --no-progress
Write-Host "AFTER `choco uninstall nodejs-lts -y` (without -x): C:\Program Files\nodejs\node.exe STILL EXISTS = $(Test-Path 'C:\Program Files\nodejs\node.exe') | lib\nodejs-lts.install exists = $(Test-Path 'C:\ProgramData\chocolatey\lib\nodejs-lts.install')"
& choco uninstall nodejs-lts.install -y --no-progress
Write-Host "AFTER `choco uninstall nodejs-lts.install -y`: C:\Program Files\nodejs\node.exe exists = $(Test-Path 'C:\Program Files\nodejs\node.exe')"

# Clean up Chocolatey test packages before WinGet section so Section 3 starts clean
& choco uninstall nodejs.portable python311 python312 temurin17 openjdk golang golang.install -y --no-progress 2>&1 | Out-Null

# ==============================================================================
# SECTION 3: WINGET
# ==============================================================================
Write-Section "SECTION 3: WINGET (MANUAL MSI vs WINGET MSI/BURN vs WINGET PORTABLE USER/MACHINE, SQLITE installed.db & UNINSTALL)"
if (-not $wgExe) {
    Write-Error "winget.exe could not be located on runner!"
    exit 1
}

Write-Host "--- Step 3A: Control test — Manual `msiexec /i` install vs WinGet `installed.db` ---"
$manualMsi = Join-Path $workDir "node-v20.18.3-x64.msi"
Invoke-WebRequest -Uri "https://nodejs.org/dist/v20.18.3/node-v20.18.3-x64.msi" -OutFile $manualMsi -UseBasicParsing
$arpBeforeManual = Get-ArpSnapshot
Start-Process -FilePath "msiexec.exe" -ArgumentList "/i `"$manualMsi`" /qn /norestart" -Wait -NoNewWindow
$arpAfterManual = Get-ArpSnapshot
Show-ArpDiff $arpBeforeManual $arpAfterManual "MANUAL MSIEXEC NODE v20.18.3"
Write-Host "Checking WinGet `installed.db` after manual MSI install + `winget list`:"
& $wgExe list --id OpenJS.NodeJS.LTS --accept-source-agreements --disable-interactivity
if ($pyExe) { & $pyExe -I -B $dumpSqlitePy }
Start-Process -FilePath "msiexec.exe" -ArgumentList "/x `"$manualMsi`" /qn /norestart" -Wait -NoNewWindow
Write-Host "Manual Node MSI uninstalled: C:\Program Files\nodejs\node.exe exists = $(Test-Path 'C:\Program Files\nodejs\node.exe')"

Write-Host "--- Step 3B: Install Node, Python (user + machine + PythonInstallManager), JDK (17 + 21), Go, and Portable packages via `winget` ---"
$arpBeforeWg = Get-ArpSnapshot

& $wgExe install --id OpenJS.NodeJS.LTS --exact --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget OpenJS.NodeJS.LTS exit=$LASTEXITCODE"

& $wgExe install --id Python.Python.3.10 --exact --scope user --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget Python.Python.3.10 (scope=user) exit=$LASTEXITCODE"

& $wgExe install --id Python.Python.3.13 --exact --scope machine --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget Python.Python.3.13 (scope=machine) exit=$LASTEXITCODE"

& $wgExe install --id Python.PythonInstallManager --exact --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget Python.PythonInstallManager exit=$LASTEXITCODE"

& $wgExe install --id EclipseAdoptium.Temurin.21.JDK --exact --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget EclipseAdoptium.Temurin.21.JDK exit=$LASTEXITCODE"

& $wgExe install --id EclipseAdoptium.Temurin.17.JDK --exact --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget EclipseAdoptium.Temurin.17.JDK exit=$LASTEXITCODE"

& $wgExe install --id GoLang.Go --exact --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget GoLang.Go exit=$LASTEXITCODE"

# Portable packages via WinGet: user scope vs machine scope
& $wgExe install --id Schniz.fnm --exact --scope user --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget Schniz.fnm (portable, scope=user) exit=$LASTEXITCODE"

& $wgExe install --id BurntSushi.ripgrep.MSVC --exact --scope machine --silent --accept-package-agreements --accept-source-agreements --disable-interactivity
Write-Host "winget BurntSushi.ripgrep.MSVC (portable, scope=machine) exit=$LASTEXITCODE"

Show-RawEnv "AFTER WINGET INSTALLS"
$arpAfterWg = Get-ArpSnapshot
Show-ArpDiff $arpBeforeWg $arpAfterWg "WINGET INSTALLS"

Write-Host "--- Inspecting WinGet Portable Directories & Symlinks (User & Machine Scope) ---"
foreach ($wgDir in @(
    "$env:LOCALAPPDATA\Microsoft\WinGet\Links",
    "$env:LOCALAPPDATA\Microsoft\WinGet\Packages",
    "C:\Program Files\WinGet\Links",
    "C:\Program Files\WinGet\Packages",
    "$env:LOCALAPPDATA\Python\bin"
)) {
    Write-Host "Directory [$wgDir] exists=$(Test-Path $wgDir)"
    if (Test-Path $wgDir) {
        Get-ChildItem -LiteralPath $wgDir -Recurse -Depth 2 -Force | ForEach-Object {
            Write-Host "  $($_.FullName) | Mode=$($_.Mode) | Len=$($_.Length) | LinkType=$($_.LinkType) | Target=$($_.Target -join ',')"
            if ($_.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
                Show-ReparseInfo $_.FullName
            }
        }
    }
}

Write-Host "--- Full SQLite Dump of WinGet `installed.db` and Portable `.db` after WinGet Installs ---"
if ($pyExe) {
    & $pyExe -I -B $dumpSqlitePy
}

Write-Host "--- Step 3C: Testing WinGet Uninstall Precision & Native Uninstaller Interaction ---"
Write-Host "1) Uninstall Temurin 17 via `winget uninstall --id EclipseAdoptium.Temurin.17.JDK --exact --silent --accept-source-agreements --disable-interactivity`:"
& $wgExe uninstall --id EclipseAdoptium.Temurin.17.JDK --exact --silent --accept-source-agreements --disable-interactivity
Write-Host "   ExitCode=$LASTEXITCODE"

Write-Host "2) Uninstall portable package via `--product-code`:"
$fnmKey = ($arpAfterWg.Keys | Where-Object { $_ -like '*Schniz.fnm*' } | Select-Object -First 1)
if ($fnmKey) {
    $fnmProdCode = ($fnmKey -split '\|', 2)[1]
    Write-Host "   Uninstalling portable product-code: $fnmProdCode"
    & $wgExe uninstall --product-code $fnmProdCode --silent --accept-source-agreements --disable-interactivity
    Write-Host "   ExitCode=$LASTEXITCODE | Links\fnm.exe exists = $(Test-Path "$env:LOCALAPPDATA\Microsoft\WinGet\Links\fnm.exe")"
}

Write-Host "3) What happens to `installed.db` when a WinGet-installed MSI (Temurin 21) is removed via native `msiexec /x {GUID} /qn` instead of `winget uninstall`?"
$tem21Key = ($arpAfterWg.Keys | Where-Object { $arpAfterWg[$_]['DisplayName'] -like '*Temurin*21*' } | Select-Object -First 1)
if ($tem21Key) {
    $tem21Guid = ($tem21Key -split '\|', 2)[1]
    Write-Host "   Running native `msiexec.exe /x $tem21Guid /qn /norestart`..."
    Start-Process -FilePath "msiexec.exe" -ArgumentList "/x `"$tem21Guid`" /qn /norestart" -Wait -NoNewWindow
    Write-Host "   installed.db IMMEDIATELY after native msiexec /x:"
    if ($pyExe) { & $pyExe -I -B $dumpSqlitePy }
    & $wgExe list --id EclipseAdoptium.Temurin.21.JDK --accept-source-agreements --disable-interactivity
    Write-Host "   installed.db AFTER `winget list`:"
    if ($pyExe) { & $pyExe -I -B $dumpSqlitePy }
}

Write-Section "PROBE-MGR-SYS COMPLETE"
