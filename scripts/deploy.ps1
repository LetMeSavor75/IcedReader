# Build a release exe and deploy it to %USERPROFILE%\App\IcedReader.
# Data next to the deployed exe (data/) is left untouched.
param(
  [string]$TargetDir = (Join-Path $env:USERPROFILE "App\IcedReader")
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$machine = [System.Environment]::GetEnvironmentVariable("Path", "Machine")
$user = [System.Environment]::GetEnvironmentVariable("Path", "User")
$env:Path = "$machine;$user;$env:USERPROFILE\.cargo\bin"

if (-not (Get-Command npm -ErrorAction SilentlyContinue)) {
  throw "npm was not found in PATH."
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path -LiteralPath $vswhere)) {
  throw "vswhere.exe was not found. Install VS Build Tools with C++."
}
$vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) { throw "VS Build Tools with C++ is not installed." }

cmd /c "`"$vs\VC\Auxiliary\Build\vcvars64.bat`" && set" | ForEach-Object {
  if ($_ -match "^([^=]+)=(.*)$") {
    Set-Item -Path "Env:$($matches[1])" -Value $matches[2]
  }
}

$conf = Get-Content (Join-Path $root "src-tauri\tauri.conf.json") -Raw -Encoding UTF8 | ConvertFrom-Json
$version = $conf.version

Write-Host "Building IcedReader $version (release, no bundle) ..."
& npm run tauri -- build --no-bundle
if ($LASTEXITCODE -ne 0) {
  throw "tauri build failed (exit $LASTEXITCODE)."
}

$rawExe = Join-Path $root "target\release\IcedReader.exe"
if (-not (Test-Path -LiteralPath $rawExe)) {
  throw "Build output not found: $rawExe"
}
$distExe = Join-Path $root "target\release\IcedReader-$version-windows-x64.exe"
Copy-Item -Force -LiteralPath $rawExe -Destination $distExe

New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
$exePath = Join-Path $TargetDir "IcedReader.exe"

$running = @(Get-Process -Name "IcedReader" -ErrorAction SilentlyContinue | Where-Object {
  try { $_.Path -and ($_.Path -ieq $exePath) } catch { $false }
})
if ($running.Count -gt 0) {
  Write-Host "Closing running IcedReader at $exePath ..."
  foreach ($p in $running) {
    try { [void]$p.CloseMainWindow() } catch {}
  }
  $running | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
  $left = @(Get-Process -Name "IcedReader" -ErrorAction SilentlyContinue | Where-Object {
    try { $_.Path -and ($_.Path -ieq $exePath) } catch { $false }
  })
  if ($left.Count -gt 0) {
    $left | Stop-Process -Force
    Start-Sleep -Milliseconds 300
  }
}

Copy-Item -Force -LiteralPath $distExe -Destination $exePath
Write-Host "Deployed IcedReader $version -> $exePath"
