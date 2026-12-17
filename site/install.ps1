# Installs telegram-mcp and telegram-mcp-login from the latest release on Windows (x64 or ARM64).
#
#   irm https://tgmcp.github.io/install.ps1 | iex
#
# The archive is checked against the release's SHA256SUMS before anything is installed. The
# programs go to %LOCALAPPDATA%\Programs\telegram-mcp, or to $env:TELEGRAM_MCP_INSTALL_DIR when
# it is set, and that folder is added to the user's PATH. A version can be pinned with
# $env:TELEGRAM_MCP_VERSION = 'v0.3.1', as long as that release is still published: only the
# newest release is kept for download.
& {
  $ErrorActionPreference = 'Stop'
  $ProgressPreference = 'SilentlyContinue'

  $repo = 'IxtiyorXaitov/telegram-mcp-rs'
  # The system's processor, not this PowerShell's: ARM64 Windows also runs x64 PowerShell.
  $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
  if ($arch -ne 'ARM64') {
    try {
      if ((Get-CimInstance -ClassName Win32_Processor | Select-Object -First 1).Architecture -eq 12) { $arch = 'ARM64' }
    } catch { }
  }
  $target = switch ($arch) {
    'ARM64' { 'aarch64-pc-windows-msvc' }
    'AMD64' { 'x86_64-pc-windows-msvc' }
    default { throw "there is no build for $arch Windows; see https://github.com/$repo#install" }
  }
  $archive = "telegram-mcp-$target.zip"
  $dir = if ($env:TELEGRAM_MCP_INSTALL_DIR) { $env:TELEGRAM_MCP_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\telegram-mcp' }
  # '0.3.1' means the tag v0.3.1.
  $version = $env:TELEGRAM_MCP_VERSION
  if ($version -and -not $version.StartsWith('v')) { $version = "v$version" }
  $latest = "https://github.com/$repo/releases/latest/download"
  $base = if ($version) { "https://github.com/$repo/releases/download/$version" } else { $latest }
  $release = if ($version) { "release $version" } else { 'the latest release' }

  $tmp = Join-Path ([IO.Path]::GetTempPath()) ("telegram-mcp-" + [Guid]::NewGuid())
  New-Item -ItemType Directory -Path $tmp | Out-Null
  $busy = $false
  try {
    $sums = Join-Path $tmp 'SHA256SUMS'
    try {
      Invoke-WebRequest -UseBasicParsing -Uri "$base/SHA256SUMS" -OutFile $sums
    } catch {
      $failure = $_.Exception.Message
      # Older releases are deleted once a new one is out. If the latest one downloads, the
      # network is fine and the pinned version is gone.
      $gone = $false
      if ($version) {
        try {
          Invoke-WebRequest -UseBasicParsing -Uri "$latest/SHA256SUMS" -OutFile (Join-Path $tmp 'latest')
          $gone = $true
        } catch { }
      }
      if ($gone) {
        throw "$version is no longer available: only the newest release is kept for download. Remove TELEGRAM_MCP_VERSION to install it (https://github.com/$repo/releases/latest)"
      }
      throw "download failed: $base/SHA256SUMS ($failure)"
    }

    $want = $null
    foreach ($line in Get-Content $sums) {
      $parts = $line -split '\s+', 2
      if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $archive) { $want = $parts[0].ToLower() }
    }
    if (-not $want) { throw "$release has no build for $target; see https://github.com/$repo#install" }

    Write-Host "Downloading $archive"
    Invoke-WebRequest -UseBasicParsing -Uri "$base/$archive" -OutFile (Join-Path $tmp $archive)
    $got = (Get-FileHash -Algorithm SHA256 -Path (Join-Path $tmp $archive)).Hash.ToLower()
    if ($got -ne $want) { throw "checksum mismatch for $archive; nothing was installed" }

    Expand-Archive -Path (Join-Path $tmp $archive) -DestinationPath (Join-Path $tmp 'x')
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    # Programs an earlier update moved aside while they were running; those still running stay.
    foreach ($leftover in Get-ChildItem -LiteralPath $dir -Filter 'telegram-mcp*.old') {
      try { Remove-Item -Force -LiteralPath $leftover.FullName } catch { }
    }
    foreach ($bin in 'telegram-mcp.exe', 'telegram-mcp-login.exe') {
      $from = Join-Path $tmp "x\$bin"
      if (-not (Test-Path -LiteralPath $from)) { throw "$bin is missing from the archive" }
      $to = Join-Path $dir $bin
      $new = "$to.new"
      Copy-Item -Force -LiteralPath $from -Destination $new
      if (Test-Path -LiteralPath $to) {
        # Windows refuses to overwrite a running program but lets it be renamed, so the old
        # file moves aside and is deleted now or, if it is still running, on the next update.
        $old = "$to.old"
        if (Test-Path -LiteralPath $old) { $old = "$to.$([Guid]::NewGuid().ToString('N')).old" }
        try {
          Move-Item -Force -LiteralPath $to -Destination $old
        } catch {
          Remove-Item -Force -LiteralPath $new -ErrorAction SilentlyContinue
          throw "cannot replace ${to}: $($_.Exception.Message) Close the programs using it and try again."
        }
        try { Remove-Item -Force -LiteralPath $old } catch { $busy = $true }
      }
      Move-Item -Force -LiteralPath $new -Destination $to
    }
  } finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
  }

  Write-Host "Installed telegram-mcp and telegram-mcp-login ($target) to $dir"
  if ($busy) {
    Write-Host 'The copies that are running keep the old version until they stop: restart your AI app to use the new one.'
  }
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
