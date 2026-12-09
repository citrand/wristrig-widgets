param(
    [string]$WristRigDir = "C:\Dev\wristrig",
    [switch]$PackageZip
)

$ErrorActionPreference = "Stop"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

Push-Location $PSScriptRoot
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $widgets = @(
        @{ Id = "keyboard"; Bin = "wristrig-keyboard.exe"; Dir = "keyboard" },
        @{ Id = "desktop";  Bin = "wristrig-desktop.exe";  Dir = "desktop" },
        @{ Id = "media";    Bin = "wristrig-media.exe";    Dir = "media" },
        @{ Id = "obs";      Bin = "wristrig-obs.exe";      Dir = "obs" },
        @{ Id = "notify";   Bin = "wristrig-notify.exe";   Dir = "notify" },
        @{ Id = "alarm";    Bin = "wristrig-alarm.exe";    Dir = "alarm" }
    )

    foreach ($w in $widgets) {
        $dst = Join-Path $WristRigDir "apps\$($w.Id)"
        New-Item -ItemType Directory -Force -Path $dst | Out-Null
        Copy-Item -Force ".\target\release\$($w.Bin)" (Join-Path $dst $w.Bin)
        Copy-Item -Force ".\$($w.Dir)\app.json" (Join-Path $dst "app.json")
        $layoutsSrc = ".\$($w.Dir)\layouts"
        if (Test-Path $layoutsSrc) {
            $layoutsDst = Join-Path $dst "layouts"
            New-Item -ItemType Directory -Force -Path $layoutsDst | Out-Null
            Copy-Item -Force "$layoutsSrc\*.json" $layoutsDst
        }
        Write-Host "Deployed $($w.Id) -> $dst"

        if ($PackageZip) {
            $distDir = Join-Path $PSScriptRoot "dist"
            New-Item -ItemType Directory -Force -Path $distDir | Out-Null
            $zipPath = Join-Path $distDir "wristrig-$($w.Id).zip"
            if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
            Compress-Archive -Path $dst -DestinationPath $zipPath
            Write-Host "Packaged $zipPath"
        }
    }
} finally {
    Pop-Location
}
