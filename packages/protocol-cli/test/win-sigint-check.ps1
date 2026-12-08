# Windows-only helper: deliver a *real* console Ctrl+C to a running CLI process.
#
# `child.kill('SIGINT')` (and `process.kill(pid,'SIGINT')`) terminate a process
# on Windows instead of emitting the SIGINT event, so a graceful-shutdown path
# cannot be tested from Node that way. This script attaches to the target
# process's console and raises CTRL_C_EVENT, which Node turns into a real
# `process.on('SIGINT')`.
#
# Usage (from the repo root):
#   $p = Start-Process node -ArgumentList 'bin/dsh-cli.mjs','events','watch','--jsonl' `
#          -RedirectStandardOutput out.txt -RedirectStandardError err.txt -PassThru
#   Start-Sleep -Seconds 3
#   pwsh -NoProfile -File test/win-sigint-check.ps1 -TargetPid $p.Id
#   $p.WaitForExit(); $p.ExitCode        # expect 0
#   Get-Content err.txt                  # expect "(events watch: stopped on SIGINT after N frame(s))"
#
# The target must own a console (Start-Process without -NoNewWindow gives it
# one). Exit codes: 0 event sent, 11 could not attach. The helper shares the
# target's console, so the CTRL_C_EVENT it raises can terminate the helper
# itself before it prints its last line; the attach line is the confirmation.
param([Parameter(Mandatory = $true)][int]$TargetPid)

Add-Type -Namespace DshPorts -Name ConsoleSignal -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool FreeConsole();
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool AttachConsole(uint dwProcessId);
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool GenerateConsoleCtrlEvent(uint dwCtrlEvent, uint dwProcessGroupId);
'@

[void][DshPorts.ConsoleSignal]::FreeConsole()
if (-not [DshPorts.ConsoleSignal]::AttachConsole([uint32]$TargetPid)) {
  $code = [Runtime.InteropServices.Marshal]::GetLastWin32Error()
  Write-Output "attach to $TargetPid failed (Win32 $code); does the target own a console?"
  exit 11
}
Write-Output "attached to $TargetPid"
$sent = [DshPorts.ConsoleSignal]::GenerateConsoleCtrlEvent(0, 0)
Write-Output "CTRL_C_EVENT sent: $sent"
Start-Sleep -Milliseconds 1200
exit 0
