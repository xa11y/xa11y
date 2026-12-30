$ErrorActionPreference = 'Stop'
$exe = "$PWD\target\debug\examples\wpf_attach_probe.exe"; $fx = "$PWD\.github\experiment\original.ps1"
$sampler = @'
Add-Type -TypeDefinition @"
using System; using System.Text; using System.Diagnostics; using System.Runtime.InteropServices;
public static class S {
 delegate bool CB(IntPtr h, IntPtr p);
 [DllImport("user32.dll")] static extern bool EnumWindows(CB c, IntPtr p);
 [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder b, int n);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder b, int n);
 [DllImport("user32.dll")] static extern IntPtr SendMessageTimeoutW(IntPtr h, uint m, IntPtr w, IntPtr l, uint f, uint t, out IntPtr r);
 public static void Run() {
  bool first = true;
  while (true) {
   EnumWindows((h,p) => { if (!IsWindowVisible(h)) return true; IntPtr r; var w = Stopwatch.StartNew();
     var ok = SendMessageTimeoutW(h, 0, IntPtr.Zero, IntPtr.Zero, 0, 3000, out r); var ms = w.ElapsedMilliseconds;
     if (first || ms > 200) { uint pid; GetWindowThreadProcessId(h, out pid); var a=new StringBuilder(200); var c=new StringBuilder(200); GetWindowTextW(h,a,200); GetClassNameW(h,c,200);
      Console.WriteLine("SAMPLE {0:HH:mm:ss.fff} ms={1} ok={2} pid={3} class={4} title={5}", DateTime.UtcNow, ms, ok != IntPtr.Zero, pid, c, a); Console.Out.Flush(); }
     return true; }, IntPtr.Zero);
   first = false; System.Threading.Thread.Sleep(50);
  } } }
"@
[S]::Run()
'@
Set-Content sampler.ps1 $sampler
$frozen = @'
Add-Type -AssemblyName System.Windows.Forms
$f = New-Object Windows.Forms.Form; $f.Text = 'frozen'; $f.Show(); [Windows.Forms.Application]::DoEvents()
while ($true) { [Threading.Thread]::Sleep(4000); [Windows.Forms.Application]::DoEvents() }
'@
Set-Content frozen.ps1 $frozen
$new = "$PWD\test-apps\wpf\query-scroll.ps1"
# A new client process per attach, as in the test; alternate the fixtures.
function Pair($label, $n) { 1..$n | ForEach-Object { foreach ($v in @(@('old',$fx), @('new',$new))) { & $exe "$label-$($v[0])" $v[1] 1 | ForEach-Object { "$([DateTime]::UtcNow.ToString('HH:mm:ss.fff')) $_" } } } }
Pair cold-idle 3
$s = Start-Process powershell.exe -ArgumentList '-NoProfile','-File','sampler.ps1' -PassThru -WindowStyle Hidden -RedirectStandardOutput samples.txt
Start-Sleep 4
$z = Start-Process powershell.exe -ArgumentList '-NoProfile','-MTA','-File','frozen.ps1' -PassThru
Start-Sleep 5
Pair frozen 6
$z | Stop-Process -Force
foreach ($k in 3, 6, 10) {
  $spin = 1..([Environment]::ProcessorCount * $k) | ForEach-Object { Start-Process powershell.exe -ArgumentList '-NoProfile','-Command','while(1){}' -PassThru -WindowStyle Hidden }
  Start-Sleep 5
  Pair "cpu$k" 4
  $spin | Stop-Process -Force
  Start-Sleep 2
}
$s | Stop-Process -Force
Get-Content samples.txt | Select-Object -First 200
