$ProgressPreference = "SilentlyContinue"
$ErrorActionPreference = "Continue"
$in = "C:\Users\dev\cctabs-orca-in"
$out = Join-Path $in "setup-result.txt"
$log = @()
# cctabs from this checkout
New-Item -ItemType Directory -Force C:\tools\cctabs, C:\tools\bin | Out-Null
tar -xzf (Join-Path $in "cctabs-stage.tgz") -C C:\tools\cctabs
$cli = "C:\tools\cctabs\node_modules\@generativereality\cctabs\dist\index.js"
$node = (Get-Command node -ErrorAction SilentlyContinue).Source
if (-not $node) { $node = "C:\Users\dev\node\node.exe" }
Set-Content C:\tools\bin\cctabs.cmd "@`"$node`" `"$cli`" %*" -Encoding ascii
$log += "cli exists: $(Test-Path $cli)"
$log += "node: $node $(& $node -v)"
$p = [Environment]::GetEnvironmentVariable("Path","User")
if ($p -notlike "*C:\tools\bin*") { [Environment]::SetEnvironmentVariable("Path", "C:\tools\bin;$p", "User") }
# Orca, silently, per user
$t0 = Get-Date
$proc = Start-Process (Join-Path $in "orca-windows-setup.exe") -ArgumentList "/S" -Wait -PassThru
$log += "orca installer exit: $($proc.ExitCode) in $([int]((Get-Date)-$t0).TotalSeconds)s"
$cands = @("$env:LOCALAPPDATA\Programs", "C:\Program Files") | ForEach-Object { Get-ChildItem $_ -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -match "orca" } } | ForEach-Object { $_.FullName }
$log += "orca dirs: $($cands -join ' | ')"
foreach ($d in $cands) {
  Get-ChildItem $d -Recurse -Include "orca*.exe","orca*.cmd","Orca*.exe","orca","orca.ps1" -ErrorAction SilentlyContinue -Depth 4 | Select-Object -First 15 | ForEach-Object { $log += "  file: $($_.FullName)" }
}
$exe = Get-ChildItem $cands -Recurse -Filter "Orca.exe" -ErrorAction SilentlyContinue -Depth 2 | Select-Object -First 1
if ($exe) {
  $log += "Orca.exe machine: " + (& { $b = [IO.File]::ReadAllBytes($exe.FullName); $pe = [BitConverter]::ToInt32($b, 60); '{0:X4}' -f [BitConverter]::ToUInt16($b, $pe + 4) })
}
$log += "user PATH now: $([Environment]::GetEnvironmentVariable('Path','User'))"
[IO.File]::WriteAllText($out, ($log -join "`r`n"), [Text.UTF8Encoding]::new($false))
