# CI (Windows PowerShell 5.1): what uninstall.ps1 deletes, and which releases the updater tries again,
# in temporary folders, with stand-ins for the scheduled tasks and the process list (so this starts,
# stops and removes nothing real):
#
#   - a program folder shared with other programs, and an Arr folder with something else in it, stay
#     with what isn't Arr's, and everything of Arr's goes; a video among Arr's files stays too, and
#     so does a copy of the database someone made;
#   - a folder whose config.toml isn't Arr's stays as it was;
#   - the updater goes back from a release that never answers, skips it in the hourly runs, tries it
#     again when asked, and keeps one failed copy of each program. One whose files couldn't be put
#     in place was never tried, so the next hourly run tries it.
#
# Usage: powershell -File tests\installer\windows.ps1 path\to\arr.exe path\to\dist     (repository root)
# where dist holds arr-x86_64-pc-windows-msvc.zip and its .sha256.
param($ArrExe, $Dist)
$ErrorActionPreference = 'Stop'
function Fail($m) { Write-Host "FAIL: $m"; exit 1 }
$ArrExe = (Resolve-Path $ArrExe).Path
$Dist = (Resolve-Path $Dist).Path
$w = Join-Path ([IO.Path]::GetTempPath()) ('arr-test-' + [guid]::NewGuid().ToString('N'))
$bin = "$w\shared bin"
$state = "$w\arr state"

# Stand-ins: functions win over the cmdlets of the same name.
$standIns = @'
function Get-ScheduledTask { }
function Stop-ScheduledTask { }
function Start-ScheduledTask { }
function Get-CimInstance { }
'@
Invoke-Expression $standIns

function Fill-Bin {
	New-Item -ItemType Directory -Force $bin | Out-Null
	foreach ($f in 'arr.exe', 'arr.exe.previous', 'arr.exe.failed-0a1b2c3d', 'arr-background.exe', 'arr-background.exe.old-0a1b2c3d',
		'arr-update.ps1', 'arr-update.lock', 'arr-update.failed', 'ngrok.exe') { Set-Content "$bin\$f" 'x' }
}
function Fill-State {
	New-Item -ItemType Directory -Force "$state\secrets", "$state\imports\imp-1", "$state\art" | Out-Null
	Set-Content "$state\config.toml" "[server]`napi_token_file = `"secrets/api_token`""
	foreach ($f in 'secrets\api_token', 'imports\imp-1\settings.json', 'art\1.jpg', 'state.sqlite', 'state.sqlite-wal', 'web.sqlite', 'web.sqlite-shm',
		'oauth.sqlite', 'oauth.sqlite-journal', '.config.toml.tmp-0a1b2c3d4e5f', 'arr.log') { Set-Content "$state\$f" 'x' }
}
function Uninstall { Get-Content uninstall.ps1 -Raw | Invoke-Expression }

$env:ARR_YES = '1'; $env:ARR_REMOVE = 'arr'; $env:ARR_DELETE_DATA = '1'; $env:ARR_INSTALL_STRICT = '1'
$env:ARR_BIN_DIR = $bin; $env:ARR_STATE_DIR = $state; $env:ARR_DRY_RUN = $null
$server = $null; $arr = $null
try {
	Write-Host '== folders that hold other things stay, with those things'
	Fill-Bin; Fill-State
	New-Item -ItemType Directory "$bin\tools", "$state\my films" | Out-Null
	Set-Content "$bin\other.exe" 'mine'; Set-Content "$bin\arr.exe.old-working" 'mine'; Set-Content "$bin\tools\a.txt" 'mine'
	# A link whose target is gone is kept, and doesn't stop the rest.
	New-Item -ItemType Directory "$w\elsewhere" | Out-Null
	New-Item -ItemType Junction -Path "$state\embedded" -Target "$w\elsewhere" | Out-Null
	Remove-Item "$w\elsewhere"
	Set-Content "$state\my films\film.txt" 'mine'; Set-Content "$state\imports\imp-1\film.mkv" 'mine'
	$mine = '.notes.tmp-old', 'oauth.sqlite-copy', 'state.sqlite.backup', 'web.sqlite.old'
	foreach ($f in $mine) { Set-Content "$state\$f" 'mine' }
	$env:ARR_DRY_RUN = '1'
	Uninstall
	$env:ARR_DRY_RUN = $null
	if (-not (Test-Path "$bin\arr.exe") -or -not (Test-Path "$state\config.toml")) { Fail 'a dry run deleted something' }
	Uninstall
	$left = @(Get-ChildItem $bin | ForEach-Object { $_.Name } | Sort-Object) -join ', '
	if ($left -ne 'arr.exe.old-working, ngrok.exe, other.exe, tools') { Fail "the shared program folder holds: $left" }
	if (-not (Test-Path "$bin\tools\a.txt")) { Fail 'a file in a folder next to Arr was deleted' }
	$left = @(Get-ChildItem $state | ForEach-Object { $_.Name } | Sort-Object) -join ', '
	if ($left -ne ((@('embedded', 'imports', 'my films') + $mine | Sort-Object) -join ', ')) { Fail "Arr's folder holds: $left" }
	if (-not (Test-Path "$state\my films\film.txt") -or -not (Test-Path "$state\imports\imp-1\film.mkv")) { Fail 'a file that is not Arr''s was deleted' }

	Write-Host '== folders that hold only Arr go completely'
	[IO.Directory]::Delete("$state\embedded")
	Remove-Item -Recurse -Force $bin, $state
	Fill-Bin; Fill-State
	Uninstall
	if ((Test-Path $bin) -or (Test-Path $state)) { Fail 'a folder of Arr''s own is still there' }

	Write-Host '== another program''s folder with a config.toml stays as it was'
	New-Item -ItemType Directory "$state\secrets" | Out-Null
	Set-Content "$state\config.toml" "[window]`nwidth = 80"; Set-Content "$state\secrets\mine" 'x'
	Uninstall
	if (-not (Test-Path "$state\config.toml") -or -not (Test-Path "$state\secrets\mine")) { Fail 'another program''s folder was emptied' }
	Remove-Item -Recurse -Force $state

	Write-Host '== the updater: back from a release that never answers, which is then left alone'
	$text = Get-Content install.ps1 -Raw
	$i = $text.IndexOf("`ntry {`n`tInstall-Arr")
	if ($i -lt 0) { Fail 'cannot find the end of install.ps1' }
	Invoke-Expression $text.Substring(0, $i) # its functions, without running the installer
	foreach ($t in @(@('192.0.2.7:8787', '192.0.2.7:1'), @('0.0.0.0:8787', '127.0.0.1:1'), @('[::]:8787', '[::1]:1'), @('', '127.0.0.1:1'))) {
		if ((Get-ApiAddress $t[0] 1) -ne $t[1]) { Fail "Get-ApiAddress '$($t[0])' gives $(Get-ApiAddress $t[0] 1)" }
	}
	New-Item -ItemType Directory $bin | Out-Null
	Copy-Item $ArrExe "$bin\arr.exe"; Copy-Item $ArrExe "$bin\arr-background.exe"
	# On an address that isn't 127.0.0.1 (all of 127.* is this computer); the port baked in is wrong.
	& $ArrExe init --state-dir $state --listen 127.0.0.2:8993 | Out-Null
	if ($LASTEXITCODE) { Fail 'arr init' }
	$arr = Start-Process $ArrExe -ArgumentList 'serve', '--config', "`"$state\config.toml`"" -PassThru -WindowStyle Hidden
	$server = Start-Process python -ArgumentList 'tests\installer\relserver.py', '8992', "`"$Dist`"" -PassThru -WindowStyle Hidden
	$up = $false
	for ($n = 0; $n -lt 30 -and -not $up; $n++) { try { $null = Invoke-RestMethod http://127.0.0.2:8993/api/v1/health -TimeoutSec 3; $up = $true } catch { Start-Sleep 1 } }
	if (-not $up) { Fail 'Arr did not start' }
	Write-Updater "$bin\arr-update.ps1" 'newtonharry/Arr' 'x86_64-pc-windows-msvc' $bin $state 8991
	Set-Content "$bin\arr-update.ps1" ($standIns + "`r`n" + (Get-Content "$bin\arr-update.ps1" -Raw)) -Encoding UTF8
	$env:ARR_RELEASES_URL = 'http://127.0.0.1:8992/releases'
	$ps = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
	# As the hourly task runs it, or (-ByHand) as a person does.
	function Update([switch]$ByHand) {
		$a = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', "$bin\arr-update.ps1")
		if ($ByHand) { $a = @($a | Where-Object { $_ -ne '-NonInteractive' }) }
		$said = & $ps @a | Out-String
		Write-Host $said
		return $said
	}
	$wentBack = "v99\.0\.0 didn't start; going back"
	# Open in another program (a virus scanner, say), the second program can't be moved aside.
	$held = [IO.File]::Open("$bin\arr-background.exe", 'Open', 'Read', 'Read')
	try { $said = Update } finally { $held.Close() }
	if ($said -notmatch "couldn't put v99\.0\.0 in place" -or -not (Test-Path "$bin\arr.exe")) { Fail 'the updater did not go back from files it could not swap' }
	# The next run tries it: it never ran, so it isn't a release that doesn't start here.
	$said = Update
	if ($said -notmatch $wentBack) { Fail 'the updater did not go back' }
	if ($said -match "didn't start either") { Fail 'the updater did not find Arr on its own address' }
	$said = Update
	if ($said -notmatch 'it is skipped until a newer one is out' -or $said -match 'updating v') { Fail 'the next hourly run did not skip the release' }
	if ((Get-Content "$state\update-status.json" -Raw | ConvertFrom-Json).state -ne 'failed') { Fail 'the status of a skipped release is not failed' }
	Set-Content "$state\update-by-hand" ''
	if ((Update) -notmatch $wentBack) { Fail 'asked for in the web app, the release was not tried again' }
	if (Test-Path "$state\update-by-hand") { Fail 'the request was left, so every hourly run would try the release again' }
	if ((Update -ByHand) -notmatch $wentBack) { Fail 'run by hand, the updater did not try the release again' }
	foreach ($e in 'arr.exe', 'arr-background.exe') {
		if (@(Get-ChildItem "$bin\$e.failed-*").Count -ne 1) { Fail "more than one failed copy of $e, or none" }
	}
	Write-Host 'windows.ps1: all checks passed'
} finally {
	foreach ($p in $arr, $server) { if ($p) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } }
	Start-Sleep 1
	Remove-Item -Recurse -Force $w -ErrorAction SilentlyContinue
}
