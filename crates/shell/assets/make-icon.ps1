# Renders logo.svg to PNGs with headless Edge and packs them into browse-lite.ico
# (PNG-compressed icon entries, supported since Windows Vista).
# Run from anywhere: powershell -ExecutionPolicy Bypass -File crates\shell\assets\make-icon.ps1
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$edge = @("${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe", "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
$tmp = Join-Path ([IO.Path]::GetTempPath()) "browse-lite-icon"
New-Item -ItemType Directory -Force $tmp | Out-Null
$svg = [IO.File]::ReadAllText("$here\logo.svg")
$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256
$pngs = @()
foreach ($s in $sizes) {
  $html = "<!DOCTYPE html><html><body style='margin:0;background:transparent'><div style='width:${s}px;height:${s}px'>$($svg.Replace('<svg ', "<svg width='$s' height='$s' "))</div></body></html>"
  [IO.File]::WriteAllText("$tmp\$s.html", $html)
  $out = "$tmp\$s.png"
  if (Test-Path $out) { Remove-Item $out }
  $ErrorActionPreference = "Continue"; & $edge --headless=new --disable-gpu --hide-scrollbars --default-background-color=00000000 --force-device-scale-factor=1 "--window-size=$s,$s" "--screenshot=$out" "file:///$($tmp.Replace('\', '/'))/$s.html" 2>$null | Out-Null; $ErrorActionPreference = "Stop"
  for ($i = 0; $i -lt 50 -and -not (Test-Path $out); $i++) { Start-Sleep -Milliseconds 100 }
  $pngs += , [IO.File]::ReadAllBytes($out)
}
Copy-Item "$tmp\256.png" "$here\logo-256.png" -Force
$ms = New-Object IO.MemoryStream
$w = New-Object IO.BinaryWriter $ms
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
  $s = $sizes[$i]; $b = if ($s -ge 256) { 0 } else { $s }
  $w.Write([byte]$b); $w.Write([byte]$b); $w.Write([byte]0); $w.Write([byte]0)
  $w.Write([uint16]1); $w.Write([uint16]32); $w.Write([uint32]$pngs[$i].Length); $w.Write([uint32]$offset)
  $offset += $pngs[$i].Length
}
foreach ($p in $pngs) { $w.Write($p) }
[IO.File]::WriteAllBytes("$here\browse-lite.ico", $ms.ToArray())
Remove-Item -Recurse -Force $tmp
"wrote $here\browse-lite.ico ($($sizes -join ', ') px)"
