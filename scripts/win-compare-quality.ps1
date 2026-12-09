<#
.SYNOPSIS
    Captures visual screenshots (and PSNR/SSIM via ffmpeg.exe if present) comparing
    NATIVIS_VIDEO_DOWNSCALE=cpu (swscale AREA) vs NATIVIS_VIDEO_DOWNSCALE=gpu (D3D11 VideoProcessor).
.DESCRIPTION
    Windows PowerShell 5.1 compatible, pure ASCII, no global state changes.
    Works best with a static/single-frame or identical-loop 4K clip on a 1080p monitor.
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\win-compare-quality.ps1 -NativisExe .\nativis.exe -Clip .\static_4k_card.mp4
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$NativisExe,
    [Parameter(Mandatory = $true)]
    [string]$Clip,
    [int]$SettleSec = 5,
    [string]$OutDir = "quality-compare"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$NativisExe = (Resolve-Path -LiteralPath $NativisExe).Path
$Clip = (Resolve-Path -LiteralPath $Clip).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path -LiteralPath $OutDir).Path

function Capture-Mode([string]$ModeName, [string]$OutPng, [string]$LogFile) {
    $savedDs = [System.Environment]::GetEnvironmentVariable("NATIVIS_VIDEO_DOWNSCALE", "Process")
    $savedZc = [System.Environment]::GetEnvironmentVariable("NATIVIS_D3D11_ZERO_COPY", "Process")
    $proc = $null
    try {
        [System.Environment]::SetEnvironmentVariable("NATIVIS_VIDEO_DOWNSCALE", $ModeName, "Process")
        [System.Environment]::SetEnvironmentVariable("NATIVIS_D3D11_ZERO_COPY", "0", "Process")
        $proc = Start-Process -FilePath $NativisExe -ArgumentList @($Clip) -RedirectStandardError $LogFile -PassThru
        Start-Sleep -Seconds $SettleSec

        $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
        $bmp = New-Object System.Drawing.Bitmap($bounds.Width, $bounds.Height)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        try {
            $g.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)
            $bmp.Save($OutPng, [System.Drawing.Imaging.ImageFormat]::Png)
        } finally {
            $g.Dispose()
            $bmp.Dispose()
        }
    } finally {
        if ($null -ne $proc -and (-not $proc.HasExited)) {
            try { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue } catch {}
        }
        [System.Environment]::SetEnvironmentVariable("NATIVIS_VIDEO_DOWNSCALE", $savedDs, "Process")
        [System.Environment]::SetEnvironmentVariable("NATIVIS_D3D11_ZERO_COPY", $savedZc, "Process")
    }
}

$cpuPng = Join-Path $OutDir "frame_cpu_area.png"
$gpuPng = Join-Path $OutDir "frame_gpu_vpp.png"
Capture-Mode "cpu" $cpuPng (Join-Path $OutDir "cpu.log")
Start-Sleep -Seconds 2
Capture-Mode "gpu" $gpuPng (Join-Path $OutDir "gpu.log")

Write-Host "Saved visual screenshots:"
Write-Host "  CPU swscale AREA:      $cpuPng"
Write-Host "  GPU D3D11VideoProcessor: $gpuPng"

$ff = Get-Command "ffmpeg.exe" -ErrorAction SilentlyContinue
if ($null -ne $ff) {
    Write-Host "Computing PSNR/SSIM via ffmpeg.exe (ensure desktop wallpaper was idle/identical frame)..."
    & $ff.Source -y -i $gpuPng -i $cpuPng -lavfi "[0:v][1:v]ssim;[0:v][1:v]psnr" -f null -
} else {
    Write-Host "ffmpeg.exe not found on PATH; compare $cpuPng vs $gpuPng visually or copy to a machine with ffmpeg."
}
