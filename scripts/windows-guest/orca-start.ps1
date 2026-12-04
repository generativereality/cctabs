$ProgressPreference = "SilentlyContinue"
$exe = "$env:LOCALAPPDATA\Programs\orca\Orca.exe"
$cli = "$env:LOCALAPPDATA\Programs\orca\resources\bin\orca.exe"
$name = "cctabs-start-orca"
$a = New-ScheduledTaskAction -Execute $exe
$p = New-ScheduledTaskPrincipal -UserId "dev" -LogonType Interactive
Register-ScheduledTask -TaskName $name -Action $a -Principal $p -Force | Out-Null
try { Start-ScheduledTask -TaskName $name } finally { Unregister-ScheduledTask -TaskName $name -Confirm:$false }
$ok = $false
for ($i = 0; $i -lt 90 -and -not $ok; $i++) {
  Start-Sleep 2
  $s = & $cli status --json 2>$null | Out-String
  if ($s -match '"reachable":\s*true' -and $s -match '"desktopWindowStatus":\s*"available"') { $ok = $true }
}
"ready: $ok after $($i*2)s"
$s
"orca processes: " + ((Get-CimInstance Win32_Process -Filter "Name='Orca.exe'" | ForEach-Object { "$($_.ProcessId)/$($_.ParentProcessId) " + ($_.CommandLine -replace '^.*Orca\.exe"?\s*','').Substring(0, [Math]::Min(60, ($_.CommandLine -replace '^.*Orca\.exe"?\s*','').Length)) }) -join ' || ')
