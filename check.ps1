param($sh)
$line = 'function claude-work { $env:CLAUDE_CONFIG_DIR = "$HOME\.claude-work"; try { claude @args } finally { Remove-Item Env:CLAUDE_CONFIG_DIR } }'
$PSVersionTable.PSVersion.ToString(); $PROFILE
New-Item -Force -ItemType File $PROFILE | Out-Null
Set-Content $PROFILE $line
# a made-up login in the second folder, so the two commands must answer differently
New-Item -Force -ItemType Directory "$HOME\.claude-work" | Out-Null
$utf8 = New-Object System.Text.UTF8Encoding $false
[IO.File]::WriteAllText("$HOME\.claude-work\.credentials.json", '{"claudeAiOauth":{"accessToken":"made-up","refreshToken":"made-up","expiresAt":1893456000000,"scopes":["user:inference","user:profile"],"subscriptionType":"max"}}', $utf8)
[IO.File]::WriteAllText("$HOME\.claude-work\.claude.json", '{"hasCompletedOnboarding":true,"oauthAccount":{"accountUuid":"00000001-0000-4000-8000-000000000001","emailAddress":"work@example.com","organizationUuid":"00000001-0000-4000-8000-000000000001"}}', $utf8)
$inner = "(Get-Command claude).Source; '--- claude-work'; claude-work auth status; '--- variable after: [' + `$env:CLAUDE_CONFIG_DIR + ']'; '--- claude'; claude auth status; '--- arguments'; claude-work --version"
"=== as set by a user: Set-ExecutionPolicy -Scope CurrentUser RemoteSigned"
& $sh -NoProfile -Command "Set-ExecutionPolicy -Scope CurrentUser RemoteSigned -Force" 2>&1 | Out-String
Remove-Item Env:PSExecutionPolicyPreference -ErrorAction SilentlyContinue
& $sh -Command "Get-ExecutionPolicy -List | Out-String; $inner" 2>&1 | Out-String -Width 200
"=== default folder made?"; Get-ChildItem -Force "$HOME" -Filter ".claude*" | Select-Object -ExpandProperty Name
exit 0
