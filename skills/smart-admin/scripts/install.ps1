$ErrorActionPreference = "Stop"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$SkillRoot = Split-Path -Parent $ScriptDir
$Dest = Join-Path $HOME ".agents\skills\smart-admin"

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Dest) | Out-Null
if (Test-Path $Dest) { Remove-Item -Recurse -Force $Dest }
Copy-Item -Recurse -Force $SkillRoot $Dest

$BinDir = Join-Path $HOME ".local\bin"
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
$CmdPath = Join-Path $BinDir "smart.cmd"
$CliPath = Join-Path $Dest "cli\smart.mjs"
"@echo off`r`nnode `"$CliPath`" %*" | Set-Content -Encoding ASCII $CmdPath

Write-Host "[smart] Skill installed -> $Dest"
Write-Host "[smart] CLI command installed -> $CmdPath"
Write-Host "[smart] Add $BinDir to your User PATH, then run:"
Write-Host '  smart auth login --server "http://127.0.0.1:8788" --web-url "http://127.0.0.1:8788" --name "$env:COMPUTERNAME"'
