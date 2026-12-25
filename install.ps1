$ErrorActionPreference = "Stop"

$Dir = Join-Path $env:LOCALAPPDATA "conflux"
New-Item -ItemType Directory -Force -Path $Dir | Out-Null
$Exe = Join-Path $Dir "conflux.exe"
$Download = Join-Path $Dir "conflux.install.exe"
$Old = Join-Path $Dir "conflux.old-install.exe"

Invoke-WebRequest -UseBasicParsing -OutFile $Download `
  -Uri "https://github.com/Byntham/conflux/releases/latest/download/conflux-windows-x86_64.exe"
if ((& $Download --version) -notlike "conflux *") {
  throw "The downloaded file is not a working conflux binary."
}

for ($Try = 1; ; $Try++) {
  try {
    Get-Process conflux -ErrorAction SilentlyContinue | Stop-Process -Force
    if (Test-Path $Exe) { Move-Item -Force $Exe $Old }
    Move-Item $Download $Exe
    break
  } catch {
    if ($Try -ge 20) {
      if (-not (Test-Path $Exe) -and (Test-Path $Old)) { Move-Item $Old $Exe }
      if (Test-Path $Exe) { & $Exe wait }
      throw
    }
    Start-Sleep -Milliseconds 500
  }
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not (($UserPath -split ";") -contains $Dir)) {
  [Environment]::SetEnvironmentVariable("Path", "$UserPath;$Dir", "User")
}
if (-not (($env:Path -split ";") -contains $Dir)) {
  $env:Path = "$env:Path;$Dir"
}

Write-Host "Installed conflux to $Exe."
& $Exe wait
