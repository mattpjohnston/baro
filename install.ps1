& {
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"

    # PowerShell 5.1 defaults to older TLS versions; GitHub requires TLS 1.2+.
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $Repo = "mattpjohnston/baro"
    $Target = "x86_64-pc-windows-msvc"
    $RawInstallDir = if ($env:BARO_INSTALL_DIR) { $env:BARO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\Baro" }
    $InstallDir = [System.IO.Path]::GetFullPath($RawInstallDir)
    $RootDir = [System.IO.Path]::GetPathRoot($InstallDir)
    if ($InstallDir -ne $RootDir) {
        $InstallDir = $InstallDir.TrimEnd('\', '/')
    }

    function Resolve-LatestTag {
        $headers = @{ "Accept" = "application/vnd.github+json"; "User-Agent" = "baro-installer" }
        try {
            $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers
            if ($latest -and $latest.tag_name) {
                return [string]$latest.tag_name
            }
        } catch {
            $resp = if ($_.Exception.PSObject.Properties["Response"]) { $_.Exception.Response } else { $null }
            if (-not $resp -or [int]$resp.StatusCode -ne 404) {
                throw
            }
        }
        $releases = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases?per_page=20" -Headers $headers
        $published = @($releases | Where-Object { -not $_.draft })
        $stable = @($published | Where-Object { -not $_.prerelease })
        $chosen = if ($stable.Count -gt 0) { $stable[0] } elseif ($published.Count -gt 0) { $published[0] } else { $null }
        if (-not $chosen -or -not $chosen.tag_name) {
            throw "Failed to resolve latest release tag from GitHub."
        }
        return [string]$chosen.tag_name
    }

    function Add-UserPathEntry([string]$Entry) {
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
        if (-not $envKey) {
            throw "Unable to open HKCU\Environment for writing."
        }
        try {
            $raw = $envKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            if ($envKey.GetValueNames() -contains "Path") {
                $kind = $envKey.GetValueKind("Path")
            }
            $parts = @()
            if ($raw) {
                $parts = @([string]$raw -split ";" | Where-Object { $_ })
            }
            $normalizedParts = $parts | ForEach-Object { $_.TrimEnd('\', '/') }
            if ($normalizedParts -inotcontains $Entry) {
                $newValue = (@($parts) + $Entry) -join ";"
                $envKey.SetValue("Path", $newValue, $kind)
                Write-Host "Added $Entry to your User PATH. Open a new terminal to pick it up."
            }
        } finally {
            $envKey.Close()
        }
    }

    if ($env:BARO_VERSION) {
        $Tag = $env:BARO_VERSION.Trim()
        if ($Tag -notmatch '^[vV]') { $Tag = "v$Tag" }
        if ($Tag.StartsWith("V")) { $Tag = "v" + $Tag.Substring(1) }
    } else {
        $Tag = Resolve-LatestTag
    }

    if ($Tag -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$') {
        throw "Invalid release tag '$Tag' (expected vX.Y.Z or vX.Y.Z-pre)."
    }

    $Archive = "baro-$Tag-$Target.zip"
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
    $TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("baro-install-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

    try {
        $ArchivePath = Join-Path $TempDir $Archive
        Write-Host "Downloading $Archive ($Tag)..."
        Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ArchivePath -UseBasicParsing

        $Expected = $null
        $SumsFound = $false
        $SumsPath = Join-Path $TempDir "SHA256SUMS.txt"
        try {
            Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing
            $SumsFound = $true
        } catch {
            $resp = if ($_.Exception.PSObject.Properties["Response"]) { $_.Exception.Response } else { $null }
            if (-not $resp -or [int]$resp.StatusCode -ne 404) {
                throw
            }
        }

        if ($SumsFound) {
            foreach ($line in Get-Content $SumsPath) {
                if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
                    $name = ($Matches[2].Trim() -replace '^\./', '')
                    if ($name -eq $Archive) {
                        $Expected = $Matches[1].ToLowerInvariant()
                        break
                    }
                }
            }
            if (-not $Expected) {
                throw "$Archive missing from SHA256SUMS.txt."
            }
        } else {
            # Releases prior to the unified contract shipped sibling <archive>.sha256 files.
            $SingleShaPath = Join-Path $TempDir "$Archive.sha256"
            Invoke-WebRequest -Uri "$BaseUrl/$Archive.sha256" -OutFile $SingleShaPath -UseBasicParsing
            $FirstLine = Get-Content $SingleShaPath | Select-Object -First 1
            if ($FirstLine -and $FirstLine.Trim() -match '^([0-9a-fA-F]{64})(?:\s|$)') {
                $Expected = $Matches[1].ToLowerInvariant()
            }
        }

        if (-not $Expected) {
            throw "Invalid or missing SHA-256 checksum for $Archive."
        }

        $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($Actual -ne $Expected) {
            throw "SHA-256 mismatch for $Archive.`n  expected: $Expected`n  actual:   $Actual"
        }

        $ExtractDir = Join-Path $TempDir "extract"
        Expand-Archive -Path $ArchivePath -DestinationPath $ExtractDir -Force
        $PkgDir = Join-Path $ExtractDir "baro-$Tag-$Target"
        if (-not (Test-Path $PkgDir)) { $PkgDir = $ExtractDir }

        foreach ($exe in @("baro.exe", "barod.exe", "baro-gui.exe")) {
            if (-not (Test-Path (Join-Path $PkgDir $exe) -PathType Leaf)) {
                throw "Extracted package is missing $exe."
            }
        }
        $TrayHelperPath = Join-Path $PkgDir "baro-tray.exe"
        if ((Test-Path $TrayHelperPath) -and -not (Test-Path $TrayHelperPath -PathType Leaf)) {
            throw "Extracted package contains invalid baro-tray.exe entry."
        }
        $PairHelperPath = Join-Path $PkgDir "baro-net-pair.exe"
        if ((Test-Path $PairHelperPath) -and -not (Test-Path $PairHelperPath -PathType Leaf)) {
            throw "Extracted package contains invalid baro-net-pair.exe entry."
        }

        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
        $BackupDir = Join-Path $InstallDir (".baro-backup-" + [System.Guid]::NewGuid().ToString("N"))
        New-Item -ItemType Directory -Path $BackupDir -Force | Out-Null
        $Swapped = @()

        try {
            try {
                foreach ($item in Get-ChildItem -Path $PkgDir -Force) {
                    $dest = Join-Path $InstallDir $item.Name
                    $bak = $null
                    if (Test-Path $dest) {
                        $bak = Join-Path $BackupDir $item.Name
                        Move-Item -Path $dest -Destination $bak -Force
                    }
                    # Track before Copy-Item so rollback restores moved originals if copy fails.
                    $Swapped += [PSCustomObject]@{ Dest = $dest; Backup = $bak }
                    Copy-Item -Path $item.FullName -Destination $dest -Recurse -Force
                }
            } catch {
                foreach ($entry in $Swapped) {
                    if (Test-Path $entry.Dest) {
                        Remove-Item -Path $entry.Dest -Recurse -Force -ErrorAction SilentlyContinue
                    }
                    if ($entry.Backup -and (Test-Path $entry.Backup)) {
                        Move-Item -Path $entry.Backup -Destination $entry.Dest -Force -ErrorAction SilentlyContinue
                    }
                }
                throw "Failed to replace files in $InstallDir (close running baro, baro-gui, barod, or baro-net-pair processes and retry). $($_.Exception.Message)"
            }
        } finally {
            if (Test-Path $BackupDir) {
                Remove-Item -Path $BackupDir -Recurse -Force -ErrorAction SilentlyContinue
            }
        }

        Add-UserPathEntry $InstallDir

        $StartMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
        if (Test-Path $StartMenuDir) {
            $ShortcutPath = Join-Path $StartMenuDir "Baro.lnk"
            $Shell = New-Object -ComObject WScript.Shell
            $Shortcut = $Shell.CreateShortcut($ShortcutPath)
            $Shortcut.TargetPath = Join-Path $InstallDir "baro-gui.exe"
            $Shortcut.WorkingDirectory = $InstallDir
            $Shortcut.Description = "Baro system and workload monitor"
            $Shortcut.Save()
        }

        $VersionOutput = & (Join-Path $InstallDir "baro.exe") --version
        Write-Host "Installed $VersionOutput to $InstallDir"
        Write-Host "Note: Windows builds are currently unsigned. SmartScreen may warn on first launch."
        if ($env:BARO_INSTALL_SERVICE -eq "1") {
            & (Join-Path $InstallDir "baro.exe") server install
        } else {
            Write-Host "To keep 30-day history running across logins, run: baro.exe server install"
        }
    } finally {
        if (Test-Path $TempDir) {
            Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}
