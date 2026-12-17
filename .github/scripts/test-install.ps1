# Usage: test-install.ps1 TARGET   (from the repository root)
#
# Runs site/install.ps1 as a user would, against the latest published release, and checks that
# it installed the TARGET build. Then it updates while both programs are running, which Windows
# only allows by moving the locked files aside, and checks that the next run cleans them up. A
# release made before TARGET was built has no archive for it: then the script must say exactly
# that and stop. Finally, a pinned version that is not published must fail with a clear message.
param([Parameter(Mandatory = $true)][string]$Target)
$ErrorActionPreference = 'Stop'

$script = Get-Content -Raw site/install.ps1
$work = Join-Path ([IO.Path]::GetTempPath()) ("install-test-" + [Guid]::NewGuid())
$dir = Join-Path $work 'bin'
New-Item -ItemType Directory -Path $work | Out-Null
$env:TELEGRAM_MCP_INSTALL_DIR = $dir
Remove-Item Env:TELEGRAM_MCP_VERSION -ErrorAction SilentlyContinue

function Invoke-Native([string]$exe, [string[]]$arguments) {
  & $exe @arguments | Out-Host
  if ($LASTEXITCODE -ne 0) { throw "$exe $arguments exited with $LASTEXITCODE" }
}

# The machine type in the PE header: 0x8664 is x64, 0xAA64 is ARM64.
function Get-Machine([string]$path) {
  $bytes = [IO.File]::ReadAllBytes($path)
  [BitConverter]::ToUInt16($bytes, [BitConverter]::ToInt32($bytes, 0x3C) + 4)
}

$installed = $true
try {
  Invoke-Expression $script
} catch {
  $message = $_.Exception.Message
  Write-Host $message
  if ($message -notlike "*the latest release has no build for $Target*") { throw }
  Write-Host "The latest release has no $Target build yet, and install.ps1 said so."
  $installed = $false
}

if ($installed) {
  $server = Join-Path $dir 'telegram-mcp.exe'
  $login = Join-Path $dir 'telegram-mcp-login.exe'
  $want = if ($Target -like 'aarch64-*') { 0xAA64 } else { 0x8664 }
  if ((Get-Machine $server) -ne $want) { throw "install.ps1 did not install the $Target build" }
  Invoke-Native $server @('--version')
  Invoke-Native $login @('--help')
  if (([Environment]::GetEnvironmentVariable('Path', 'User') -split ';') -notcontains $dir) { throw "$dir was not added to the user's PATH" }

  # Keep both programs running. The keychain helper mode waits for a request on stdin; the setup
  # page serves until it is stopped. Neither needs settings or a network.
  $env:APPDATA = Join-Path $work 'appdata'
  $start = [Diagnostics.ProcessStartInfo]::new($server, '--keychain-helper')
  $start.UseShellExecute = $false
  $start.RedirectStandardInput = $true
  $serverProcess = [Diagnostics.Process]::Start($start)
  $loginProcess = Start-Process -FilePath $login -ArgumentList '--web', '--no-open' -PassThru -RedirectStandardOutput (Join-Path $work 'login.out')
  Start-Sleep -Seconds 3
  if ($serverProcess.HasExited -or $loginProcess.HasExited) { throw 'the programs stopped, so the update would not be tested against running programs' }
  $locked = $false
  try { [IO.File]::OpenWrite($server).Dispose() } catch { $locked = $true }
  if (-not $locked) { throw 'a running telegram-mcp.exe was not locked, so the test proves nothing' }

  Write-Host 'Updating while both programs run'
  Invoke-Expression $script
  if ($serverProcess.HasExited -or $loginProcess.HasExited) { throw 'the update stopped the running programs' }
  if ((Get-Machine $server) -ne $want) { throw 'the update left no working telegram-mcp.exe' }
  Invoke-Native $server @('--version')
  foreach ($bin in 'telegram-mcp.exe', 'telegram-mcp-login.exe') {
    if (-not (Test-Path (Join-Path $dir "$bin.old"))) { throw "the running $bin was not moved aside" }
  }

  $serverProcess.Kill()
  $serverProcess.WaitForExit()
  Stop-Process -Id $loginProcess.Id -Force
  $loginProcess.WaitForExit()
  Write-Host 'Updating again, nothing running'
  Invoke-Expression $script
  $left = @(Get-ChildItem -Path $dir -Filter 'telegram-mcp*.old')
  if ($left.Count -ne 0) { throw "files moved aside were not cleaned up: $($left.Name -join ', ')" }
  Invoke-Native $server @('--version')
}

$env:TELEGRAM_MCP_INSTALL_DIR = Join-Path $work 'old'
$env:TELEGRAM_MCP_VERSION = 'v0.0.1'
try {
  Invoke-Expression $script
  throw 'install.ps1 claims to have installed v0.0.1, which was never published'
} catch {
  Write-Host $_.Exception.Message
  if ($_.Exception.Message -notlike '*v0.0.1 is no longer available*') { throw }
}
Remove-Item Env:TELEGRAM_MCP_VERSION
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
