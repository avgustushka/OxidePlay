param(
    [switch]$SkipBuild,
    [string]$Version = "0.1.0"
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

try {
    if (-not $SkipBuild) {
        $CargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
        if (Test-Path $CargoBin) {
            $env:PATH = "$CargoBin;$env:PATH"
        }
        Write-Host "Building OxidePlay release binary..."
        cargo build --release
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release failed with exit code $LASTEXITCODE"
        }
    }

    $ExePath = Join-Path $RepoRoot "target\release\oxideplay.exe"
    if (-not (Test-Path $ExePath)) {
        throw "Release binary not found at $ExePath"
    }

    $PackageName = "oxideplay-v$Version-windows-x86_64"
    $DistRoot = Join-Path $RepoRoot "dist"
    $StageDir = Join-Path $DistRoot $PackageName
    $ZipPath = Join-Path $DistRoot "$PackageName.zip"
    $ShaPath = Join-Path $DistRoot "$PackageName.sha256"

    if (Test-Path $StageDir) {
        Remove-Item -Recurse -Force $StageDir
    }
    if (Test-Path $ZipPath) {
        Remove-Item -Force $ZipPath
    }
    if (Test-Path $ShaPath) {
        Remove-Item -Force $ShaPath
    }

    New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

    Copy-Item $ExePath (Join-Path $StageDir "oxideplay.exe")
    Copy-Item (Join-Path $RepoRoot "README.md") (Join-Path $StageDir "README.md")
    Copy-Item (Join-Path $RepoRoot "README.en.md") (Join-Path $StageDir "README.en.md")
    Copy-Item (Join-Path $RepoRoot "LICENSE-MIT") (Join-Path $StageDir "LICENSE-MIT")
    Copy-Item (Join-Path $RepoRoot "LICENSE-APACHE") (Join-Path $StageDir "LICENSE-APACHE")

    $LowPowerBat = @(
        "@echo off",
        "start """" ""%~dp0oxideplay.exe"" gui --low-power"
    ) -join "`r`n"
    [System.IO.File]::WriteAllText((Join-Path $StageDir "Start-OxidePlay-LowPower.bat"), "$LowPowerBat`r`n", [System.Text.Encoding]::ASCII)

    Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath -Force

    $Hash = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $ShaLine = "$Hash  $PackageName.zip`r`n"
    [System.IO.File]::WriteAllText($ShaPath, $ShaLine, [System.Text.Encoding]::ASCII)

    $ZipSize = (Get-Item $ZipPath).Length
    Write-Host "Packaged: $ZipPath ($ZipSize bytes)"
    Write-Host "SHA-256 : $Hash"
}
finally {
    Pop-Location
}
