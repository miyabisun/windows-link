[CmdletBinding()]
param(
    [string]$SourceExe = '',
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\windows-link'),
    [int]$Port = $(if ($env:PORT) { [int]$env:PORT } else { 4730 }),
    [switch]$NoBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if (-not ('WindowsLinkDetachedLauncher' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class WindowsLinkDetachedLauncher
{
    private const uint CREATE_BREAKAWAY_FROM_JOB = 0x01000000;
    private const uint DETACHED_PROCESS = 0x00000008;
    private const uint EXTENDED_STARTUPINFO_PRESENT = 0x00080000;
    private const uint PROCESS_CREATE_PROCESS = 0x0080;
    private static readonly IntPtr PROC_THREAD_ATTRIBUTE_PARENT_PROCESS = (IntPtr)0x00020000;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct STARTUPINFO
    {
        public int cb;
        public string lpReserved;
        public string lpDesktop;
        public string lpTitle;
        public int dwX;
        public int dwY;
        public int dwXSize;
        public int dwYSize;
        public int dwXCountChars;
        public int dwYCountChars;
        public int dwFillAttribute;
        public int dwFlags;
        public short wShowWindow;
        public short cbReserved2;
        public IntPtr lpReserved2;
        public IntPtr hStdInput;
        public IntPtr hStdOutput;
        public IntPtr hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct STARTUPINFOEX
    {
        public STARTUPINFO StartupInfo;
        public IntPtr lpAttributeList;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PROCESS_INFORMATION
    {
        public IntPtr hProcess;
        public IntPtr hThread;
        public int dwProcessId;
        public int dwThreadId;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenProcess(uint dwDesiredAccess, bool bInheritHandle, int dwProcessId);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool InitializeProcThreadAttributeList(
        IntPtr lpAttributeList, int dwAttributeCount, int dwFlags, ref IntPtr lpSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool UpdateProcThreadAttribute(
        IntPtr lpAttributeList, uint dwFlags, IntPtr Attribute, IntPtr lpValue,
        IntPtr cbSize, IntPtr lpPreviousValue, IntPtr lpReturnSize);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern void DeleteProcThreadAttributeList(IntPtr lpAttributeList);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(
        string lpApplicationName,
        string lpCommandLine,
        IntPtr lpProcessAttributes,
        IntPtr lpThreadAttributes,
        bool bInheritHandles,
        uint dwCreationFlags,
        IntPtr lpEnvironment,
        string lpCurrentDirectory,
        ref STARTUPINFOEX lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(
        string lpApplicationName,
        string lpCommandLine,
        IntPtr lpProcessAttributes,
        IntPtr lpThreadAttributes,
        bool bInheritHandles,
        uint dwCreationFlags,
        IntPtr lpEnvironment,
        string lpCurrentDirectory,
        ref STARTUPINFO lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);

    public static int Launch(string exePath, string workingDir, int parentPid)
    {
        string cmdLine = "\"" + exePath + "\"";
        if (parentPid > 0)
        {
            int pid = TryLaunchWithParent(exePath, cmdLine, workingDir, parentPid);
            if (pid > 0)
            {
                return pid;
            }
        }
        int breakawayPid = TryLaunchSimple(exePath, cmdLine, workingDir, CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS);
        if (breakawayPid > 0)
        {
            return breakawayPid;
        }
        int fallbackPid = TryLaunchSimple(exePath, cmdLine, workingDir, DETACHED_PROCESS);
        if (fallbackPid > 0)
        {
            return fallbackPid;
        }
        throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateProcessW failed for " + exePath);
    }

    private static int TryLaunchWithParent(string exePath, string cmdLine, string workingDir, int parentPid)
    {
        IntPtr parentHandle = OpenProcess(PROCESS_CREATE_PROCESS, false, parentPid);
        if (parentHandle == IntPtr.Zero)
        {
            return 0;
        }
        IntPtr attrList = IntPtr.Zero;
        IntPtr parentHandlePtr = IntPtr.Zero;
        bool listInitialized = false;
        try
        {
            IntPtr size = IntPtr.Zero;
            InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref size);
            if (size == IntPtr.Zero)
            {
                return 0;
            }
            attrList = Marshal.AllocHGlobal(size);
            if (!InitializeProcThreadAttributeList(attrList, 1, 0, ref size))
            {
                return 0;
            }
            listInitialized = true;
            parentHandlePtr = Marshal.AllocHGlobal(IntPtr.Size);
            Marshal.WriteIntPtr(parentHandlePtr, parentHandle);
            if (!UpdateProcThreadAttribute(
                attrList,
                0,
                PROC_THREAD_ATTRIBUTE_PARENT_PROCESS,
                parentHandlePtr,
                (IntPtr)IntPtr.Size,
                IntPtr.Zero,
                IntPtr.Zero))
            {
                return 0;
            }

            STARTUPINFOEX si = new STARTUPINFOEX();
            si.StartupInfo.cb = Marshal.SizeOf(typeof(STARTUPINFOEX));
            si.StartupInfo.lpDesktop = "WinSta0\\Default";
            si.lpAttributeList = attrList;
            PROCESS_INFORMATION pi;
            uint flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS;
            bool ok = CreateProcessW(exePath, cmdLine, IntPtr.Zero, IntPtr.Zero, false, flags, IntPtr.Zero, workingDir, ref si, out pi);
            if (!ok)
            {
                flags = EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS;
                ok = CreateProcessW(exePath, cmdLine, IntPtr.Zero, IntPtr.Zero, false, flags, IntPtr.Zero, workingDir, ref si, out pi);
            }
            if (!ok)
            {
                return 0;
            }
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
            return pi.dwProcessId;
        }
        finally
        {
            if (listInitialized)
            {
                DeleteProcThreadAttributeList(attrList);
            }
            if (parentHandlePtr != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(parentHandlePtr);
            }
            if (attrList != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(attrList);
            }
            CloseHandle(parentHandle);
        }
    }

    private static int TryLaunchSimple(string exePath, string cmdLine, string workingDir, uint flags)
    {
        STARTUPINFO si = new STARTUPINFO();
        si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
        si.lpDesktop = "WinSta0\\Default";
        PROCESS_INFORMATION pi;
        if (!CreateProcessW(exePath, cmdLine, IntPtr.Zero, IntPtr.Zero, false, flags, IntPtr.Zero, workingDir, ref si, out pi))
        {
            return 0;
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        return pi.dwProcessId;
    }
}
'@
}

function Get-ReportedVersion {
    param([Parameter(Mandatory)][string]$ExePath)

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = '--version'
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true

    $proc = [System.Diagnostics.Process]::Start($psi)
    if (-not $proc.WaitForExit(15000)) {
        try { $proc.Kill() } catch {}
        throw "$ExePath --version timed out"
    }
    $stdout = $proc.StandardOutput.ReadToEnd().Trim()
    $stderr = $proc.StandardError.ReadToEnd().Trim()
    if ($proc.ExitCode -ne 0) {
        throw "$ExePath --version failed with exit code $($proc.ExitCode): $stderr"
    }
    return $stdout
}

function Start-InstalledServer {
    param(
        [Parameter(Mandatory)][string]$ExePath,
        [Parameter(Mandatory)][string]$WorkingDir
    )

    $taskDeadline = (Get-Date).AddSeconds(2)
    while ($true) {
        $task = Get-ScheduledTask -TaskName 'windows-link' -ErrorAction SilentlyContinue
        if ($null -eq $task) {
            break
        }
        $actions = @($task.Actions)
        if ($actions.Count -ne 1 -or $actions[0].Execute -ine $ExePath) {
            break
        }
        if ($task.State -eq 'Ready') {
            Start-ScheduledTask -TaskName 'windows-link'
            return 'scheduled-task'
        }
        if ((Get-Date) -ge $taskDeadline) {
            break
        }
        Start-Sleep -Milliseconds 100
    }

    $currentSession = [System.Diagnostics.Process]::GetCurrentProcess().SessionId
    $explorer = @(Get-Process -Name 'explorer' -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $currentSession }) | Select-Object -First 1
    $parentPid = if ($null -ne $explorer) { $explorer.Id } else { 0 }
    $launchedPid = [WindowsLinkDetachedLauncher]::Launch($ExePath, $WorkingDir, $parentPid)
    return "detached(pid=$launchedPid)"
}

function Wait-ForVersion {
    param(
        [Parameter(Mandatory)][int]$ServerPort,
        [Parameter(Mandatory)][string]$ExpectedVersion,
        [int]$TimeoutSeconds = 15
    )

    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $resp = Invoke-RestMethod -Uri "http://127.0.0.1:$ServerPort/version" -TimeoutSec 2
            if ($null -ne $resp -and $resp.version -eq $ExpectedVersion) {
                return $true
            }
        } catch {}
        Start-Sleep -Milliseconds 250
    }
    return $false
}

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
Push-Location $repoRoot
try {
    if ([string]::IsNullOrWhiteSpace($SourceExe)) {
        if (-not $NoBuild) {
            cargo build --release --locked
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
            }
        }
        $SourceExe = Join-Path $repoRoot 'target\release\windows-link.exe'
    }

    if (-not (Test-Path -LiteralPath $SourceExe)) {
        throw "Source executable not found at $SourceExe"
    }

    $reported = Get-ReportedVersion -ExePath $SourceExe
    if ($reported -notmatch '^windows-link (\d+\.\d+\.\d+)$') {
        throw "Unexpected --version output from ${SourceExe}: '$reported'"
    }
    $expectedVersion = $Matches[1]

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $installExe = Join-Path $InstallDir 'windows-link.exe'
    $stagedExe = "$installExe.new"
    $oldExe = "$installExe.old"

    Copy-Item -LiteralPath $SourceExe -Destination $stagedExe -Force
    $stagedReported = Get-ReportedVersion -ExePath $stagedExe
    if ($stagedReported -ne "windows-link $expectedVersion") {
        Remove-Item -LiteralPath $stagedExe -Force -ErrorAction SilentlyContinue
        throw "Staged executable reported '$stagedReported', expected 'windows-link $expectedVersion'"
    }

    # Identify only the running windows-link server process(es); never stop the
    # scheduled task directly because child apps may share its job object.
    $running = @(Get-Process -Name 'windows-link' -ErrorAction SilentlyContinue | Where-Object {
        $p = $null
        try { $p = $_.Path } catch {}
        $p -and ($p -ieq $installExe -or $p -ieq $oldExe)
    })
    $runningIds = @($running | ForEach-Object { $_.Id })

    if (Test-Path -LiteralPath $oldExe) {
        Remove-Item -LiteralPath $oldExe -Force
    }
    $hadExisting = Test-Path -LiteralPath $installExe
    if ($hadExisting) {
        [System.IO.File]::Move($installExe, $oldExe)
    }
    try {
        [System.IO.File]::Move($stagedExe, $installExe)
    } catch {
        if ($hadExisting -and (Test-Path -LiteralPath $oldExe) -and -not (Test-Path -LiteralPath $installExe)) {
            [System.IO.File]::Move($oldExe, $installExe)
        }
        Remove-Item -LiteralPath $stagedExe -Force -ErrorAction SilentlyContinue
        throw
    }

    foreach ($procId in $runningIds) {
        Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue
    }
    if ($runningIds.Count -gt 0) {
        Wait-Process -Id $runningIds -Timeout 10 -ErrorAction SilentlyContinue
    }

    $launchMode = Start-InstalledServer -ExePath $installExe -WorkingDir $InstallDir
    if (-not (Wait-ForVersion -ServerPort $Port -ExpectedVersion $expectedVersion -TimeoutSeconds 15)) {
        if ($hadExisting -and (Test-Path -LiteralPath $oldExe)) {
            $failed = @(Get-Process -Name 'windows-link' -ErrorAction SilentlyContinue | Where-Object {
                $p = $null
                try { $p = $_.Path } catch {}
                $p -and ($p -ieq $installExe)
            })
            foreach ($proc in $failed) {
                Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
            }
            if ($failed.Count -gt 0) {
                Wait-Process -Id @($failed | ForEach-Object { $_.Id }) -Timeout 10 -ErrorAction SilentlyContinue
            }
            Remove-Item -LiteralPath $installExe -Force -ErrorAction SilentlyContinue
            [System.IO.File]::Move($oldExe, $installExe)
            $null = Start-InstalledServer -ExePath $installExe -WorkingDir $InstallDir
        }
        throw "New windows-link $expectedVersion did not answer http://127.0.0.1:$Port/version within 15s"
    }

    # Wait briefly for swap::remove_old_later to remove .old; remove if still present.
    $cleanupDeadline = (Get-Date).AddSeconds(10)
    while ((Test-Path -LiteralPath $oldExe) -and (Get-Date) -lt $cleanupDeadline) {
        Start-Sleep -Milliseconds 250
    }
    if (Test-Path -LiteralPath $oldExe) {
        Remove-Item -LiteralPath $oldExe -Force -ErrorAction SilentlyContinue
    }

    $active = @(Get-Process -Name 'windows-link' -ErrorAction SilentlyContinue | Where-Object {
        $p = $null
        try { $p = $_.Path } catch {}
        $p -and ($p -ieq $installExe)
    })
    $activePids = @($active | ForEach-Object { $_.Id }) -join ', '
    Write-Output "Deployed windows-link $expectedVersion to $installExe ($launchMode, pid: $activePids)"
    Write-Output "Residual .old present: $(Test-Path -LiteralPath $oldExe)"
} finally {
    Pop-Location
}
