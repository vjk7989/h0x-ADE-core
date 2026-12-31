$ErrorActionPreference = "Stop"
$here = Split-Path $MyInvocation.MyCommand.Path
$env:SCOOP = "$env:RUNNER_TEMP\scoop"
Invoke-WebRequest -UseBasicParsing https://get.scoop.sh -OutFile "$env:RUNNER_TEMP\get.ps1"
& "$env:RUNNER_TEMP\get.ps1" -RunAsAdmin -ScoopDir $env:SCOOP
$env:PATH = "$env:SCOOP\shims;$env:PATH"
$src = "$env:RUNNER_TEMP\bucket"; New-Item -ItemType Directory -Force "$src\bucket" | Out-Null
function Save($from, $name) { Remove-Item "$src\bucket\*"; git -C $src rm -rq --cached --ignore-unmatch bucket; Copy-Item "$here\$from\hyper-0x-ade.json" "$src\bucket\" -Force; git -C $src add -A; git -C $src -c user.name=t -c user.email=t@example.invalid commit -qm $name; if ($LASTEXITCODE) { throw "commit $name" } }
git init -q -b main $src
Save old old
$app = "$env:SCOOP\apps\hyper-0x-ade\current"
function Is($want, $what) { $v = & "$env:SCOOP\shims\h0x-ade.exe" --version | Out-String; if ($v.Trim() -ne "h0x-ade $want") { throw "${what}: '$v'" }; if (Test-Path "$app\h0x-ade.svg") { throw "${what}: the app would update itself" }; "ok   ${what}: $($v.Trim())" }
function Starts($what) {
  $env:H0X_ADE_HOME = "$env:RUNNER_TEMP\ade-$what"; $env:H0X_CORE_SESSION = "scoop"; $env:HC_SESSION = "scoop"
  New-Item -ItemType Directory -Force $env:H0X_ADE_HOME | Out-Null
  $p = Start-Process "$app\h0x-ade.exe" -PassThru; Start-Sleep 12
  if ($p.HasExited) { throw "${what}: the app ended with $($p.ExitCode)" }
  "ok   ${what}: the app is open after 12 seconds"; Stop-Process $p -Force; $p.WaitForExit()
}
scoop bucket add hyper-0x ("file:///" + $src.Replace("\", "/"))
scoop install hyper-0x/hyper-0x-ade; Is 0.1.56 "old version"
Save new new
scoop update; scoop update hyper-0x-ade; Is 0.1.61 update; Starts update
if (-not (Get-ChildItem "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\Scoop Apps" -Filter "Hyper-0x ADE.lnk")) { throw "no Start menu entry" }
scoop uninstall hyper-0x-ade
if (Test-Path "$env:SCOOP\apps\hyper-0x-ade") { throw "uninstall left files" }; "ok   uninstall"
scoop install hyper-0x/hyper-0x-ade; Is 0.1.61 fresh; Starts fresh
# The release check finds the version and its checksum by itself.
$out = & "$env:SCOOP\apps\scoop\current\bin\checkver.ps1" hyper-0x-ade -Dir "$src\bucket" *>&1 | Out-String; $out
if ($out -notmatch "0\.1\.55") { throw "checkver" }
"ALL PASS"
