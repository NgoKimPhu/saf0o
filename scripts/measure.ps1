# Runs each exe with the accounts page, the review page and a hidden window, then samples RAM and idle CPU.
# CPU is a percentage of one core. Only processes started here are stopped.
param([Parameter(Mandatory)][string[]]$Exe, [int]$Settle = 15, [int]$Seconds = 40)
$ErrorActionPreference = 'Stop'
$runs = foreach ($path in $Exe) {
  foreach ($state in 'accounts', 'review', 'hidden') {
    $env:SPIKE_PAGE = $state
    $env:SPIKE_HIDDEN = if ($state -eq 'hidden') { '1' } else { $null }
    [pscustomobject]@{ Name = [IO.Path]::GetFileNameWithoutExtension($path); State = $state; Process = Start-Process $path -PassThru }
  }
}
$env:SPIKE_PAGE = $null; $env:SPIKE_HIDDEN = $null
try {
  Start-Sleep $Settle
  $runs | ForEach-Object {
    $_.Process.Refresh()
    if ($_.Process.HasExited) { throw "$($_.Name) $($_.State) exited early" }
    $_ | Add-Member Cpu0 $_.Process.TotalProcessorTime.TotalMilliseconds
  }
  $clock = [Diagnostics.Stopwatch]::StartNew()
  Start-Sleep $Seconds
  $counters = Get-CimInstance Win32_PerfRawData_PerfProc_Process
  $runs | ForEach-Object {
    $p = $_.Process; $p.Refresh()
    if ($p.HasExited) { throw "$($_.Name) $($_.State) exited early" }
    $c = $counters | Where-Object IDProcess -eq $p.Id
    [pscustomobject]@{
      Exe = $_.Name; State = $_.State
      PrivateMB = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
      PrivateWsMB = [math]::Round($c.WorkingSetPrivate / 1MB, 1)
      WorkingSetMB = [math]::Round($p.WorkingSet64 / 1MB, 1)
      CpuPercent = [math]::Round(($p.TotalProcessorTime.TotalMilliseconds - $_.Cpu0) / $clock.ElapsedMilliseconds * 100, 3)
      Threads = $p.Threads.Count
    }
  } | Format-Table -AutoSize | Out-String -Width 160
} finally {
  $runs | ForEach-Object { if (-not $_.Process.HasExited) { $_.Process.Kill() } }
}
