# Install or reinstall Coalesce on Windows. In PowerShell:
#
#   irm https://raw.githubusercontent.com/TheLukeler/Coalesce/main/scripts/install-windows.ps1 | iex
#
# Downloading this way skips the SmartScreen warning that a browser download
# triggers, because Coalesce.exe is not code-signed.
$ErrorActionPreference = 'Stop'
$url = 'https://github.com/TheLukeler/Coalesce/releases/latest/download/Coalesce.exe'
$tmp = Join-Path $env:TEMP 'Coalesce-setup.exe'

Write-Host 'Downloading Coalesce...'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
Invoke-WebRequest -Uri $url -OutFile $tmp -UseBasicParsing

# Running it installs it: it copies itself into your own Programs folder,
# adds a Start menu entry, and starts from there.
Start-Process -FilePath $tmp
Write-Host 'Coalesce is installing. Look for its icon in the notification area by the clock.'
