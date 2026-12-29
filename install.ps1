# Compile Toolbelt en release et l'installe dans %LOCALAPPDATA%\Toolbelt.
#
# Pourquoi ne pas juste lancer depuis target\release : le chemin enregistré
# pour le démarrage automatique doit être stable. Un cargo clean ou un
# déplacement du dossier casserait le démarrage en silence.

$ErrorActionPreference = "Stop"

$dest = Join-Path $env:LOCALAPPDATA "Toolbelt"
$exe  = Join-Path $dest "toolbelt.exe"
$env:CARGO_TARGET_DIR = Join-Path $PSScriptRoot "target"

Write-Host "Compilation en release..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "la compilation a échoué" }

$built = Join-Path $PSScriptRoot "target\release\toolbelt.exe"
if (-not (Test-Path $built)) { throw "binaire introuvable : $built" }

# Une instance déjà lancée verrouille le fichier.
Get-Process toolbelt -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 300

New-Item -ItemType Directory -Force -Path $dest | Out-Null
Copy-Item $built $exe -Force

# ffmpeg accompagne l'application : l'enregistrement d'écran en dépend.
# On le prend d'abord à côté de ce script (build « full » déposé à la main),
# puis dans le PATH ; à défaut, l'installation continue mais l'enregistrement
# restera inerte tant qu'aucun ffmpeg n'y sera trouvé.
$ffmpeg = $null
$local = Join-Path $PSScriptRoot "ffmpeg.exe"
if (Test-Path $local) {
    $ffmpeg = $local
} else {
    $cmd = Get-Command ffmpeg -ErrorAction SilentlyContinue
    if ($cmd) { $ffmpeg = $cmd.Source }
}
if ($ffmpeg) {
    Copy-Item $ffmpeg (Join-Path $dest "ffmpeg.exe") -Force
    Write-Host "ffmpeg installé à côté de l'app." -ForegroundColor Green
} else {
    Write-Host "ffmpeg introuvable : l'enregistrement d'écran ne fonctionnera pas." -ForegroundColor Yellow
    Write-Host "Téléchargez un build « full » (gyan.dev) et déposez ffmpeg.exe à côté de install.ps1, ou ajoutez ffmpeg au PATH." -ForegroundColor Yellow
}

$size = [math]::Round((Get-Item $exe).Length / 1MB, 1)
Write-Host "Installé : $exe ($size Mo)" -ForegroundColor Green

Start-Process $exe
Write-Host ""
Write-Host "Lancé. Coche « Démarrer avec Windows » depuis cette instance." -ForegroundColor Yellow
