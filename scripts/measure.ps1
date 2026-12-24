# Runs the app with the given throwaway profile, then samples RAM and idle CPU. CPU is a percentage of one core.
# Only the process started here is stopped. With -Hide the window is closed first, which only hides the panel.
param([Parameter(Mandatory)][string]$Exe, [Parameter(Mandatory)][string]$Folder, [int]$Settle = 20, [int]$Seconds = 30, [switch]$Hide)
$ErrorActionPreference = 'Stop'
# The window library has an invisible window that Windows calls visible, so look for the one with the title.
Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Panel {
  delegate bool Each(IntPtr window, IntPtr data);
  [DllImport("user32")] static extern bool EnumWindows(Each each, IntPtr data);
  [DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
  [DllImport("user32", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr window, StringBuilder text, int size);
  [DllImport("user32")] static extern bool IsWindowVisible(IntPtr window);
  [DllImport("user32")] static extern bool PostMessage(IntPtr window, uint message, IntPtr a, IntPtr b);
  static IntPtr Find(uint process) {
    var found = IntPtr.Zero;
    EnumWindows((window, _) => {
      uint owner; GetWindowThreadProcessId(window, out owner);
      var text = new StringBuilder(64); GetWindowText(window, text, 64);
      if (owner == process && text.ToString() == "Saf0o") found = window;
      return true;
    }, IntPtr.Zero);
    return found;
  }
  public static bool Open(uint process) { return IsWindowVisible(Find(process)); }
  public static void Close(uint process) { var window = Find(process); if (window != IntPtr.Zero) PostMessage(window, 0x10, IntPtr.Zero, IntPtr.Zero); }
}
'@
$p = Start-Process $Exe -ArgumentList "`"$Folder`"", "`"$Folder-none`"" -PassThru
try {
  if ($Hide) {
    Start-Sleep 5
    [Panel]::Close($p.Id)
  }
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
    WindowOpen = [Panel]::Open($p.Id)
    PrivateMB = [math]::Round($p.PrivateMemorySize64 / 1MB, 1)
    PrivateWsMB = [math]::Round($counter.WorkingSetPrivate / 1MB, 1)
    WorkingSetMB = [math]::Round($p.WorkingSet64 / 1MB, 1)
    CpuPercent = [math]::Round(($p.TotalProcessorTime.TotalMilliseconds - $before) / $clock.ElapsedMilliseconds * 100, 3)
    Threads = $p.Threads.Count
  } | Format-List | Out-String
} finally {
  if (-not $p.HasExited) { $p.Kill() }
}
