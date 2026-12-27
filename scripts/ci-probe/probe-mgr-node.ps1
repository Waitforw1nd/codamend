#Requires -Version 5.1
<#
.SYNOPSIS
  codamend Windows 第一步查证第 2 项（A 组）：nvm-windows、fnm、Volta、mise 实测探测脚本。
  安全门禁：仅允许在 GitHub Actions 一次性环境（GITHUB_ACTIONS=true 或 CODAMEND_DISPOSABLE=1）中运行！
#>

if ($env:GITHUB_ACTIONS -ne 'true' -and $env:CODAMEND_DISPOSABLE -ne '1') {
    Write-Error "REFUSING TO RUN: This destructive probe script may ONLY run inside a disposable CI VM (GITHUB_ACTIONS=true)!"
    exit 1
}

$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

Write-Host "=================================================================="
Write-Host "CODAMEND PROBE: nvm-windows, fnm, Volta, mise on Windows"
Write-Host "Timestamp: $(Get-Date -Format 'o')"
Write-Host "=================================================================="

# ------------------------------------------------------------------
# Win32 ReparseTag + Hardlink + FinalPath helper via Add-Type
# ------------------------------------------------------------------
Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class WinFsProbe {
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFileW(
        string lpFileName, uint dwDesiredAccess, uint dwShareMode,
        IntPtr lpSecurityAttributes, uint dwCreationDisposition,
        uint dwFlagsAndAttributes, IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool DeviceIoControl(
        SafeFileHandle hDevice, uint dwIoControlCode,
        IntPtr lpInBuffer, uint nInBufferSize,
        byte[] lpOutBuffer, uint nOutBufferSize,
        out uint lpBytesReturned, IntPtr lpOverlapped);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern uint GetFinalPathNameByHandleW(
        SafeFileHandle hFile, StringBuilder lpszFilePath, uint cchFilePath, uint dwFlags);

    [StructLayout(LayoutKind.Sequential)]
    public struct BY_HANDLE_FILE_INFORMATION {
        public uint FileAttributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME CreationTime;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastAccessTime;
        public System.Runtime.InteropServices.ComTypes.FILETIME LastWriteTime;
        public uint VolumeSerialNumber;
        public uint FileSizeHigh;
        public uint FileSizeLow;
        public uint NumberOfLinks;
        public uint FileIndexHigh;
        public uint FileIndexLow;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandle(
        SafeFileHandle hFile, out BY_HANDLE_FILE_INFORMATION lpFileInformation);

    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000;
    private const uint FSCTL_GET_REPARSE_POINT = 0x000900A8;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_SHARE_ALL = 7;

    public static string Inspect(string path) {
        if (!File.Exists(path) && !Directory.Exists(path)) {
            return "NOT_FOUND: " + path;
        }
        var sb = new StringBuilder();
        FileAttributes attrs = File.GetAttributes(path);
        sb.AppendFormat("Attrs=[{0}]", attrs);

        using (var hRaw = CreateFileW(path, 0, FILE_SHARE_ALL, IntPtr.Zero, OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, IntPtr.Zero)) {
            if (!hRaw.IsInvalid) {
                BY_HANDLE_FILE_INFORMATION info;
                if (GetFileInformationByHandle(hRaw, out info)) {
                    ulong size = ((ulong)info.FileSizeHigh << 32) | info.FileSizeLow;
                    ulong idx = ((ulong)info.FileIndexHigh << 32) | info.FileIndexLow;
                    sb.AppendFormat(" Links={0} Size={1} FileId=0x{2:X16}", info.NumberOfLinks, size, idx);
                }
                if ((attrs & FileAttributes.ReparsePoint) != 0) {
                    byte[] buf = new byte[16384];
                    uint ret;
                    if (DeviceIoControl(hRaw, FSCTL_GET_REPARSE_POINT, IntPtr.Zero, 0, buf, (uint)buf.Length, out ret, IntPtr.Zero) && ret >= 8) {
                        uint tag = BitConverter.ToUInt32(buf, 0);
                        string tagName = tag == 0xA0000003 ? "IO_REPARSE_TAG_MOUNT_POINT(Junction)"
                                       : tag == 0xA000000C ? "IO_REPARSE_TAG_SYMLINK"
                                       : tag == 0x8000001B ? "IO_REPARSE_TAG_APPEXECLINK"
                                       : string.Format("0x{0:X8}", tag);
                        sb.AppendFormat(" ReparseTag={0}(0x{1:X8})", tagName, tag);
                        if (tag == 0xA0000003 && ret >= 16) {
                            ushort subOff = BitConverter.ToUInt16(buf, 8);
                            ushort subLen = BitConverter.ToUInt16(buf, 10);
                            ushort prtOff = BitConverter.ToUInt16(buf, 12);
                            ushort prtLen = BitConverter.ToUInt16(buf, 14);
                            string sub = Encoding.Unicode.GetString(buf, 16 + subOff, subLen);
                            string prt = Encoding.Unicode.GetString(buf, 16 + prtOff, prtLen);
                            sb.AppendFormat(" SubName=\"{0}\" PrintName=\"{1}\"", sub, prt);
                        } else if (tag == 0xA000000C && ret >= 20) {
                            ushort subOff = BitConverter.ToUInt16(buf, 8);
                            ushort subLen = BitConverter.ToUInt16(buf, 10);
                            ushort prtOff = BitConverter.ToUInt16(buf, 12);
                            ushort prtLen = BitConverter.ToUInt16(buf, 14);
                            uint flags = BitConverter.ToUInt32(buf, 16);
                            string sub = Encoding.Unicode.GetString(buf, 20 + subOff, subLen);
                            string prt = Encoding.Unicode.GetString(buf, 20 + prtOff, prtLen);
                            sb.AppendFormat(" Flags={0}({1}) SubName=\"{2}\" PrintName=\"{3}\"",
                                flags, (flags & 1) != 0 ? "RELATIVE" : "ABSOLUTE", sub, prt);
                        }
                    }
                }
            }
        }

        using (var hTarget = CreateFileW(path, 0, FILE_SHARE_ALL, IntPtr.Zero, OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS, IntPtr.Zero)) {
            if (!hTarget.IsInvalid) {
                var pbuf = new StringBuilder(1024);
                uint len = GetFinalPathNameByHandleW(hTarget, pbuf, (uint)pbuf.Capacity, 0);
                if (len > 0 && len < pbuf.Capacity) {
                    sb.AppendFormat(" FinalPath=\"{0}\"", pbuf.ToString());
                }
            } else {
                sb.AppendFormat(" FinalPath=<BROKEN_TARGET err={0}>", Marshal.GetLastWin32Error());
            }
        }
        return sb.ToString();
    }
}
"@

function Show-Section([string]$Title) {
    Write-Host ""
    Write-Host "##################################################################"
    Write-Host "### $Title"
    Write-Host "##################################################################"
}

function Show-RegEnv([string]$Label) {
    Write-Host "--- [RegEnv Snapshot: $Label] ---"
    foreach ($pair in @(
        @{ Name = 'HKLM_ENV'; Hive = [Microsoft.Win32.Registry]::LocalMachine; Sub = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment' },
        @{ Name = 'HKCU_ENV'; Hive = [Microsoft.Win32.Registry]::CurrentUser; Sub = 'Environment' }
    )) {
        $k = $pair.Hive.OpenSubKey($pair.Sub, $false)
        if ($null -eq $k) {
            Write-Host "$($pair.Name): <missing>"
            continue
        }
        foreach ($vn in ($k.GetValueNames() | Sort-Object)) {
            if ($vn -match '^(Path|PATHEXT|NVM|FNM|VOLTA|MISE|NODE|XDG)') {
                $kind = $k.GetValueKind($vn)
                $raw = $k.GetValue($vn, '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                Write-Host "$($pair.Name) [$kind] $vn = $raw"
            }
        }
        $k.Close()
    }
}

function Show-UninstallEntries([string]$Pattern) {
    Write-Host "--- [Uninstall Entries matching '$Pattern'] ---"
    $paths = @(
        'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*'
    )
    foreach ($p in $paths) {
        Get-ItemProperty $p -ErrorAction SilentlyContinue |
            Where-Object { $_.DisplayName -match $Pattern -or $_.PSChildName -match $Pattern } |
            ForEach-Object {
                Write-Host ("HiveKey={0} | KeyName={1} | DisplayName={2} | Version={3} | InstallLocation={4} | UninstallString={5} | QuietUninstallString={6}" -f `
                    $_.PSParentPath, $_.PSChildName, $_.DisplayName, $_.DisplayVersion, $_.InstallLocation, $_.UninstallString, $_.QuietUninstallString)
            }
    }
}

function Show-DirLayout([string]$Root, [int]$MaxDepth = 3) {
    Write-Host "--- [DirLayout: $Root (depth<=$MaxDepth)] ---"
    if (-not (Test-Path -LiteralPath $Root)) {
        Write-Host "  <NOT FOUND: $Root>"
        return
    }
    Write-Host "  [ROOT] $Root -> $([WinFsProbe]::Inspect($Root))"
    $rootFull = (Get-Item -LiteralPath $Root -Force).FullName.TrimEnd('\')
    Get-ChildItem -LiteralPath $Root -Force -Recurse -Depth $MaxDepth -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -notmatch '\\(node_modules\\npm\\(node_modules|docs|man)|Lib\\|libs\\|tcl\\|Doc\\|src\\|pkg\\|test\\|api\\|jmods\\|legal\\|man\\)' } |
        ForEach-Object {
            $rel = $_.FullName.Substring($rootFull.Length).TrimStart('\')
            $parts = $rel.Split('\')
            if ($parts.Count -le $MaxDepth) {
                if (($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $_.Name -match '^(node|npm|npx|corepack|cowsay|python|python3|pythonw|pip|pip3|java|javac|javaw|go|gofmt|volta|volta-shim|fnm|nvm|mise|settings\.txt|platform\.json|config\.toml|release|VERSION|node_version\.h|patchlevel\.h|npmrc)(\.exe|\.cmd|\.ps1|\.bat|\.json)?$') {
                    Write-Host "  $rel -> $([WinFsProbe]::Inspect($_.FullName))"
                } else {
                    $t = if ($_.PSIsContainer) { '[D]' } else { '[F]' }
                    Write-Host "  $t $rel"
                }
            }
        }
}

function Show-ExeIdentity([string]$Label, [string]$ExePath) {
    if (-not (Test-Path -LiteralPath $ExePath)) {
        Write-Host "  [ExeIdentity $Label] NOT FOUND: $ExePath"
        return
    }
    $fvi = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($ExePath)
    $bytes = [System.IO.File]::ReadAllBytes($ExePath)
    $ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
    $markIdx = $ascii.IndexOf("nodejs.org/download/release/v")
    $markVal = if ($markIdx -ge 0) { $ascii.Substring($markIdx, [Math]::Min(45, $ascii.Length - $markIdx)) } else { "<none>" }
    Write-Host ("  [ExeIdentity {0}] Path={1} | Size={2} | ProductName='{3}' | OriginalFilename='{4}' | FileDescription='{5}' | ProductVersion='{6}' | ReleaseUrlMark='{7}'" -f `
        $Label, $ExePath, $bytes.Length, $fvi.ProductName, $fvi.OriginalFilename, $fvi.FileDescription, $fvi.ProductVersion, $markVal)
}

function Get-GitHubLatestTag([string]$Repo) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    try {
        $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repo/releases/latest")
        $req.AllowAutoRedirect = $false
        $req.UserAgent = "codamend-probe"
        $resp = $req.GetResponse()
        $loc = $resp.Headers["Location"]
        $resp.Close()
        if ($loc -match '/tag/([^/?#]+)$') {
            return $Matches[1]
        }
    } catch [System.Net.WebException] {
        if ($_.Exception.Response) {
            $loc = $_.Exception.Response.Headers["Location"]
            if ($loc -match '/tag/([^/?#]+)$') { return $Matches[1] }
        }
        Write-Host "Redirect lookup failed for ${Repo}: $_"
    } catch {
        Write-Host "Redirect lookup failed for ${Repo}: $_"
    }
    return $null
}

function Refresh-SessionPath {
    $m = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $false).GetValue('Path', '')
    $uKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
    $u = if ($uKey) { $uKey.GetValue('Path', '') } else { '' }
    $env:PATH = "$m;$u"
}

# ==================================================================
# SECTION 0: BASELINE & NON-ADMIN USER SETUP
# ==================================================================
Show-Section "0. BASELINE ENVIRONMENT & DEVELOPER MODE & STANDARD USER"
Write-Host "OS: $([Environment]::OSVersion.VersionString)"
$cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
Write-Host "ProductName=$($cv.ProductName) CurrentBuild=$($cv.CurrentBuild) UBR=$($cv.UBR)"
Write-Host "CurrentUser: $(whoami)"
whoami /priv | Out-String | Write-Host

$unlockKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock'
$origDevMode = $null
if (Test-Path $unlockKey) {
    $origDevMode = (Get-ItemProperty $unlockKey -ErrorAction SilentlyContinue).AllowDevelopmentWithoutDevLicense
}
Write-Host "Initial AllowDevelopmentWithoutDevLicense = $origDevMode"

Show-RegEnv "BASELINE"

foreach ($prof in @($PROFILE.AllUsersAllHosts, $PROFILE.AllUsersCurrentHost, $PROFILE.CurrentUserAllHosts, $PROFILE.CurrentUserCurrentHost)) {
    Write-Host "Profile [$prof] exists=$(Test-Path $prof)"
}

# Create a non-admin standard user to test privilege requirements!
$stdUser = "cmstdnode"
$stdPass = "CmProbe#2026!Node"
net user $stdUser $stdPass /add /y | Out-Host
$secPass = ConvertTo-SecureString $stdPass -AsPlainText -Force
$stdCred = New-Object System.Management.Automation.PSCredential("$env:COMPUTERNAME\$stdUser", $secPass)
Start-Service seclogon -ErrorAction SilentlyContinue

function Invoke-AsStdUser([string]$ScriptText, [int]$DevMode = 0) {
    if (-not (Test-Path $unlockKey)) { New-Item -Path $unlockKey -Force | Out-Null }
    Set-ItemProperty -Path $unlockKey -Name AllowDevelopmentWithoutDevLicense -Value $DevMode -Type DWord
    $tmpDir = "C:\Temp\cmprobe-public"
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    icacls $tmpDir /grant "*S-1-5-32-545:(OI)(CI)F" /T /Q | Out-Null
    $psFile = Join-Path $tmpDir ("run-" + [Guid]::NewGuid().ToString("N") + ".ps1")
    $outFile = "$psFile.out.txt"
    $errFile = "$psFile.err.txt"
    Set-Content -Path $psFile -Value $ScriptText -Encoding UTF8
    try {
        $p = Start-Process -FilePath "powershell.exe" `
            -ArgumentList @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $psFile) `
            -Credential $stdCred -LoadUserProfile -Wait -PassThru `
            -WorkingDirectory $tmpDir `
            -RedirectStandardOutput $outFile -RedirectStandardError $errFile
        Write-Host "  [StdUser DevMode=$DevMode ExitCode=$($p.ExitCode)]"
        if (Test-Path $outFile) { Write-Host "  STDOUT:`n$(Get-Content $outFile -Raw)" }
        if (Test-Path $errFile) {
            $e = Get-Content $errFile -Raw
            if ($e) { Write-Host "  STDERR:`n$e" }
        }
    } catch {
        Write-Host "  [StdUser invocation error: $_]"
    } finally {
        if ($null -ne $origDevMode) {
            Set-ItemProperty -Path $unlockKey -Name AllowDevelopmentWithoutDevLicense -Value $origDevMode -Type DWord
        }
    }
}

Write-Host "--- Verifying Standard User privileges (DevMode=0) ---"
Invoke-AsStdUser -DevMode 0 -ScriptText @'
Write-Host "User=$(whoami)"
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Write-Host "IsAdmin=$isAdmin"
whoami /priv
'@

$workDir = "C:\Temp\codamend-mgr-probe"
New-Item -ItemType Directory -Path $workDir -Force | Out-Null

# Temporarily move pre-installed C:\Program Files\nodejs out of the way so installers don't collide
$ghaNode = "C:\Program Files\nodejs"
$ghaNodeBak = "C:\Program Files\nodejs.gha-orig"
if (Test-Path $ghaNode) {
    Write-Host "Temporarily moving pre-existing $ghaNode -> $ghaNodeBak"
    Move-Item -Path $ghaNode -Destination $ghaNodeBak -Force
}
$origHklmPath = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $false).GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$origHkcuPath = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false).GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)

# ==================================================================
# SECTION 1: nvm-windows (coreybutler/nvm-windows)
# ==================================================================
Show-Section "1. nvm-windows"
$nvmTag = Get-GitHubLatestTag "coreybutler/nvm-windows"
Write-Host "Latest nvm-windows tag: $nvmTag"
$nvmSetup = Join-Path $workDir "nvm-setup.exe"
Invoke-WebRequest -Uri "https://github.com/coreybutler/nvm-windows/releases/latest/download/nvm-setup.exe" -OutFile $nvmSetup -UseBasicParsing
Write-Host "Downloaded nvm-setup.exe ($((Get-Item $nvmSetup).Length) bytes), running /VERYSILENT..."
$p = Start-Process -FilePath $nvmSetup -ArgumentList @("/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART") -Wait -PassThru
Write-Host "nvm-setup.exe exit code: $($p.ExitCode)"

Show-RegEnv "AFTER nvm-setup.exe"
Show-UninstallEntries "NVM|Node"

$nvmHome = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false).GetValue('NVM_HOME', '')
$nvmSymlink = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false).GetValue('NVM_SYMLINK', '')
if (-not $nvmHome) {
    $nvmHome = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $false).GetValue('NVM_HOME', '')
}
if (-not $nvmSymlink) {
    $nvmSymlink = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $false).GetValue('NVM_SYMLINK', '')
}
$env:NVM_HOME = $nvmHome
$env:NVM_SYMLINK = $nvmSymlink
Refresh-SessionPath

Write-Host "Resolved NVM_HOME=$nvmHome | NVM_SYMLINK=$nvmSymlink"
$nvmExe = Join-Path $nvmHome "nvm.exe"
Write-Host "--- settings.txt ---"
if (Test-Path "$nvmHome\settings.txt") {
    Get-Content "$nvmHome\settings.txt" | ForEach-Object { Write-Host "  $_" }
}
& $nvmExe version | Out-Host

Write-Host "--- Installing Node 20.18.0 and 22.14.0 via nvm-windows ---"
& $nvmExe install 20.18.0 | Out-Host
& $nvmExe install 22.14.0 | Out-Host
& $nvmExe list | Out-Host

Show-DirLayout $nvmHome 3
Write-Host "--- Checking include/node and node_modules/npm/npmrc in nvm-windows v20.18.0 ---"
Show-ExeIdentity "nvm-windows node.exe" "$nvmHome\v20.18.0\node.exe"
Write-Host "include/node exists: $(Test-Path "$nvmHome\v20.18.0\include\node")"
Write-Host "alias dir exists in NVM_HOME: $(Test-Path "$nvmHome\alias")"
Write-Host "nodevars.bat exists: $(Test-Path "$nvmHome\v20.18.0\nodevars.bat")"
if (Test-Path "$nvmHome\v20.18.0\node_modules\npm\npmrc") {
    Write-Host "v20.18.0\node_modules\npm\npmrc content:"
    Get-Content "$nvmHome\v20.18.0\node_modules\npm\npmrc" | ForEach-Object { Write-Host "  $_" }
}

Write-Host "--- Switching to 20.18.0 via nvm use 20.18.0 ---"
& $nvmExe use 20.18.0 | Out-Host
Write-Host "NVM_SYMLINK inspect: $([WinFsProbe]::Inspect($nvmSymlink))"
& "$nvmSymlink\node.exe" -v | Out-Host
& "$nvmSymlink\npm.cmd" -v | Out-Host
Write-Host "npm prefix under nvm-windows: $(& "$nvmSymlink\npm.cmd" config get prefix)"
Write-Host "npm root -g under nvm-windows: $(& "$nvmSymlink\npm.cmd" root -g)"

Write-Host "--- Installing global package cowsay under nvm-windows 20.18.0 ---"
& "$nvmSymlink\npm.cmd" install -g cowsay --no-fund --no-audit | Out-Host
Write-Host "cowsay in v20.18.0: $([WinFsProbe]::Inspect("$nvmHome\v20.18.0\cowsay.cmd"))"
Write-Host "cowsay in APPDATA\npm: $([WinFsProbe]::Inspect("$env:APPDATA\npm\cowsay.cmd"))"

Write-Host "--- Switching to 22.14.0 via nvm use 22.14.0 ---"
& $nvmExe use 22.14.0 | Out-Host
Write-Host "NVM_SYMLINK inspect after switch: $([WinFsProbe]::Inspect($nvmSymlink))"
Write-Host "cowsay in v22.14.0 exists: $(Test-Path "$nvmHome\v22.14.0\cowsay.cmd")"
Write-Host "cowsay via NVM_SYMLINK exists: $(Test-Path "$nvmSymlink\cowsay.cmd")"

Write-Host "--- Checking PowerShell Profiles & Command Processor AutoRun after nvm-windows ---"
foreach ($prof in @($PROFILE.AllUsersAllHosts, $PROFILE.CurrentUserAllHosts, $PROFILE.CurrentUserCurrentHost)) {
    Write-Host "Profile [$prof] exists=$(Test-Path $prof)"
}
Get-ItemProperty 'HKCU:\Software\Microsoft\Command Processor' -ErrorAction SilentlyContinue | Out-Host

Write-Host "--- Testing nvm-windows relocation to D:\ (or C:\MovedDisk) ---"
$altDrive = if (Test-Path "D:\") { "D:" } else { "C:\MovedDisk" }
$movedNvm = "$altDrive\custom-nvm"
$movedSym = "$altDrive\custom-nodejs"
New-Item -ItemType Directory -Path $movedNvm -Force | Out-Null
Copy-Item "$nvmHome\nvm.exe" "$movedNvm\nvm.exe" -Force
Copy-Item "$nvmHome\elevate.cmd" "$movedNvm\elevate.cmd" -ErrorAction SilentlyContinue
Copy-Item "$nvmHome\elevate.vbs" "$movedNvm\elevate.vbs" -ErrorAction SilentlyContinue
Set-Content -Path "$movedNvm\settings.txt" -Value "root: $movedNvm`r`npath: $movedSym`r`narch: 64`r`nproxy: none" -Encoding ASCII
$oldNvmHome = $env:NVM_HOME
$oldNvmSym = $env:NVM_SYMLINK
$env:NVM_HOME = $movedNvm
$env:NVM_SYMLINK = $movedSym
& "$movedNvm\nvm.exe" root | Out-Host
& "$movedNvm\nvm.exe" install 20.18.0 | Out-Host
& "$movedNvm\nvm.exe" use 20.18.0 | Out-Host
Write-Host "Moved NVM_SYMLINK inspect: $([WinFsProbe]::Inspect($movedSym))"
Write-Host "Moved node.exe inspect: $([WinFsProbe]::Inspect("$movedNvm\v20.18.0\node.exe"))"
$env:NVM_HOME = $oldNvmHome
$env:NVM_SYMLINK = $oldNvmSym

Write-Host "--- Testing nvm use as Standard Non-Admin User (DevMode=0 vs DevMode=1) ---"
# Give standard user its own writable nvm copy so ACL on directory is not the blocker, only symlink privilege!
$stdNvmDir = "C:\Temp\cmprobe-public\std-nvm"
$stdSymDir = "C:\Temp\cmprobe-public\std-nodejs"
New-Item -ItemType Directory -Path $stdNvmDir -Force | Out-Null
Copy-Item "$nvmHome\nvm.exe" "$stdNvmDir\nvm.exe" -Force
# Note: remove elevate.cmd/vbs so it doesn't pop interactive UAC dialog and hang! Let's check both presence and non-interactive behavior:
Write-Host "Files in official NVM_HOME (checking elevate.cmd / elevate.vbs):"
Get-ChildItem $nvmHome | Select-Object Name,Length | Format-Table -AutoSize | Out-Host
if (Test-Path "$nvmHome\elevate.cmd") {
    Write-Host "elevate.cmd content:`n$(Get-Content "$nvmHome\elevate.cmd" -Raw)"
}
if (Test-Path "$nvmHome\elevate.vbs") {
    Write-Host "elevate.vbs content:`n$(Get-Content "$nvmHome\elevate.vbs" -Raw)"
}
New-Item -ItemType Directory -Path "$stdNvmDir\v20.18.0" -Force | Out-Null
Copy-Item "$nvmHome\v20.18.0\node.exe" "$stdNvmDir\v20.18.0\node.exe" -Force
Set-Content -Path "$stdNvmDir\settings.txt" -Value "root: $stdNvmDir`r`npath: $stdSymDir`r`narch: 64`r`nproxy: none" -Encoding ASCII
icacls "C:\Temp\cmprobe-public" /grant "*S-1-5-32-545:(OI)(CI)F" /T /Q | Out-Null

# Replace elevate.cmd with a non-blocking echo script so we see EXACTLY whether nvm.exe invokes elevate.cmd when symlink creation fails!
Set-Content -Path "$stdNvmDir\elevate.cmd" -Value "@echo [INTERCEPTED_ELEVATE_CMD] args=%*`r`n@exit /b 1" -Encoding ASCII

Invoke-AsStdUser -DevMode 0 -ScriptText @"
`$env:NVM_HOME = '$stdNvmDir'
`$env:NVM_SYMLINK = '$stdSymDir'
& '$stdNvmDir\nvm.exe' use 20.18.0
Write-Host "nvm use exit=`$LASTEXITCODE exists=`$(Test-Path '$stdSymDir')"
"@

Invoke-AsStdUser -DevMode 1 -ScriptText @"
`$env:NVM_HOME = '$stdNvmDir'
`$env:NVM_SYMLINK = '$stdSymDir'
& '$stdNvmDir\nvm.exe' use 20.18.0
Write-Host "nvm use exit=`$LASTEXITCODE exists=`$(Test-Path '$stdSymDir')"
"@
if (Test-Path $stdSymDir) {
    Write-Host "StdUser DevMode=1 created stdSymDir: $([WinFsProbe]::Inspect($stdSymDir))"
}

Write-Host "--- Testing nvm off / nvm on & nvm uninstall 20.18.0 ---"
& $nvmExe off | Out-Host
Write-Host "After 'nvm off': NVM_SYMLINK exists=$(Test-Path $nvmSymlink)"
& $nvmExe on | Out-Host
Write-Host "After 'nvm on': NVM_SYMLINK inspect=$([WinFsProbe]::Inspect($nvmSymlink))"
& $nvmExe uninstall 20.18.0 | Out-Host
Write-Host "nvm uninstall exit code: $LASTEXITCODE | v20.18.0 still exists: $(Test-Path "$nvmHome\v20.18.0")"
& $nvmExe list | Out-Host

# Reset registry PATH to baseline before testing fnm so tools don't interfere
[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true).SetValue('Path', $origHklmPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true).SetValue('Path', $origHkcuPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
Remove-Item Env:\NVM_HOME -ErrorAction SilentlyContinue
Remove-Item Env:\NVM_SYMLINK -ErrorAction SilentlyContinue
Refresh-SessionPath

# ==================================================================
# SECTION 2: fnm (Schniz/fnm)
# ==================================================================
Show-Section "2. fnm"
winget install -e --id Schniz.fnm --accept-source-agreements --accept-package-agreements --silent | Out-Host
Refresh-SessionPath
$fnmCmd = Get-Command fnm -ErrorAction SilentlyContinue
if (-not $fnmCmd) {
    $fnmSearch = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet" -Recurse -Filter "fnm.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($fnmSearch) {
        $fnmExe = $fnmSearch.FullName
    } else {
        $fnmZip = Join-Path $workDir "fnm-windows.zip"
        Invoke-WebRequest -Uri "https://github.com/Schniz/fnm/releases/latest/download/fnm-windows.zip" -OutFile $fnmZip -UseBasicParsing
        Expand-Archive -Path $fnmZip -DestinationPath "$workDir\fnm-bin" -Force
        $fnmExe = "$workDir\fnm-bin\fnm.exe"
    }
} else {
    $fnmExe = $fnmCmd.Source
}
Write-Host "fnmExe = $fnmExe -> $([WinFsProbe]::Inspect($fnmExe))"
& $fnmExe --version | Out-Host

Show-RegEnv "AFTER fnm install"
Show-UninstallEntries "fnm|Schniz"

Write-Host "--- fnm env outputs (with FNM_DIR unset!) ---"
Write-Host "[PowerShell]:"
& $fnmExe env --shell powershell | Out-Host
Write-Host "[PowerShell --use-on-cd]:"
& $fnmExe env --use-on-cd --shell powershell | Out-Host
Write-Host "[CMD]:"
& $fnmExe env --shell cmd | Out-Host
Write-Host "[Bash]:"
& $fnmExe env --shell bash | Out-Host

Write-Host "--- Installing Node 20.18.0 and 22.14.0 via fnm ---"
& $fnmExe install 20.18.0 | Out-Host
foreach ($cand in @("$env:APPDATA\fnm", "$env:LOCALAPPDATA\fnm", "$env:USERPROFILE\.fnm", "$env:USERPROFILE\.local\share\fnm")) {
    if (Test-Path $cand) {
        Write-Host "Right after first 'fnm install 20.18.0' (before explicit fnm default): [$cand\aliases] exists=$(Test-Path "$cand\aliases") | [aliases\default] exists=$(Test-Path "$cand\aliases\default")"
    }
}
& $fnmExe install 22.14.0 | Out-Host
& $fnmExe default 20.18.0 | Out-Host
& $fnmExe list | Out-Host

# Determine actual default FNM_DIR from fnm env output
$fnmEnvLines = & $fnmExe env --shell powershell
Write-Host "--- Checking candidate default FNM_DIR locations ---"
foreach ($cand in @("$env:APPDATA\fnm", "$env:LOCALAPPDATA\fnm", "$env:USERPROFILE\.fnm", "$env:USERPROFILE\.local\share\fnm")) {
    Write-Host "Candidate [$cand] exists=$(Test-Path $cand)"
    if (Test-Path $cand) { $actualFnmDir = $cand }
}
Write-Host "Actual default FNM_DIR = $actualFnmDir"
Show-DirLayout $actualFnmDir 4

Write-Host "--- Inspecting fnm aliases\default and installation layout ---"
Write-Host "aliases\default: $([WinFsProbe]::Inspect("$actualFnmDir\aliases\default"))"
Write-Host "installation\bin exists: $(Test-Path "$actualFnmDir\node-versions\v20.18.0\installation\bin")"
Write-Host "installation\node.exe exists: $(Test-Path "$actualFnmDir\node-versions\v20.18.0\installation\node.exe")"
Write-Host "installation\include\node exists: $(Test-Path "$actualFnmDir\node-versions\v20.18.0\installation\include\node")"
if (Test-Path "$actualFnmDir\node-versions\v20.18.0\installation\node_modules\npm\npmrc") {
    Write-Host "fnm node_modules\npm\npmrc:"
    Get-Content "$actualFnmDir\node-versions\v20.18.0\installation\node_modules\npm\npmrc" | ForEach-Object { Write-Host "  $_" }
}

Write-Host "--- Testing fnm multishell session switching & global npm i -g in isolated PowerShell child ---"
powershell.exe -NoProfile -Command @"
`$fnm = '$fnmExe'
& `$fnm env --shell powershell | Out-String | Invoke-Expression
Write-Host "1. Initial session:"
Write-Host "   FNM_DIR=`$env:FNM_DIR"
Write-Host "   FNM_MULTISHELL_PATH=`$env:FNM_MULTISHELL_PATH"
`$gi = Get-Item -LiteralPath `$env:FNM_MULTISHELL_PATH -Force -ErrorAction SilentlyContinue
Write-Host "   Initial LinkType=`$(`$gi.LinkType) Target=`$(`$gi.Target)"
cmd /c fsutil reparsepoint query "`$env:FNM_MULTISHELL_PATH" | Select-String "Reparse Tag|Substitute Name|Print Name" | ForEach-Object { Write-Host "   `$_" }
Write-Host "   node -v: `$(node -v)"
Write-Host "   npm prefix: `$(npm config get prefix)"
npm install -g cowsay --no-fund --no-audit | Out-Host
Write-Host "   where.exe cowsay: `$(where.exe cowsay 2>&1)"

& `$fnm use 20.18.0 | Out-Host
Write-Host "2. After 'fnm use 20.18.0' (same as default!):"
`$gi2 = Get-Item -LiteralPath `$env:FNM_MULTISHELL_PATH -Force -ErrorAction SilentlyContinue
Write-Host "   LinkType=`$(`$gi2.LinkType) Target=`$(`$gi2.Target)"
cmd /c fsutil reparsepoint query "`$env:FNM_MULTISHELL_PATH" | Select-String "Reparse Tag|Substitute Name|Print Name" | ForEach-Object { Write-Host "   `$_" }

& `$fnm use 22.14.0 | Out-Host
Write-Host "3. After 'fnm use 22.14.0':"
`$gi3 = Get-Item -LiteralPath `$env:FNM_MULTISHELL_PATH -Force -ErrorAction SilentlyContinue
Write-Host "   LinkType=`$(`$gi3.LinkType) Target=`$(`$gi3.Target)"
Write-Host "   node -v: `$(node -v)"
Write-Host "   cowsay in 22.14.0 installation: `$(Test-Path "`$env:FNM_MULTISHELL_PATH\cowsay.cmd")"

& `$fnm use system | Out-Host
Write-Host "4. After 'fnm use system':"
Write-Host "   Exists=`$(Test-Path -LiteralPath `$env:FNM_MULTISHELL_PATH)"
`$gi4 = Get-Item -LiteralPath `$env:FNM_MULTISHELL_PATH -Force -ErrorAction SilentlyContinue
if (`$gi4) {
    Write-Host "   Attrs=`$(`$gi4.Attributes) LinkType=`$(`$gi4.LinkType) Target=`$(`$gi4.Target)"
    Get-ChildItem -LiteralPath `$env:FNM_MULTISHELL_PATH -Force -ErrorAction SilentlyContinue | ForEach-Object { Write-Host "   child: `$(`$_.Name)" }
    cmd /c fsutil reparsepoint query "`$env:FNM_MULTISHELL_PATH" 2>&1 | Select-String "Reparse Tag|Substitute Name|Print Name|not a reparse" | ForEach-Object { Write-Host "   `$_" }
}
"@ | Out-Host

Write-Host "--- Checking cowsay locations after fnm npm i -g ---"
Write-Host "In FNM v20.18.0 installation: $([WinFsProbe]::Inspect("$actualFnmDir\node-versions\v20.18.0\installation\cowsay.cmd"))"
Write-Host "In APPDATA\npm: $([WinFsProbe]::Inspect("$env:APPDATA\npm\cowsay.cmd"))"

Write-Host "--- Testing FNM_DIR relocation & XDG_DATA_HOME behavior ---"
powershell.exe -NoProfile -Command @"
`$env:XDG_DATA_HOME = '$altDrive\test-xdg'
& '$fnmExe' env --shell powershell | Select-String 'FNM_DIR' | ForEach-Object { Write-Host "With XDG_DATA_HOME only: `$_" }
`$env:FNM_DIR = '$altDrive\custom-fnm'
& '$fnmExe' env --shell powershell | Select-String 'FNM_DIR' | ForEach-Object { Write-Host "With FNM_DIR set: `$_" }
"@ | Out-Host

Write-Host "--- Testing fnm env + default + use as Standard Non-Admin User (DevMode=0) ---"
$publicFnmExe = "C:\Temp\cmprobe-public\fnm.exe"
Copy-Item $fnmExe $publicFnmExe -Force
Invoke-AsStdUser -DevMode 0 -ScriptText @"
`$env:FNM_DIR = 'C:\Temp\cmprobe-public\std-fnm'
New-Item -ItemType Directory -Path "`$env:FNM_DIR\node-versions\v20.18.0\installation" -Force | Out-Null
Copy-Item '$actualFnmDir\node-versions\v20.18.0\installation\node.exe' "`$env:FNM_DIR\node-versions\v20.18.0\installation\node.exe" -Force
& '$publicFnmExe' env --shell powershell | Out-String | Invoke-Expression
& '$publicFnmExe' default 20.18.0
Write-Host "fnm default exit=`$LASTEXITCODE"
& '$publicFnmExe' use 20.18.0
Write-Host "fnm use exit=`$LASTEXITCODE node=`$(node -v)"
Write-Host "MULTISHELL=`$env:FNM_MULTISHELL_PATH"
"@
$stdFnmAlias = "C:\Temp\cmprobe-public\std-fnm\aliases\default"
Write-Host "StdUser fnm aliases\default inspect: $([WinFsProbe]::Inspect($stdFnmAlias))"

Write-Host "--- Testing fnm uninstall 20.18.0 ---"
& $fnmExe uninstall 20.18.0 | Out-Host
Write-Host "fnm uninstall exit=$LASTEXITCODE | v20.18.0 exists=$(Test-Path "$actualFnmDir\node-versions\v20.18.0")"
& $fnmExe list | Out-Host

# Reset registry PATH before Volta
[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true).SetValue('Path', $origHklmPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true).SetValue('Path', $origHkcuPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
Refresh-SessionPath

# ==================================================================
# SECTION 3: Volta (volta-cli/volta)
# ==================================================================
Show-Section "3. Volta"
$voltaTag = Get-GitHubLatestTag "volta-cli/volta"
Write-Host "Latest Volta tag: $voltaTag"
$voltaVer = if ($voltaTag) { $voltaTag.TrimStart('v') } else { "2.0.2" }
$voltaMsi = Join-Path $workDir "volta-$voltaVer-windows-x86_64.msi"
Invoke-WebRequest -Uri "https://github.com/volta-cli/volta/releases/download/v$voltaVer/volta-$voltaVer-windows-x86_64.msi" -OutFile $voltaMsi -UseBasicParsing
Write-Host "Downloaded Volta MSI ($((Get-Item $voltaMsi).Length) bytes), installing via msiexec /qn..."
$p = Start-Process -FilePath "msiexec.exe" -ArgumentList @("/i", $voltaMsi, "/qn", "/norestart") -Wait -PassThru
Write-Host "Volta msiexec exit code: $($p.ExitCode)"

Show-RegEnv "AFTER Volta MSI"
Show-UninstallEntries "Volta"
Refresh-SessionPath

foreach ($vd in @("C:\Program Files\Volta", "$env:LOCALAPPDATA\Volta", "$env:APPDATA\Volta", "$env:USERPROFILE\.volta")) {
    Write-Host "Volta dir check [$vd] exists=$(Test-Path $vd)"
}

$voltaExe = if (Test-Path "C:\Program Files\Volta\volta.exe") { "C:\Program Files\Volta\volta.exe" } else { (Get-Command volta).Source }
& $voltaExe --version | Out-Host

Write-Host "--- Inspecting C:\Program Files\Volta binaries & hashes ---"
if (Test-Path "C:\Program Files\Volta") {
    Get-ChildItem "C:\Program Files\Volta" -Force | ForEach-Object {
        $hash = if (-not $_.PSIsContainer) { (Get-FileHash $_.FullName -Algorithm SHA256).Hash.Substring(0, 16) } else { "DIR" }
        Write-Host "  PF\Volta\$($_.Name) SHA256=$hash $([WinFsProbe]::Inspect($_.FullName))"
    }
}

Write-Host "--- Installing Node 20.18.0 and 22.14.0 via Volta ---"
& $voltaExe install node@20.18.0 | Out-Host
& $voltaExe install node@22.14.0 | Out-Host
& $voltaExe list all --format plain | Out-Host

$voltaHome = "$env:LOCALAPPDATA\Volta"
Show-DirLayout $voltaHome 5

Write-Host "--- Inspecting Volta\bin shims & hashes vs volta-shim.exe ---"
Show-ExeIdentity "PF Volta\volta-shim.exe" "C:\Program Files\Volta\volta-shim.exe"
Show-ExeIdentity "PF Volta\node.exe" "C:\Program Files\Volta\node.exe"
Show-ExeIdentity "Volta\bin\node.exe" "$voltaHome\bin\node.exe"
Show-ExeIdentity "Volta image node.exe" "$voltaHome\tools\image\node\20.18.0\node.exe"
if (Test-Path "$voltaHome\bin") {
    Get-ChildItem "$voltaHome\bin" -Force | ForEach-Object {
        $hash = if (-not $_.PSIsContainer) { (Get-FileHash $_.FullName -Algorithm SHA256).Hash.Substring(0, 16) } else { "DIR" }
        Write-Host "  Volta\bin\$($_.Name) SHA256=$hash $([WinFsProbe]::Inspect($_.FullName))"
    }
}

Write-Host "--- Checking Volta Node image layout & platform.json ---"
if (Test-Path "$voltaHome\tools\user\platform.json") {
    Write-Host "platform.json:`n$(Get-Content "$voltaHome\tools\user\platform.json" -Raw)"
}
Get-ChildItem "$voltaHome\tools\image\node" -Recurse -Depth 2 -Force -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "  image/node: $($_.FullName)"
}

Write-Host "--- Testing global package install (npm i -g cowsay) under Volta ---"
& "$voltaHome\bin\npm.exe" install -g cowsay --no-fund --no-audit | Out-Host
Show-DirLayout "$voltaHome\bin" 2
Show-DirLayout "$voltaHome\tools\user" 3
Show-DirLayout "$voltaHome\tools\image\packages" 3
if (Test-Path "$voltaHome\bin\cowsay.cmd") {
    Write-Host "Volta\bin\cowsay.cmd content:`n$(Get-Content "$voltaHome\bin\cowsay.cmd" -Raw)"
}
if (Test-Path "$voltaHome\bin\cowsay") {
    Write-Host "Volta\bin\cowsay content:`n$(Get-Content "$voltaHome\bin\cowsay" -Raw)"
}

Write-Host "--- Testing Volta global switch, project pin, and volta run ---"
& $voltaExe install node@20.18.0 | Out-Host
Write-Host "After volta install node@20.18.0 -> platform.json: $(Get-Content "$voltaHome\tools\user\platform.json" -Raw)"
Write-Host "node -v: $(& "$voltaHome\bin\node.exe" -v)"

$pinProj = Join-Path $workDir "volta-proj"
New-Item -ItemType Directory -Path $pinProj -Force | Out-Null
Set-Content -Path "$pinProj\package.json" -Value '{"name":"vtest","version":"1.0.0"}' -Encoding UTF8
Push-Location $pinProj
& $voltaExe pin node@22.14.0 | Out-Host
Write-Host "Pinned package.json:`n$(Get-Content "$pinProj\package.json" -Raw)"
Write-Host "node -v inside pinned project: $(& "$voltaHome\bin\node.exe" -v)"
& $voltaExe run --node 20.18.0 node -e "console.log('volta-run:', process.version, 'VOLTA_HOME=', process.env.VOLTA_HOME, 'PATH_HEAD=', process.env.PATH.split(';').slice(0,4))" | Out-Host
Pop-Location

Write-Host "--- Testing VOLTA_HOME relocation to $altDrive\custom-volta ---"
powershell.exe -NoProfile -Command @"
`$env:VOLTA_HOME = '$altDrive\custom-volta'
& '$voltaExe' install node@20.18.0 | Out-Host
Get-ChildItem '$altDrive\custom-volta' -Force | ForEach-Object { Write-Host "  custom-volta: `$(`$_.FullName)" }
"@ | Out-Host

Write-Host "--- Testing Volta as Standard Non-Admin User (DevMode=0) ---"
Invoke-AsStdUser -DevMode 0 -ScriptText @"
`$env:VOLTA_HOME = 'C:\Temp\cmprobe-public\std-volta'
`$env:PATH = "C:\Temp\cmprobe-public\std-volta\bin;C:\Program Files\Volta;`$env:PATH"
& 'C:\Program Files\Volta\volta.exe' install node@20.18.0
Write-Host "volta install node exit=`$LASTEXITCODE"
& 'C:\Program Files\Volta\volta.exe' install cowsay
Write-Host "volta install cowsay exit=`$LASTEXITCODE"
Get-ChildItem "C:\Temp\cmprobe-public\std-volta\bin" -Force -ErrorAction SilentlyContinue | Select-Object Name,Length,LinkType,Target | Format-Table -AutoSize
"@

Write-Host "--- Testing Volta uninstall commands ---"
& $voltaExe uninstall cowsay 2>&1 | Out-Host
Write-Host "volta uninstall cowsay exit=$LASTEXITCODE"
& $voltaExe uninstall node 2>&1 | Out-Host
Write-Host "volta uninstall node exit=$LASTEXITCODE"
& $voltaExe uninstall node@20.18.0 2>&1 | Out-Host
Write-Host "volta uninstall node@20.18.0 exit=$LASTEXITCODE"

# Reset registry PATH before mise
[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager\Environment', $true).SetValue('Path', $origHklmPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
[Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true).SetValue('Path', $origHkcuPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
Remove-Item Env:\VOLTA_HOME -ErrorAction SilentlyContinue
Refresh-SessionPath

# ==================================================================
# SECTION 4: mise (jdx/mise)
# ==================================================================
Show-Section "4. mise"
winget install -e --id jdx.mise --accept-source-agreements --accept-package-agreements --silent | Out-Host
Refresh-SessionPath
$miseCmd = Get-Command mise -ErrorAction SilentlyContinue
if (-not $miseCmd) {
    $miseSearch = Get-ChildItem "$env:LOCALAPPDATA\Programs","$env:PROGRAMFILES","$env:LOCALAPPDATA\Microsoft\WinGet" -Recurse -Filter "mise.exe" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($miseSearch) {
        $miseExe = $miseSearch.FullName
    } else {
        $miseTag = Get-GitHubLatestTag "jdx/mise"
        $miseZip = Join-Path $workDir "mise.zip"
        Invoke-WebRequest -Uri "https://github.com/jdx/mise/releases/download/$miseTag/mise-$miseTag-windows-x64.zip" -OutFile $miseZip -UseBasicParsing
        Expand-Archive -Path $miseZip -DestinationPath "$workDir\mise-bin" -Force
        $miseExe = (Get-ChildItem "$workDir\mise-bin" -Recurse -Filter "mise.exe" | Select-Object -First 1).FullName
    }
} else {
    $miseExe = $miseCmd.Source
}
Write-Host "miseExe = $miseExe -> $([WinFsProbe]::Inspect($miseExe))"

Show-RegEnv "AFTER mise install"
Show-UninstallEntries "mise|jdx"

Write-Host "--- mise version & mise doctor ---"
& $miseExe --version | Out-Host
& $miseExe doctor | Out-Host

Write-Host "--- Installing Node (20.18.0, 22.14.0), Python (3.12.8), Go (1.23.6), Java (temurin-21) via mise ---"
& $miseExe install node@20.18.0 node@22.14.0 | Out-Host
& $miseExe install python@3.12.8 | Out-Host
& $miseExe install go@1.23.6 | Out-Host
& $miseExe install java@temurin-21 | Out-Host
& $miseExe use -g node@22.14.0 python@3.12.8 go@1.23.6 java@temurin-21 | Out-Host
& $miseExe ls | Out-Host

Write-Host "--- Checking all mise directories & config.toml locations ---"
foreach ($mc in @(
    "$env:USERPROFILE\.config\mise\config.toml",
    "$env:APPDATA\mise\config.toml",
    "$env:LOCALAPPDATA\mise\config.toml",
    "$env:USERPROFILE\.local\share\mise"
)) {
    Write-Host "Check [$mc] exists=$(Test-Path $mc)"
    if ((Test-Path $mc) -and -not (Get-Item $mc).PSIsContainer) {
        Write-Host "Content of ${mc}:`n$(Get-Content $mc -Raw)"
    }
}

$miseDataDir = "$env:LOCALAPPDATA\mise"
if (-not (Test-Path "$miseDataDir\installs")) {
    if (Test-Path "$env:USERPROFILE\.local\share\mise\installs") {
        $miseDataDir = "$env:USERPROFILE\.local\share\mise"
    }
}
Write-Host "miseDataDir = $miseDataDir"
Show-DirLayout $miseDataDir 2
Show-DirLayout "$miseDataDir\installs\node" 3
Show-DirLayout "$miseDataDir\installs\python" 3
Show-DirLayout "$miseDataDir\installs\go" 4
Show-DirLayout "$miseDataDir\installs\java" 4

Write-Host "--- Testing mise link on Windows ---"
& $miseExe link node@linked-22 "$miseDataDir\installs\node\22.14.0" | Out-Host
Write-Host "mise link node@linked-22 inspect: $([WinFsProbe]::Inspect("$miseDataDir\installs\node\linked-22"))"
& $miseExe uninstall node@linked-22 | Out-Host

Write-Host "--- Detailed inspection of mise\shims ---"
Show-ExeIdentity "mise.exe" $miseExe
if (Test-Path "$miseDataDir\shims\node.exe") { Show-ExeIdentity "mise\shims\node.exe" "$miseDataDir\shims\node.exe" }
if (Test-Path "$miseDataDir\shims") {
    Get-ChildItem "$miseDataDir\shims" -Force | Select-Object -First 30 | ForEach-Object {
        $hash = if (-not $_.PSIsContainer) { (Get-FileHash $_.FullName -Algorithm SHA256).Hash.Substring(0, 16) } else { "DIR" }
        Write-Host "  shims\$($_.Name) SHA256=$hash $([WinFsProbe]::Inspect($_.FullName))"
        if ($_.Extension -in @('.cmd', '.bat', '.ps1', '') -and $_.Length -lt 4096) {
            Write-Host "    TEXT: $((Get-Content $_.FullName -Raw) -replace "`r?`n", ' | ')"
        }
    }
}

Write-Host "--- Testing npm i -g cowsay under mise node@20.18.0 ---"
& $miseExe exec node@20.18.0 -- npm config get prefix | Out-Host
& $miseExe exec node@20.18.0 -- npm install -g cowsay --no-fund --no-audit | Out-Host
& $miseExe reshim | Out-Host
Write-Host "cowsay in mise node 20.18.0: $([WinFsProbe]::Inspect("$miseDataDir\installs\node\20.18.0\cowsay.cmd"))"
Write-Host "cowsay in mise\shims:"
Get-ChildItem "$miseDataDir\shims" -Filter "cowsay*" -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "  $($_.Name) -> $([WinFsProbe]::Inspect($_.FullName))"
}

Write-Host "--- mise activate pwsh output & mise shell session test ---"
Write-Host "[mise activate pwsh]:"
& $miseExe activate pwsh | Out-Host
powershell.exe -NoProfile -Command @"
& '$miseExe' activate pwsh | Out-String | Invoke-Expression
Write-Host "Activated global node: `$(node -v)"
mise shell node@20.18.0
Write-Host "After 'mise shell node@20.18.0':"
Write-Host "  MISE_NODE_VERSION=`$env:MISE_NODE_VERSION"
Write-Host "  PATH_HEAD=`$((`$env:PATH -split ';')[0..3] -join ';')"
Write-Host "  node -v: `$(node -v)"
"@ | Out-Host

Write-Host "--- Testing MISE_DATA_DIR / MISE_CONFIG_DIR / XDG relocation ---"
powershell.exe -NoProfile -Command @"
`$env:XDG_DATA_HOME = '$altDrive\test-xdg-data'
`$env:XDG_CONFIG_HOME = '$altDrive\test-xdg-cfg'
& '$miseExe' doctor | Select-String 'data:|config:|shims:|cache:' | ForEach-Object { Write-Host "With XDG_*: `$_" }
`$env:MISE_DATA_DIR = '$altDrive\custom-mise\data'
`$env:MISE_CONFIG_DIR = '$altDrive\custom-mise\config'
`$env:MISE_CACHE_DIR = '$altDrive\custom-mise\cache'
& '$miseExe' doctor | Select-String 'data:|config:|shims:|cache:' | ForEach-Object { Write-Host "With MISE_*: `$_" }
"@ | Out-Host

Write-Host "--- Testing mise as Standard Non-Admin User (DevMode=0) ---"
$publicMise = "C:\Temp\cmprobe-public\mise.exe"
Copy-Item $miseExe $publicMise -Force
Invoke-AsStdUser -DevMode 0 -ScriptText @"
`$env:MISE_DATA_DIR = 'C:\Temp\cmprobe-public\std-mise\data'
`$env:MISE_CONFIG_DIR = 'C:\Temp\cmprobe-public\std-mise\config'
`$env:MISE_CACHE_DIR = 'C:\Temp\cmprobe-public\std-mise\cache'
& '$publicMise' install node@20.18.0
Write-Host "mise install exit=`$LASTEXITCODE"
& '$publicMise' use -g node@20.18.0
Write-Host "mise use -g exit=`$LASTEXITCODE"
"@
Show-DirLayout "C:\Temp\cmprobe-public\std-mise\data\installs\node" 2

Write-Host "--- Testing mise uninstall node@20.18.0 ---"
& $miseExe uninstall node@20.18.0 | Out-Host
Write-Host "mise uninstall exit=$LASTEXITCODE | 20.18.0 exists=$(Test-Path "$miseDataDir\installs\node\20.18.0") | 20 alias exists=$(Test-Path "$miseDataDir\installs\node\20")"
& $miseExe ls | Out-Host

# Restore pre-installed Node just in case
if (Test-Path $ghaNodeBak) {
    if (Test-Path $ghaNode) { Remove-Item $ghaNode -Force -Recurse -ErrorAction SilentlyContinue }
    Move-Item -Path $ghaNodeBak -Destination $ghaNode -Force -ErrorAction SilentlyContinue
}

Write-Host "=================================================================="
Write-Host "CODAMEND PROBE COMPLETED SUCCESSFULLY"
Write-Host "=================================================================="
