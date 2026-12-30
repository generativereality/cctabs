# Install cctabs on Windows: Claude Code tab manager. One program, nothing else needed.
#   irm https://raw.githubusercontent.com/generativereality/cctabs/main/install.ps1 | iex
# Puts cctabs.exe in ~\.local\bin (or $env:CCTABS_INSTALL_DIR), the folder Claude Code's own installer uses, and adds
# that folder to your user PATH if it is missing. Set $env:CCTABS_VERSION = '0.11.2' for a given release.
# ASCII only: Windows PowerShell 5.1 misreads anything else.
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'
  $repo = 'https://github.com/generativereality/cctabs'
  $dir = if ($env:CCTABS_INSTALL_DIR) { $env:CCTABS_INSTALL_DIR } else { Join-Path $env:USERPROFILE '.local\bin' }
  $cpu = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
  $arch = if ($cpu -eq 'ARM64') { 'arm64' } else { 'x64' }
  $from = if ($env:CCTABS_VERSION) { "download/v$($env:CCTABS_VERSION.TrimStart('v'))" } else { 'latest/download' }

  Write-Host "Installing cctabs (win32-$arch) into $dir..."
  $tmp = Join-Path ([IO.Path]::GetTempPath()) "cctabs-$([guid]::NewGuid())"
  New-Item -ItemType Directory -Force $tmp, $dir | Out-Null
  try {
    Invoke-WebRequest -UseBasicParsing "$repo/releases/$from/cctabs-win32-$arch.zip" -OutFile "$tmp\cctabs.zip"
    Expand-Archive "$tmp\cctabs.zip" $tmp -Force
    foreach ($name in 'cctabs.exe', 'cctab.exe') {
      $target = Join-Path $dir $name
      # A running program can't be overwritten, but it can be renamed.
      if (Test-Path $target) {
        Remove-Item "$target.old" -Force -ErrorAction SilentlyContinue
        Move-Item $target "$target.old" -Force
      }
      Copy-Item "$tmp\cctabs.exe" $target
      Remove-Item "$target.old" -Force -ErrorAction SilentlyContinue
    }
  } finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
  }
  Write-Host "Installed cctabs $(& (Join-Path $dir 'cctabs.exe') --version)"

  $has = { param($path) ($path -split ';' | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') }) -contains $dir.TrimEnd('\') }
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
  $user = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
  if (-not (& $has $user) -and -not (& $has ([Environment]::GetEnvironmentVariable('Path', 'Machine')))) {
    $key.SetValue('Path', (@($dir) + @($user -split ';' | Where-Object { $_ }) -join ';'), 'ExpandString')
    # Setting any variable tells running programs that the environment changed.
    [Environment]::SetEnvironmentVariable('CCTABS_PATH_CHANGED', '1', 'User')
    [Environment]::SetEnvironmentVariable('CCTABS_PATH_CHANGED', $null, 'User')
    Write-Host "Added $dir to your user PATH. Terminals that are already open don't have it: quit your terminal and open it again."
  }
  $key.Close()
  if (-not (& $has $env:Path)) { $env:Path = "$dir;$env:Path" }

  Write-Host @"

Next, in Tabby (https://tabby.sh), Orca (https://onorca.dev) or Herdr TUI (https://herdr.dev/tui):
  1. Only in Tabby: run  cctabs install-tabby-plugin  in a Tabby tab, then quit Tabby and open it again
  2. cctabs sessions                       what is running
  3. cctabs new shop C:\path\to\shop       a new tab, with Claude in that folder

So that Claude can use cctabs itself, type these two in Claude Code:
  /plugin marketplace add generativereality/plugins
  /plugin install cctabs@generativereality

Stuck? Run  cctabs doctor  and ask at $repo/issues/new
"@
}
