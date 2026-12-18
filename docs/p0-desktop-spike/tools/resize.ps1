param([int]$W,[int]$H)
Add-Type @"
using System; using System.Runtime.InteropServices; using System.Text;
public class R2 {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc p, IntPtr l);
  [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int w, int hh, uint f);
}
"@
$script:hw=[IntPtr]::Zero
[R2]::EnumWindows({ param($h,$l) if([R2]::IsWindowVisible($h)){ $sb=New-Object System.Text.StringBuilder 256; [void][R2]::GetWindowText($h,$sb,256); if($sb.ToString() -like "MyVM*F12: HUD*"){ $script:hw=$h; return $false } }; return $true },[IntPtr]::Zero) | Out-Null
$t=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
[void][R2]::SetWindowPos($script:hw,[IntPtr]::Zero,0,0,$W,$H,0x0006)
Write-Output "resized at $t"
