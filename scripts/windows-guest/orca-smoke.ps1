# cctabs on Orca for Windows: the command set end to end, from the SSH session.
# Prerequisites: orca-setup.ps1 and orca-start.ps1 have run, a console session is logged in, Claude
# is signed in and its one-time Bypass Permissions question has been answered once by hand, and
# C:\Users\dev\orca-proj is a git repo Orca knows (orca repo add). ASCII only, on purpose.
# Results: C:\Users\dev\cctabs-orca-in\smoke.txt, one line per step with its time and exit code.
$ProgressPreference = "SilentlyContinue"
$env:CCTABS_TERMINAL = "orca"
$dir = "C:\Users\dev\orca-proj"
$o = "C:\Users\dev\cctabs-orca-in\smoke.txt"
# A fresh name per run: resume by name refuses when two sessions share one, which a rerun would cause.
$a = "smoke-" + (Get-Date -Format "HHmmss")
$b = "$a-b"
Remove-Item $o -ErrorAction SilentlyContinue
function Cct($name, [string[]]$a) {
  $t0 = Get-Date
  $r = & C:\tools\bin\cctabs.cmd @a 2>&1 | Out-String
  $ms = [int]((Get-Date) - $t0).TotalMilliseconds
  $text = (($r -replace "\x1b\[[0-9;]*m", "") -split "`r?`n" | Where-Object { $_ -notmatch '^(At C:|\+ |    \+ |\s*$)' }) -join " / "
  [IO.File]::AppendAllText($o, "$name [$ms ms] exit $LASTEXITCODE :: $text`r`n", [Text.UTF8Encoding]::new($false))
}
Cct "doctor" @("doctor")
Cct "new" @("new", $a, $dir, "--background", "--prompt", "Reply with exactly SMOKE-A")
Start-Sleep 10
Cct "send" @("send", $a, "--verify", "Reply with exactly SMOKE-SEND")
Cct "rename" @("rename", $a, $b)
Cct "fork" @("fork", $b, "--name", "$b-fork", "--background")
Cct "send-fork" @("send", "$b-fork", "--verify", "Reply with exactly SMOKE-FORK")
Cct "sessions" @("sessions")
Cct "suspend" @("suspend", $b)
Cct "wake" @("send", $b, "--verify", "Reply with exactly SMOKE-WAKE")
Cct "close-fork" @("close", "$b-fork")
Cct "close" @("close", $b)
Cct "resume" @("resume", $b, $dir)
Cct "send-resumed" @("send", $b, "--verify", "Reply with exactly SMOKE-RESUMED")
Cct "close-end" @("close", $b)
Cct "list" @("list")
