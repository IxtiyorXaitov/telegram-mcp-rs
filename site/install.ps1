# Installs telegram-mcp and telegram-mcp-login from the latest release on Windows.
#
#   irm https://tgmcp.github.io/install.ps1 | iex
#
# The archive is checked against the release's SHA256SUMS before anything is installed. The
# programs go to %LOCALAPPDATA%\Programs\telegram-mcp, or to $env:TELEGRAM_MCP_INSTALL_DIR when
# it is set, and that folder is added to the user's PATH. A version can be pinned with
# $env:TELEGRAM_MCP_VERSION = 'v0.1.1'.
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'

  $repo = 'IxtiyorXaitov/telegram-mcp-rs'
  $archive = 'telegram-mcp-x86_64-pc-windows-msvc.zip'
  $dir = if ($env:TELEGRAM_MCP_INSTALL_DIR) { $env:TELEGRAM_MCP_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\telegram-mcp' }
  $base = if ($env:TELEGRAM_MCP_VERSION) { "https://github.com/$repo/releases/download/$($env:TELEGRAM_MCP_VERSION)" } else { "https://github.com/$repo/releases/latest/download" }

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ("telegram-mcp-" + [Guid]::NewGuid())
  New-Item -ItemType Directory -Path $tmp | Out-Null
  try {
    Write-Host "Downloading $archive"
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive" -OutFile (Join-Path $tmp $archive)
    Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile (Join-Path $tmp 'SHA256SUMS')

    $want = $null
    foreach ($line in Get-Content (Join-Path $tmp 'SHA256SUMS')) {
      $parts = $line -split '\s+', 2
      if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $archive) { $want = $parts[0].ToLower() }
    }
    if (-not $want) { throw "$archive is not listed in SHA256SUMS" }
    $got = (Get-FileHash -Algorithm SHA256 -Path (Join-Path $tmp $archive)).Hash.ToLower()
    if ($got -ne $want) { throw "checksum mismatch for $archive; nothing was installed" }

    Expand-Archive -Path (Join-Path $tmp $archive) -DestinationPath (Join-Path $tmp 'x')
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    foreach ($bin in 'telegram-mcp.exe', 'telegram-mcp-login.exe') {
      $from = Join-Path $tmp "x\$bin"
      if (-not (Test-Path $from)) { throw "$bin is missing from the archive" }
      Copy-Item -Force $from (Join-Path $dir $bin)
    }
  } finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
  }

  Write-Host "Installed telegram-mcp and telegram-mcp-login to $dir"
  $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
  $entries = if ($userPath) { $userPath -split ';' } else { @() }
  if ($entries -notcontains $dir) {
    $next = if ($userPath) { "$userPath;$dir" } else { $dir }
    [Environment]::SetEnvironmentVariable('Path', $next, 'User')
    Write-Host "Added $dir to your PATH (new terminals pick it up)."
  }
  if (($env:Path -split ';') -notcontains $dir) { $env:Path = "$env:Path;$dir" }
  Write-Host 'Next: telegram-mcp-login --web'
}
