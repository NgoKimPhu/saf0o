# Runs the app with the given throwaway profile, then samples RAM and idle CPU. CPU is a percentage of one core.
# Only the process started here is stopped. With "autohide" on in the profile the panel hides when it loses the focus.
param([Parameter(Mandatory)][string]$Exe, [Parameter(Mandatory)][string]$Folder, [int]$Settle = 20, [int]$Seconds = 30)
$ErrorActionPreference = 'Stop'
$p = Start-Process $Exe -ArgumentList "`"$Folder`"", "`"$Folder-none`"" -PassThru
try {
  Start-Sleep $Settle
  $p.Refresh()
  if ($p.HasExited) { throw 'exited early' }
  $before = $p.TotalProcessorTime.TotalMilliseconds
  $clock = [Diagnostics.Stopwatch]::StartNew()
  Start-Sleep $Seconds
  $p.Refresh()
  if ($p.HasExited) { throw 'exited early' }
  $counter = Get-CimInstance Win32_PerfRawData_PerfProc_Process -Filter "IDProcess=$($p.Id)"
  [pscustomobject]@{
    WindowOpen = $p.MainWindowHandle -ne 0
    PrivateMB = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
    PrivateWsMB = [math]::Round($counter.WorkingSetPrivate / 1MB, 1)
    WorkingSetMB = [math]::Round($p.WorkingSet64 / 1MB, 1)
    CpuPercent = [math]::Round(($p.TotalProcessorTime.TotalMilliseconds - $before) / $clock.ElapsedMilliseconds * 100, 3)
    Threads = $p.Threads.Count
  } | Format-List | Out-String
} finally {
  if (-not $p.HasExited) { $p.Kill() }
}
