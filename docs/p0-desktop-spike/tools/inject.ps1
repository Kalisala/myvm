param([string]$Action, [int]$X = 0, [int]$Y = 0, [string]$Text = "", [string]$Title = "MyVM*F12: HUD*")
# Posts messages straight to the VM window, so the user's real mouse/keyboard focus is untouched.
Add-Type @"
using System; using System.Runtime.InteropServices; using System.Text;
public class I {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc p, IntPtr l);
  [DllImport("user32.dll")] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
}
"@
$script:hwnd = [IntPtr]::Zero
[I]::EnumWindows({ param($h, $l)
  if ([I]::IsWindowVisible($h)) { $sb = New-Object System.Text.StringBuilder 256; [void][I]::GetWindowText($h, $sb, 256)
    if ($sb.ToString() -like $Title) { $script:hwnd = $h; return $false } }
  return $true }, [IntPtr]::Zero) | Out-Null
if ($script:hwnd -eq [IntPtr]::Zero) { Write-Output "no window"; exit 2 }
function Pos($x, $y) { [IntPtr](($y -shl 16) -bor ($x -band 0xFFFF)) }
$WM_MOUSEMOVE = 0x200; $WM_LBUTTONDOWN = 0x201; $WM_LBUTTONUP = 0x202; $WM_KEYDOWN = 0x100; $WM_KEYUP = 0x101
# set-1 scancodes
$sc = @{ 'a'=0x1E;'b'=0x30;'c'=0x2E;'d'=0x20;'e'=0x12;'f'=0x21;'g'=0x22;'h'=0x23;'i'=0x17;'j'=0x24;'k'=0x25;'l'=0x26;'m'=0x32;'n'=0x31;'o'=0x18;'p'=0x19;'q'=0x10;'r'=0x13;'s'=0x1F;'t'=0x14;'u'=0x16;'v'=0x2F;'w'=0x11;'x'=0x2D;'y'=0x15;'z'=0x2C;' '=0x39;'1'=0x02;'2'=0x03;'3'=0x04;'4'=0x05;'5'=0x06;'6'=0x07;'7'=0x08;'8'=0x09;'9'=0x0A;'0'=0x0B;'-'=0x0C;'.'=0x34;'/'=0x35 }
function Key($vk, $scan) {
  [void][I]::PostMessage($script:hwnd, $WM_KEYDOWN, [IntPtr]$vk, [IntPtr](1 -bor ($scan -shl 16)))
  Start-Sleep -Milliseconds 25
  [void][I]::PostMessage($script:hwnd, $WM_KEYUP, [IntPtr]$vk, [IntPtr](1 -bor ($scan -shl 16) -bor 0xC0000000))
  Start-Sleep -Milliseconds 25
}
switch ($Action) {
  'move'  { [void][I]::PostMessage($script:hwnd, $WM_MOUSEMOVE, [IntPtr]0, (Pos $X $Y)) }
  'click' {
    [void][I]::PostMessage($script:hwnd, $WM_MOUSEMOVE, [IntPtr]0, (Pos $X $Y)); Start-Sleep -Milliseconds 60
    [void][I]::PostMessage($script:hwnd, $WM_LBUTTONDOWN, [IntPtr]1, (Pos $X $Y)); Start-Sleep -Milliseconds 40
    [void][I]::PostMessage($script:hwnd, $WM_LBUTTONUP, [IntPtr]0, (Pos $X $Y)) }
  'type'  { foreach ($ch in $Text.ToCharArray()) { $k = "$ch".ToLower(); if ($sc.ContainsKey($k)) { Key ([int][char]$k.ToUpper()) $sc[$k] } } }
  'enter' { Key 0x0D 0x1C }
  'f12'   { Key 0x7B 0x58 }
  'f11'   { Key 0x7A 0x57 }
  'ctrlspace' {
    [void][I]::PostMessage($script:hwnd, $WM_KEYDOWN, [IntPtr]0x11, [IntPtr](1 -bor (0x1D -shl 16))); Start-Sleep -Milliseconds 30
    Key 0x20 0x39
    [void][I]::PostMessage($script:hwnd, $WM_KEYUP, [IntPtr]0x11, [IntPtr](1 -bor (0x1D -shl 16) -bor 0xC0000000)) }
  'rclick' {
    [void][I]::PostMessage($script:hwnd, $WM_MOUSEMOVE, [IntPtr]0, (Pos $X $Y)); Start-Sleep -Milliseconds 60
    [void][I]::PostMessage($script:hwnd, 0x204, [IntPtr]2, (Pos $X $Y)); Start-Sleep -Milliseconds 40
    [void][I]::PostMessage($script:hwnd, 0x205, [IntPtr]0, (Pos $X $Y)) }
  'super' {
    # Win key chord with the letter in -Text ("d" for Super+D, "enter" for Super+Return): LWIN is an extended key.
    $ext = 0x01000000
    [void][I]::PostMessage($script:hwnd, $WM_KEYDOWN, [IntPtr]0x5B, [IntPtr](1 -bor (0x5B -shl 16) -bor $ext)); Start-Sleep -Milliseconds 30
    if ($Text -eq 'enter') { Key 0x0D 0x1C } else { $k = $Text.ToLower(); Key ([int][char]$k.ToUpper()) $sc[$k] }
    [void][I]::PostMessage($script:hwnd, $WM_KEYUP, [IntPtr]0x5B, [IntPtr](1 -bor (0x5B -shl 16) -bor $ext -bor 0xC0000000)) }
  'close' { [void][I]::PostMessage($script:hwnd, 0x10, [IntPtr]0, [IntPtr]0) }
}
Write-Output "$Action done"
