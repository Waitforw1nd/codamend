# Windows 环境变量查证脚本（仅限 GitHub Actions windows-latest 一次性环境运行）
$ErrorActionPreference = 'Continue'

if ($env:GITHUB_ACTIONS -ne 'true' -or (Test-Path 'e:\codamend\Cargo.toml')) {
    [Console]::Error.WriteLine('拒绝运行：此脚本会修改注册表环境变量并调用 setx，只能在 GitHub Actions 一次性虚拟机中运行！')
    exit 1
}

Write-Output "=== [0] OS & Image Info ==="
Write-Output "OS: $([System.Environment]::OSVersion.VersionString)"
Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' | Select-Object ProductName, DisplayVersion, CurrentBuild, UBR | Format-List

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class WinEnvProbe {
    public static readonly UIntPtr HKEY_LOCAL_MACHINE = (UIntPtr)0x80000002;
    public static readonly UIntPtr HKEY_CURRENT_USER  = (UIntPtr)0x80000001;
    public const uint KEY_READ = 0x20019;
    public const uint KEY_WRITE = 0x20006;
    public const uint KEY_ALL_ACCESS = 0xF003F;
    public const uint REG_SZ = 1;
    public const uint REG_EXPAND_SZ = 2;
    public const uint TOKEN_QUERY = 0x0008;
    public const uint TOKEN_DUPLICATE = 0x0002;

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    public static extern int RegOpenKeyExW(UIntPtr hKey, string subKey, uint options, uint samDesired, out UIntPtr phkResult);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    public static extern int RegQueryValueExW(UIntPtr hKey, string lpValueName, IntPtr lpReserved, out uint lpType, byte[] lpData, ref uint lpcbData);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    public static extern int RegSetValueExW(UIntPtr hKey, string lpValueName, uint Reserved, uint dwType, byte[] lpData, uint cbData);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    public static extern int RegDeleteValueW(UIntPtr hKey, string lpValueName);

    [DllImport("advapi32.dll")]
    public static extern int RegCloseKey(UIntPtr hKey);

    [DllImport("advapi32.dll", SetLastError = true)]
    public static extern bool OpenProcessToken(IntPtr ProcessHandle, uint DesiredAccess, out IntPtr TokenHandle);

    [DllImport("kernel32.dll")]
    public static extern IntPtr GetCurrentProcess();

    [DllImport("kernel32.dll")]
    public static extern bool CloseHandle(IntPtr hObject);

    [DllImport("userenv.dll", SetLastError = true)]
    public static extern bool CreateEnvironmentBlock(out IntPtr lpEnvironment, IntPtr hToken, bool bInherit);

    [DllImport("userenv.dll", SetLastError = true)]
    public static extern bool DestroyEnvironmentBlock(IntPtr lpEnvironment);

    public static void SetRaw(bool machine, string subKey, string name, uint regType, string val) {
        UIntPtr root = machine ? HKEY_LOCAL_MACHINE : HKEY_CURRENT_USER;
        UIntPtr hk;
        int rc = RegOpenKeyExW(root, subKey, 0, KEY_WRITE | KEY_READ, out hk);
        if (rc != 0) throw new Exception("RegOpenKeyExW failed: " + rc);
        try {
            byte[] bytes = Encoding.Unicode.GetBytes(val + "\0");
            rc = RegSetValueExW(hk, name, 0, regType, bytes, (uint)bytes.Length);
            if (rc != 0) throw new Exception("RegSetValueExW failed: " + rc);
        } finally {
            RegCloseKey(hk);
        }
    }

    public static void DelVal(bool machine, string subKey, string name) {
        UIntPtr root = machine ? HKEY_LOCAL_MACHINE : HKEY_CURRENT_USER;
        UIntPtr hk;
        if (RegOpenKeyExW(root, subKey, 0, KEY_WRITE, out hk) == 0) {
            RegDeleteValueW(hk, name);
            RegCloseKey(hk);
        }
    }

    public static string QueryRawInfo(bool machine, string subKey, string name) {
        UIntPtr root = machine ? HKEY_LOCAL_MACHINE : HKEY_CURRENT_USER;
        UIntPtr hk;
        int rc = RegOpenKeyExW(root, subKey, 0, KEY_READ, out hk);
        if (rc != 0) return "OPEN_ERR=" + rc;
        try {
            uint t = 0;
            uint cb = 0;
            rc = RegQueryValueExW(hk, name, IntPtr.Zero, out t, null, ref cb);
            if (rc != 0) return "QUERY_ERR=" + rc;
            byte[] buf = new byte[cb];
            rc = RegQueryValueExW(hk, name, IntPtr.Zero, out t, buf, ref cb);
            if (rc != 0) return "QUERY2_ERR=" + rc;
            int u16len = (int)cb / 2;
            int trailingNuls = 0;
            for (int i = u16len - 1; i >= 0; i--) {
                if (buf[i * 2] == 0 && buf[i * 2 + 1] == 0) trailingNuls++;
                else break;
            }
            string s = Encoding.Unicode.GetString(buf, 0, Math.Max(0, (u16len - trailingNuls) * 2));
            return string.Format("type={0} cbData={1} chars={2} trailingNuls={3} head=[{4}]",
                t == 1 ? "REG_SZ(1)" : (t == 2 ? "REG_EXPAND_SZ(2)" : t.ToString()),
                cb, s.Length, trailingNuls, s.Length > 120 ? s.Substring(0, 120) + "..." : s);
        } finally {
            RegCloseKey(hk);
        }
    }

    public static List<KeyValuePair<string, string>> BuildEnvBlock(bool includeUser) {
        IntPtr tok = IntPtr.Zero;
        if (includeUser) {
            if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_DUPLICATE, out tok)) {
                throw new Exception("OpenProcessToken failed: " + Marshal.GetLastWin32Error());
            }
        }
        IntPtr env = IntPtr.Zero;
        try {
            if (!CreateEnvironmentBlock(out env, tok, false)) {
                throw new Exception("CreateEnvironmentBlock failed: " + Marshal.GetLastWin32Error());
            }
            var list = new List<KeyValuePair<string, string>>();
            IntPtr p = env;
            while (true) {
                string entry = Marshal.PtrToStringUni(p);
                if (string.IsNullOrEmpty(entry)) break;
                int eq = entry.IndexOf('=');
                if (eq > 0) {
                    list.Add(new KeyValuePair<string, string>(entry.Substring(0, eq), entry.Substring(eq + 1)));
                }
                p = IntPtr.Add(p, (entry.Length + 1) * 2);
            }
            return list;
        } finally {
            if (env != IntPtr.Zero) DestroyEnvironmentBlock(env);
            if (tok != IntPtr.Zero) CloseHandle(tok);
        }
    }

    public static string FindEntry(List<KeyValuePair<string, string>> block, string key) {
        foreach (var kv in block) {
            if (string.Equals(kv.Key, key, StringComparison.OrdinalIgnoreCase)) {
                return string.Format("exactKey=[{0}] len={1} val=[{2}]", kv.Key, kv.Value.Length, kv.Value);
            }
        }
        return "<NOT_FOUND>";
    }
}
"@

$sysSub = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
$usrSub = 'Environment'
$bakDir = Join-Path $env:RUNNER_TEMP 'coda-env-bak'
New-Item -ItemType Directory -Force -Path $bakDir | Out-Null
$sysBak = Join-Path $bakDir 'hklm.reg'
$usrBak = Join-Path $bakDir 'hkcu.reg'
& reg.exe export "HKLM\$sysSub" $sysBak /y | Out-Null
& reg.exe export "HKCU\$usrSub" $usrBak /y | Out-Null

try {
    Write-Output "`n=== [1] CreateEnvironmentBlock: REG_SZ vs REG_EXPAND_SZ & Cross-Scope Expansion ==="
    # 1a: System var referenced by User REG_EXPAND_SZ vs User REG_SZ
    [WinEnvProbe]::SetRaw($true,  $sysSub, 'CODA_SYS_BASE', 1, 'C:\CodaSysBase')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'CODA_USR_EXPAND', 2, '%CODA_SYS_BASE%\bin;%SystemRoot%\system32')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'CODA_USR_REGSZ',  1, '%CODA_SYS_BASE%\bin;%SystemRoot%\system32')
    # 1b: Reverse cross-scope: System REG_EXPAND_SZ referencing User-only variable!
    [WinEnvProbe]::SetRaw($false, $usrSub, 'CODA_ONLY_IN_USER', 1, 'C:\OnlyInUserJdk')
    [WinEnvProbe]::SetRaw($true,  $sysSub, 'CODA_SYS_REF_USR',  2, '%CODA_ONLY_IN_USER%\bin')
    # 1c: Alphabetical & type order inside HKCU: AAA referencing ZZZ
    [WinEnvProbe]::SetRaw($false, $usrSub, 'AAA_REF_SZ',  2, '%ZZZ_TARGET_SZ%\sub')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'ZZZ_TARGET_SZ', 1, 'C:\ZzzSz')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'AAA_REF_EXP', 2, '%ZZZ_TARGET_EXP%\sub')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'ZZZ_TARGET_EXP', 2, '%SystemRoot%\ZzzExp')

    $blk = [WinEnvProbe]::BuildEnvBlock($true)
    foreach ($k in 'CODA_SYS_BASE','CODA_USR_EXPAND','CODA_USR_REGSZ','CODA_ONLY_IN_USER','CODA_SYS_REF_USR','AAA_REF_SZ','AAA_REF_EXP') {
        Write-Output "$k => $([WinEnvProbe]::FindEntry($blk, $k))"
    }

    Write-Output "`n=== [2] Merge Rules: Path vs PATH, PATHEXT, JAVA_HOME, PSModulePath, LibPath ==="
    # Test Path written as REG_SZ in User vs REG_EXPAND_SZ in System, and uppercase PATH in User vs Path in System
    [WinEnvProbe]::DelVal($false, $usrSub, 'Path')
    [WinEnvProbe]::DelVal($false, $usrSub, 'PATH')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'PATH', 1, '%USERPROFILE%\unexpanded_regsz_dir;C:\UserLiteralDir')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'PATHEXT', 1, '.PY;.RB')
    [WinEnvProbe]::SetRaw($true,  $sysSub, 'CODA_MERGE_VAR', 1, 'FromSystem')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'coda_merge_var', 1, 'FromUserLowerName')
    [WinEnvProbe]::SetRaw($true,  $sysSub, 'LibPath', 1, 'C:\SysLib')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'LibPath', 1, 'C:\UsrLib')
    [WinEnvProbe]::SetRaw($true,  $sysSub, 'Os2LibPath', 1, 'C:\SysOs2')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'Os2LibPath', 1, 'C:\UsrOs2')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'PSModulePath', 1, 'C:\UsrPsMod')

    $blk2 = [WinEnvProbe]::BuildEnvBlock($true)
    foreach ($k in 'Path','PATHEXT','CODA_MERGE_VAR','LibPath','Os2LibPath','PSModulePath') {
        Write-Output "$k => $([WinEnvProbe]::FindEntry($blk2, $k))"
    }

    # Test when System Path ALSO is mistakenly REG_SZ with %SystemRoot%\system32!
    [WinEnvProbe]::SetRaw($true, $sysSub, 'Path', 1, '%SystemRoot%\system32;%SystemRoot%;C:\SysLiteralDir')
    [WinEnvProbe]::SetRaw($false, $usrSub, 'Path', 2, '%USERPROFILE%\expanded_usr_dir')
    $blkSysSz = [WinEnvProbe]::BuildEnvBlock($true)
    Write-Output "When System Path is REG_SZ and User Path is REG_EXPAND_SZ => $([WinEnvProbe]::FindEntry($blkSysSz, 'Path'))"

    Write-Output "`n=== [3] CreateEnvironmentBlock Length Limits (2047 / 4095 / 32767 / 40000) ==="
    foreach ($len in 2047, 2048, 4095, 4096, 8192, 32766, 32767, 32768, 40000) {
        $prefix = '%SystemRoot%\system32;'
        # After expansion %SystemRoot% (C:\Windows = 10 chars) replaces 12 chars (%SystemRoot%), so raw is 2 chars longer than expanded
        $padLen = $len - 22
        $pad = ('C:\p12345;' * (($padLen / 10) + 2)).Substring(0, $padLen)
        $rawVal = $prefix + $pad
        [WinEnvProbe]::SetRaw($true, $sysSub, 'Path', 2, 'C:\SysBase')
        [WinEnvProbe]::DelVal($false, $usrSub, 'PATH')
        [WinEnvProbe]::SetRaw($false, $usrSub, 'Path', 2, $rawVal)
        $b = [WinEnvProbe]::BuildEnvBlock($true)
        $entry = [WinEnvProbe]::FindEntry($b, 'Path')
        $short = if ($entry.Length -gt 140) { $entry.Substring(0, 110) + " ... " + $entry.Substring($entry.Length - 30) } else { $entry }
        Write-Output "UserRawLen=$($rawVal.Length) => $short"
    }

    Write-Output "`n=== [4] setx.exe 1024-char Truncation & REG_EXPAND_SZ Clobbering ==="
    [WinEnvProbe]::SetRaw($false, $usrSub, 'CODA_SETX_SHORT', 2, '%SystemRoot%\orig')
    Write-Output "Before setx short: $([WinEnvProbe]::QueryRawInfo($false, $usrSub, 'CODA_SETX_SHORT'))"
    $outShort = & setx.exe CODA_SETX_SHORT "%SystemRoot%\after_setx" 2>&1
    Write-Output "setx short exit=$LASTEXITCODE out=[$($outShort -join ' | ')]"
    Write-Output "After setx short:  $([WinEnvProbe]::QueryRawInfo($false, $usrSub, 'CODA_SETX_SHORT'))"

    $long1200 = '%SystemRoot%\system32;' + ('C:\dir1234;' * 120)
    Write-Output "Input length to setx: $($long1200.Length)"
    $outLong = & setx.exe CODA_SETX_LONG $long1200 2>&1
    Write-Output "setx long exit=$LASTEXITCODE out=[$($outLong -join ' | ')]"
    Write-Output "After setx long:   $([WinEnvProbe]::QueryRawInfo($false, $usrSub, 'CODA_SETX_LONG'))"

    # Also test .NET SetEnvironmentVariable(..., User)
    [WinEnvProbe]::SetRaw($false, $usrSub, 'CODA_DOTNET_VAR', 2, '%SystemRoot%\orig')
    [System.Environment]::SetEnvironmentVariable('CODA_DOTNET_VAR', '%SystemRoot%\from_dotnet', [System.EnvironmentVariableTarget]::User)
    Write-Output "After .NET SetEnvironmentVariable(User): $([WinEnvProbe]::QueryRawInfo($false, $usrSub, 'CODA_DOTNET_VAR'))"

    Write-Output "`n=== [5] cmd.exe Command Processor AutoRun Overlay & Broken AutoRun ==="
    $cmdProcKey = 'Software\Microsoft\Command Processor'
    New-Item -Path "HKCU:\$cmdProcKey" -Force | Out-Null
    [WinEnvProbe]::SetRaw($false, $cmdProcKey, 'AutoRun', 1, 'set CODA_AUTORUN_MARK=injected_by_autorun')
    $ar1 = & cmd.exe /c "echo mark=%CODA_AUTORUN_MARK%" 2>&1
    Write-Output "cmd /c with valid AutoRun: exit=$LASTEXITCODE out=[$($ar1 -join ' | ')]"
    $ar2 = & cmd.exe /d /c "echo mark=%CODA_AUTORUN_MARK%" 2>&1
    Write-Output "cmd /d /c with valid AutoRun: exit=$LASTEXITCODE out=[$($ar2 -join ' | ')]"

    [WinEnvProbe]::SetRaw($false, $cmdProcKey, 'AutoRun', 1, '"C:\nonexistent_miniconda3\condabin\conda_hook.bat"')
    $ar3 = & cmd.exe /c "echo body_still_runs" 2>&1
    Write-Output "cmd /c with broken AutoRun: exit=$LASTEXITCODE out=[$($ar3 -join ' | ')]"
    [WinEnvProbe]::DelVal($false, $cmdProcKey, 'AutoRun')
} finally {
    # Clean test values and restore backups
    foreach ($v in 'CODA_SYS_BASE','CODA_SYS_REF_USR','CODA_MERGE_VAR','LibPath','Os2LibPath') {
        [WinEnvProbe]::DelVal($true, $sysSub, $v)
    }
    foreach ($v in 'CODA_USR_EXPAND','CODA_USR_REGSZ','CODA_ONLY_IN_USER','AAA_REF_SZ','ZZZ_TARGET_SZ','AAA_REF_EXP','ZZZ_TARGET_EXP','PATH','PATHEXT','coda_merge_var','LibPath','Os2LibPath','PSModulePath','CODA_SETX_SHORT','CODA_SETX_LONG','CODA_DOTNET_VAR') {
        [WinEnvProbe]::DelVal($false, $usrSub, $v)
    }
    & reg.exe import $sysBak 2>&1 | Out-Null
    & reg.exe import $usrBak 2>&1 | Out-Null
    Write-Output "`n[Restore completed: HKLM and HKCU Environment restored from .reg backups]"
}

function Invoke-IsolatedTool {
    param(
        [string]$Label,
        [string]$FileName,
        [string]$Arguments,
        [hashtable]$EnvOverrides,
        [string]$WorkingDir = $env:RUNNER_TEMP
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FileName
    $psi.Arguments = $Arguments
    $psi.WorkingDirectory = $WorkingDir
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    foreach ($k in $EnvOverrides.Keys) {
        if ($null -eq $EnvOverrides[$k]) {
            $psi.EnvironmentVariables.Remove($k)
        } else {
            $psi.EnvironmentVariables[$k] = $EnvOverrides[$k]
        }
    }
    try {
        $p = [System.Diagnostics.Process]::Start($psi)
        $stdout = $p.StandardOutput.ReadToEnd().Trim()
        $stderr = $p.StandardError.ReadToEnd().Trim()
        $p.WaitForExit()
        Write-Output "--- $Label ---"
        Write-Output "CMD: $FileName $Arguments"
        Write-Output "EXIT: $($p.ExitCode) (0x$($p.ExitCode.ToString('X8')))"
        if ($stdout) { Write-Output "STDOUT: $stdout" }
        if ($stderr) { Write-Output "STDERR: $stderr" }
    } catch {
        Write-Output "--- $Label ---"
        Write-Output "CMD: $FileName $Arguments"
        Write-Output "START_EXCEPTION: $($_.Exception.Message)"
    }
}

Write-Output "`n=== [6] NODE_OPTIONS Misconfigurations (Isolated Child Processes) ==="
$nodeExe = (Get-Command node -ErrorAction SilentlyContinue).Source
$npmCmd  = (Get-Command npm -ErrorAction SilentlyContinue).Source
Write-Output "node=$nodeExe ; npm=$npmCmd"
if ($nodeExe) {
    Invoke-IsolatedTool "NODE_OPTIONS baseline" $nodeExe "-v" @{ NODE_OPTIONS = $null }
    Invoke-IsolatedTool "NODE_OPTIONS unknown flag --bogus-flag" $nodeExe "-v" @{ NODE_OPTIONS = '--bogus-flag' }
    Invoke-IsolatedTool "NODE_OPTIONS disallowed valid flag --version" $nodeExe "-v" @{ NODE_OPTIONS = '--version' }
    Invoke-IsolatedTool "NODE_OPTIONS removed flag --es-module-specifier-resolution=node" $nodeExe "-v" @{ NODE_OPTIONS = '--es-module-specifier-resolution=node' }
    Invoke-IsolatedTool "NODE_OPTIONS bad numeric value --max-old-space-size=abc" $nodeExe "-e `"console.log('ok')`"" @{ NODE_OPTIONS = '--max-old-space-size=abc' }
    Invoke-IsolatedTool "NODE_OPTIONS unclosed quote" $nodeExe "-v" @{ NODE_OPTIONS = '"--max-old-space-size=4096' }
    Invoke-IsolatedTool "NODE_OPTIONS --openssl-legacy-provider on current Node" $nodeExe "-e `"console.log(process.version)`"" @{ NODE_OPTIONS = '--openssl-legacy-provider' }
    if (Test-Path 'C:\hostedtoolcache\windows\node') {
        Get-ChildItem 'C:\hostedtoolcache\windows\node' -Directory | Sort-Object Name | ForEach-Object {
            $nExe = Join-Path $_.FullName 'x64\node.exe'
            if (Test-Path $nExe) {
                Invoke-IsolatedTool "NODE_OPTIONS --openssl-legacy-provider on $($_.Name)" $nExe "-e `"console.log(process.version)`"" @{ NODE_OPTIONS = '--openssl-legacy-provider' }
            }
        }
    }
    if ($npmCmd) {
        Invoke-IsolatedTool "npm -v with bad NODE_OPTIONS=--bogus-flag" "cmd.exe" "/d /c `"`"$npmCmd`" -v`"" @{ NODE_OPTIONS = '--bogus-flag' }
    }
}

Write-Output "`n=== [7] JAVA_HOME Misconfigurations on java, mvn, gradle ==="
$javaExe   = (Get-Command java -ErrorAction SilentlyContinue).Source
$mvnCmd    = (Get-Command mvn -ErrorAction SilentlyContinue).Source
$gradleCmd = (Get-Command gradle -ErrorAction SilentlyContinue).Source
$realJavaHome = $env:JAVA_HOME
Write-Output "java=$javaExe ; mvn=$mvnCmd ; gradle=$gradleCmd ; real JAVA_HOME=$realJavaHome"

# Also copy JDK to a path with spaces if realJavaHome has no spaces, to test quoted path with spaces!
$spaceJdk = Join-Path $env:RUNNER_TEMP 'Program Files Fake\Java\jdk-space'
if ($realJavaHome -and (Test-Path $realJavaHome) -and ($realJavaHome -notmatch ' ')) {
    # Use directory junction so copying takes 0ms!
    New-Item -ItemType Directory -Force -Path (Split-Path $spaceJdk) | Out-Null
    & cmd.exe /d /c "mklink /J `"$spaceJdk`" `"$realJavaHome`"" | Out-Null
} else {
    $spaceJdk = $realJavaHome
}

$javaCases = [ordered]@{
    'nonexistent'           = 'C:\nonexistent-jdk-9999'
    'quoted_with_spaces'    = "`"$spaceJdk`""
    'trailing_backslash'    = "$spaceJdk\"
    'quoted_trailing_slash' = "`"$spaceJdk\`""
    'pointing_to_bin'       = "$spaceJdk\bin"
}
foreach ($caseName in $javaCases.Keys) {
    $jh = $javaCases[$caseName]
    if ($javaExe)   { Invoke-IsolatedTool "java -version [JAVA_HOME=$jh]" $javaExe "-version" @{ JAVA_HOME = $jh } }
    if ($mvnCmd)    { Invoke-IsolatedTool "mvn -v [JAVA_HOME=$jh]" "cmd.exe" "/d /c `"`"$mvnCmd`" -v`"" @{ JAVA_HOME = $jh } }
    if ($gradleCmd) { Invoke-IsolatedTool "gradle -v [JAVA_HOME=$jh]" "cmd.exe" "/d /c `"`"$gradleCmd`" -v --no-daemon`"" @{ JAVA_HOME = $jh } }
}

Write-Output "`n=== [8] GOROOT Misconfigurations (Nonexistent & Cross-Version Mismatch) ==="
$goExe = (Get-Command go -ErrorAction SilentlyContinue).Source
$goDirs = @()
if (Test-Path 'C:\hostedtoolcache\windows\Go') {
    $goDirs = Get-ChildItem 'C:\hostedtoolcache\windows\Go' -Directory | Sort-Object Name | ForEach-Object {
        $archDir = Get-ChildItem $_.FullName -Directory | Select-Object -First 1
        if ($archDir) { $archDir.FullName }
    }
}
Write-Output "Default go=$goExe ; toolcache Go dirs: $($goDirs -join ', ')"
$goWork = Join-Path $env:RUNNER_TEMP 'coda-gotest'
New-Item -ItemType Directory -Force -Path $goWork | Out-Null
Set-Content -Path (Join-Path $goWork 'go.mod') -Value "module codatest`n`ngo 1.21`n" -Encoding Ascii
Set-Content -Path (Join-Path $goWork 'main.go') -Value "package main`nimport `"fmt`"`nfunc main() { fmt.Println(`"ok`") }`n" -Encoding Ascii

if ($goExe) {
    Invoke-IsolatedTool "go version [GOROOT=nonexistent]" $goExe "version" @{ GOROOT = 'C:\nonexistent-goroot'; GOTOOLCHAIN = 'local' } $goWork
    Invoke-IsolatedTool "go build [GOROOT=nonexistent]" $goExe "build -o out.exe ." @{ GOROOT = 'C:\nonexistent-goroot'; GOTOOLCHAIN = 'local' } $goWork
    if ($goDirs.Count -ge 2) {
        $goNewExe = Join-Path $goDirs[-1] 'bin\go.exe'
        $goOldRoot = $goDirs[0]
        Invoke-IsolatedTool "Cross-version: goNew ($goNewExe) version with GOROOT=$goOldRoot" $goNewExe "version" @{ GOROOT = $goOldRoot; GOTOOLCHAIN = 'local' } $goWork
        Invoke-IsolatedTool "Cross-version: goNew ($goNewExe) build with GOROOT=$goOldRoot" $goNewExe "build -o out2.exe ." @{ GOROOT = $goOldRoot; GOTOOLCHAIN = 'local' } $goWork
    }
}

Write-Output "`n=== [9] PYTHONHOME Cross-Version Mismatch ==="
$pyDirs = @()
if (Test-Path 'C:\hostedtoolcache\windows\Python') {
    $pyDirs = Get-ChildItem 'C:\hostedtoolcache\windows\Python' -Directory | Sort-Object Name | ForEach-Object {
        $archDir = Get-ChildItem $_.FullName -Directory | Select-Object -First 1
        if ($archDir -and (Test-Path (Join-Path $archDir.FullName 'python.exe'))) { $archDir.FullName }
    }
}
Write-Output "toolcache Python dirs: $($pyDirs -join ', ')"
if ($pyDirs.Count -ge 2) {
    $pyNewExe = Join-Path $pyDirs[-1] 'python.exe'
    $pyOldHome = $pyDirs[0]
    Invoke-IsolatedTool "Cross-version Python: $pyNewExe with PYTHONHOME=$pyOldHome" $pyNewExe "-c `"import os, ssl; print('ok')`"" @{ PYTHONHOME = $pyOldHome }
}
