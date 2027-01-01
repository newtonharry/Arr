# Removes Arr, Plex Media Server, or both, from this PC. In PowerShell:
#
#   irm https://raw.githubusercontent.com/newtonharry/Arr/main/uninstall.ps1 | iex
#
# It asks what to remove, and separately whether to delete each one's data (settings,
# database). Your movie and TV files, and the download folder, are never deleted. In Arr's two
# folders only what Arr put there goes; a folder that holds anything else stays, with it.
# Without questions, from environment variables:
#   ARR_REMOVE        arr, plex or all
#   ARR_DELETE_DATA   1 to delete their data too, 0 to keep it
#   ARR_YES           1 to never ask (removes Arr only, keeping data, unless the two above say otherwise)
#   ARR_DRY_RUN       1 to only show what would be done
#   ARR_BIN_DIR, ARR_STATE_DIR   if Arr isn't where its "Arr" task or the default folders say

function Uninstall-Arr {
	$ErrorActionPreference = 'Stop'
	$BinDir = Join-Path $env:LOCALAPPDATA 'Programs\Arr'
	$StateDir = Join-Path $env:LOCALAPPDATA 'Arr'
	# Arr may be installed elsewhere: its log-on task says where. ARR_BIN_DIR and ARR_STATE_DIR
	# each override only their own folder.
	$a = (Get-ScheduledTask -TaskName 'Arr' -ErrorAction SilentlyContinue).Actions | Select-Object -First 1
	if ($a -and $a.Arguments -match '--config "([^"]+)"') { $StateDir = Split-Path $Matches[1]; $BinDir = Split-Path $a.Execute }
	if ($env:ARR_BIN_DIR) { $BinDir = $env:ARR_BIN_DIR }
	if ($env:ARR_STATE_DIR) { $StateDir = $env:ARR_STATE_DIR }
	$Target = $env:ARR_REMOVE
	$DeleteData = $env:ARR_DELETE_DATA
	$Yes = $env:ARR_YES -eq '1'
	$DryRun = $env:ARR_DRY_RUN -eq '1'

	function Say($m) { Write-Host $m }
	function Step($m) { Write-Host ''; Write-Host "==> $m" -ForegroundColor Cyan }
	function Interactive { -not $Yes -and [Environment]::UserInteractive -and -not [Console]::IsInputRedirected }
	function Confirm($question) {
		if (-not (Interactive)) { return $false }
		return (Read-Host "$question [y/N]") -match '^[Yy]'
	}
	# Runs $action, or only describes it with ARR_DRY_RUN=1.
	function Do-It($what, [scriptblock]$action) {
		if ($DryRun) { Say "  would $what" } else { & $action; Say "  $what" }
	}

	# Why Arr's own subfolder $dir can't be deleted whole, or '' (as remove_dir in uninstall.sh): a
	# folder the config names, a link to somewhere else, a video or another very large file in it.
	function Held($dir) {
		foreach ($n in $named) { if ("$n\".StartsWith("$dir\", [StringComparison]::OrdinalIgnoreCase)) { return "it holds $n, which Arr's config names" } }
		# A link is not looked into: what it points to may be elsewhere, large or not there.
		if ((Get-Item -LiteralPath $dir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { return 'it is a link' }
		try {
			$odd = Get-ChildItem -LiteralPath $dir -Recurse -Force | Where-Object {
				($_.Attributes -band [IO.FileAttributes]::ReparsePoint) -or (-not $_.PSIsContainer -and (
					$_.Extension -match '^\.(mkv|mp4|m4v|avi|mov|wmv|ts|m2ts|mpg|mpeg|webm|iso)$' -or
					($_.Length -gt 500MB -and $_.Name -notmatch '\.(sqlite|db)')))
			} | Select-Object -First 1
		} catch { return "it can't be looked through ($($_.Exception.Message))" }
		if ($odd) { return "$($odd.FullName) is a link, a video or a very large file" }
		return ''
	}
	# Deletes what Arr put in $dir, the names in $own (* allowed), then $dir itself if that was all.
	# Returns $true when $dir is gone (or, with ARR_DRY_RUN=1, would be).
	function Remove-Own($dir, $own) {
		$left = @()
		# config.toml last: if this stops halfway, running it again still knows the folder as Arr's.
		foreach ($i in @(Get-ChildItem -LiteralPath $dir -Force) | Sort-Object { $_.Name -eq 'config.toml' }) {
			$name = $i.Name
			if (-not @($own | Where-Object { $name -like $_ })) { $left += $name; continue }
			$why = if ($i.PSIsContainer) { Held $i.FullName } else { '' }
			if ($why) { Say "  not deleting $($i.FullName): $why; delete it yourself if you're sure"; $left += $name; continue }
			Do-It "delete $($i.FullName)" { Remove-Item -LiteralPath $i.FullName -Recurse -Force }
		}
		if ($left) {
			$more = if ($left.Count -gt 5) { " and $($left.Count - 5) more" } else { '' }
			Say "  kept ${dir}: it still holds $(@($left | Select-Object -First 5) -join ', ')$more"
			return $false
		}
		Do-It "delete $dir" { Remove-Item -LiteralPath $dir -Force }
		return $true
	}

	# ------------------------------------------------------------ what's here

	$arrTask = Get-ScheduledTask -TaskName 'Arr' -ErrorAction SilentlyContinue
	$updateTask = Get-ScheduledTask -TaskName 'Arr update' -ErrorAction SilentlyContinue
	$tunnelTask = Get-ScheduledTask -TaskName 'Arr tunnel' -ErrorAction SilentlyContinue
	$ngrokYml = Join-Path $StateDir 'ngrok.yml'
	$arrHere = $arrTask -or (Test-Path (Join-Path $BinDir 'arr.exe')) -or (Test-Path (Join-Path $StateDir 'config.toml'))
	$downloads = $null
	$config = Join-Path $StateDir 'config.toml'
	if (Test-Path $config) {
		$m = Select-String -Path $config -Pattern '^download_dir = "(.*)"$' | Select-Object -First 1
		if ($m) { $downloads = $m.Matches[0].Groups[1].Value -replace '\\\\', '\' }
	}
	# The folders the config names (libraries, downloads), for Held.
	$named = @(if (Test-Path $config) {
		[regex]::Matches([IO.File]::ReadAllText($config), '"((?:[^"\\\r\n]|\\.)*)"|''([^''\r\n]*)''') |
			ForEach-Object { ($_.Groups[1].Value -replace '\\\\', '\') + $_.Groups[2].Value } |
			ForEach-Object { ($_ -replace '/', '\').TrimEnd('\') } |
			Where-Object { $_ -match '^([A-Za-z]:\\|\\\\)' -and (Test-Path -LiteralPath $_ -PathType Container) }
	})
	# Is $StateDir really Arr's? (ARR_STATE_DIR may name any folder.)
	$stateIsArrs = ($StateDir -eq (Join-Path $env:LOCALAPPDATA 'Arr')) -or (Test-Path (Join-Path $StateDir 'state.sqlite')) -or
		((Test-Path $config) -and [bool](Select-String -Path $config -Pattern '^\s*api_token_file\s*=' -Quiet))
	# Plex's installer registers itself for "Apps & features"; its uninstaller asks for admin itself.
	$plex = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
		'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
		'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
		Where-Object { $_.DisplayName -like 'Plex Media Server*' } | Select-Object -First 1
	$plexData = Join-Path $env:LOCALAPPDATA 'Plex Media Server'
	$plexKey = 'HKCU:\Software\Plex, Inc.\Plex Media Server'

	Say 'Found on this PC:'
	if ($arrHere) { Say "  Arr: $BinDir, data in $StateDir" } else { Say '  Arr: not installed' }
	if ($plex) { Say "  Plex Media Server: $($plex.DisplayName), data in $plexData" } else { Say '  Plex Media Server: not installed' }

	# ------------------------------------------------------------ what to remove

	if (-not $Target) {
		if (-not (Interactive)) { $Target = 'arr' }
		else {
			Say ''
			Say 'What should be removed?'
			Say '  1) Arr'
			Say '  2) Plex Media Server'
			Say '  3) Both'
			$a = Read-Host 'Choose 1, 2 or 3 [1]'
			$Target = switch ($a) { '' { 'arr' } '1' { 'arr' } '2' { 'plex' } '3' { 'all' } default { throw 'nothing chosen; nothing was changed' } }
		}
	}
	$doArr = ($Target -eq 'arr' -or $Target -eq 'all') -and $arrHere
	$doPlex = ($Target -eq 'plex' -or $Target -eq 'all') -and $plex
	if (($Target -eq 'arr' -or $Target -eq 'all') -and -not $arrHere) { Say "Arr isn't installed here." }
	if (($Target -eq 'plex' -or $Target -eq 'all') -and -not $plex) { Say "Plex isn't installed here." }
	if (-not $doArr -and -not $doPlex) { Say 'Nothing to remove.'; return }

	$arrData = $false; $plexWipe = $false
	if ($doArr -and $stateIsArrs -and (Test-Path $StateDir)) {
		$arrData = if ($DeleteData) { $DeleteData -eq '1' } else { Confirm "Also delete Arr's settings, secrets and database in ${StateDir}?" }
	}
	if ($doPlex) {
		$plexWipe = if ($DeleteData) { $DeleteData -eq '1' } else { Confirm "Also delete Plex's own data (its library database, watch history, posters and settings)?" }
	}

	Say ''
	Say 'This will:'
	if ($doArr) { Say "  - stop and remove Arr$(if ($arrData) { ', and delete its data' } else { ', keeping its data' })" }
	if ($doPlex) { Say "  - remove Plex Media Server$(if ($plexWipe) { ', and delete its data' } else { ', keeping its data' })" }
	Say "  - keep your movie and TV files$(if ($downloads) { ", and the download folder $downloads" })"
	if ((Interactive) -and -not (Confirm 'Go ahead?')) { throw 'nothing was changed' }

	# ------------------------------------------------------------ Arr

	if ($doArr) {
		Step 'Removing Arr'
		foreach ($t in @($arrTask, $updateTask, $tunnelTask) | Where-Object { $_ }) {
			Do-It "remove the task `"$($t.TaskName)`"" {
				Stop-ScheduledTask -TaskName $t.TaskName -ErrorAction SilentlyContinue
				# An install that starts at boot gave you control of its tasks; if Windows still says no, an administrator is needed.
				try { Unregister-ScheduledTask -TaskName $t.TaskName -Confirm:$false }
				catch { throw "couldn't remove the task `"$($t.TaskName)`" ($($_.Exception.Message)); run this again in a PowerShell opened as administrator" }
			}
		}
		# Arr's programs, ngrok installed beside them, and an ngrok running Arr's tunnel.
		$running = Get-CimInstance Win32_Process -Filter "Name = 'arr-background.exe' OR Name = 'arr.exe' OR Name = 'ngrok.exe'" -ErrorAction SilentlyContinue |
			Where-Object {
				($_.ExecutablePath -and $_.ExecutablePath.StartsWith($BinDir, [StringComparison]::OrdinalIgnoreCase)) -or
				($_.Name -eq 'ngrok.exe' -and $_.CommandLine -and $_.CommandLine.Contains($ngrokYml))
			}
		foreach ($p in $running) {
			Do-It "stop $($p.Name) (process $($p.ProcessId))" { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
		}
		$binGone = $true
		if (Test-Path $BinDir) {
			if (-not $DryRun) { Start-Sleep -Milliseconds 500 }
			$hex = '[0-9a-f]' * 8 # what Arr's own names end in, not a copy you named yourself
			$own = @('arr-update.ps1', 'arr-update.lock', 'arr-update.failed')
			foreach ($e in 'arr.exe', 'arr-background.exe', 'ngrok.exe') {
				$own += @($e, "$e.new", "$e.previous", "$e.old-$hex", "$e.previous.old-$hex", "$e.failed-$hex")
			}
			# Arr installs ngrok next to itself; in a folder shared with other programs it may be yours.
			$others = @(Get-ChildItem -LiteralPath $BinDir -Force | Where-Object { $name = $_.Name; -not @($own | Where-Object { $name -like $_ }) })
			if ($others) { $own = @($own | Where-Object { $_ -ne 'ngrok.exe' }) }
			$binGone = Remove-Own $BinDir $own
		}
		$key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
		$path = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
		$kept = ($path -split ';') | Where-Object { $_ -and $_ -ne $BinDir }
		# A folder that stays, with other programs in it, stays on your PATH too.
		if ($binGone -and ($path -split ';') -contains $BinDir) {
			Do-It "take $BinDir off your PATH" {
				$key.SetValue('Path', ($kept -join ';'), 'ExpandString')
				[Environment]::SetEnvironmentVariable('ARR_INSTALLER_REFRESH', $null, 'User')
			}
		}
		$key.Close()
		if ($arrData) {
			$own = @('config.toml', 'config.toml.new', 'config.toml.failed', 'config.toml.before-indexers',
				'secrets', 'imports', 'art', 'embedded', 'rerun-backup',
				'active-import.json', 'default-indexers', 'ngrok.yml', 'setup-choices', 'setup-unfinished', 'setup.lock',
				'arr.log', 'arr.log.old', 'tunnel.log', 'update.log', 'update-status.json', 'update-status.json.new',
				'update-requested', 'update-by-hand')
			# The databases with SQLite's own files next to them, not a copy you made (state.sqlite.backup).
			foreach ($d in 'state.sqlite', 'web.sqlite', 'oauth.sqlite') { $own += @($d, "$d-wal", "$d-shm", "$d-journal") }
			# What an interrupted write leaves: .NAME.tmp- and 12 hex digits (src/fsutil.rs).
			$own += '.*.tmp-' + '[0-9a-f]' * 12
			$null = Remove-Own $StateDir $own
		} elseif (-not $stateIsArrs -and (Test-Path $StateDir)) {
			Say "  kept ${StateDir}: it doesn't look like Arr's folder"
		} elseif (Test-Path $StateDir) {
			Say "  kept $StateDir (delete it yourself, or run this again with `$env:ARR_DELETE_DATA = '1')"
		}
	}

	# ------------------------------------------------------------ Plex

	if ($doPlex) {
		Step 'Removing Plex Media Server'
		$plexProcs = Get-Process 'Plex Media Server', 'PlexScriptHost', 'Plex Tuner Service', 'Plex Update Service' -ErrorAction SilentlyContinue
		foreach ($pp in $plexProcs) {
			Do-It "stop $($pp.ProcessName)" { Stop-Process -Id $pp.Id -Force -ErrorAction SilentlyContinue }
		}
		$cmd = [string]$plex.UninstallString
		$exe = if ($cmd -match '^"([^"]+)"') { $Matches[1] } else { ($cmd -split ' ')[0] }
		Do-It "run Plex's uninstaller ($exe; Windows asks for permission)" {
			$p = Start-Process $exe -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait -PassThru
			if ($p.ExitCode -ne 0) { throw "Plex's uninstaller stopped with code $($p.ExitCode)" }
		}
		if ($plexWipe) {
			if (Test-Path $plexData) { Do-It "delete $plexData (Plex's library database and settings)" { Remove-Item -Recurse -Force $plexData } }
			if (Test-Path $plexKey) { Do-It "delete Plex's settings in the registry" { Remove-Item -Recurse -Force $plexKey } }
		} elseif (Test-Path $plexData) {
			Say "  kept Plex's data in $plexData (it's used again if you reinstall Plex)"
		}
	}

	Say ''
	Say 'Done. Your movie and TV files are untouched.'
	if ($DryRun) { Say '(This was a dry run: nothing was changed.)' }
}

try {
	Uninstall-Arr
} catch {
	Write-Host "error: $($_.Exception.Message)" -ForegroundColor Red
	if ($env:ARR_INSTALL_STRICT -eq '1') { throw }
}
