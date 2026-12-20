# Packages optional Windows x64 Whisper GPU worker runtimes (CUDA or Vulkan)
# into a standalone zip archive and versioned RuntimeManifest JSON.
#
# Keeping GPU backends out of Yap's base installer prevents large CUDA
# dependencies or missing Vulkan loaders from affecting CPU-only users.
# For CUDA, NVIDIA's cuBLAS DLLs are redistributed unmodified (never re-signed)
# per CUDA Toolkit EULA Attachment A, alongside NVIDIA-CUDA-LICENSE.txt.
param(
    [ValidateSet('cuda', 'vulkan')]
    [string]$Backend = 'cuda',
    [switch]$Signed,
    [switch]$SkipBuild,
    [string]$WorkerPath = '',
    [string]$CudaArchitectures = '75;80;86;89;120',
    [string]$OutDir = '',
    [string]$DownloadUrl = '',
    [switch]$LocalFileUrl
)

$ErrorActionPreference = 'Stop'

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
$tauriConfPath = Join-Path $repoRoot 'app\src-tauri\tauri.conf.json'
$tauriConf = Get-Content -LiteralPath $tauriConfPath -Raw | ConvertFrom-Json
$appVersion = [string]$tauriConf.version
$workerCrateDir = Join-Path $repoRoot 'crates\yap-gpu-worker'
if (-not $OutDir) {
    $OutDir = Join-Path $workerCrateDir 'target\dist'
}

$cudaVersion = '13'
$cudaMajor = '13'
$cudaBin = $null
$cublasDll = $null
$cublasLtDll = $null
$cudaLicense = $null

if ($Backend -eq 'cuda') {
    if (-not $env:CUDA_PATH -or -not (Test-Path -LiteralPath $env:CUDA_PATH)) {
        throw 'CUDA_PATH environment variable must point to an installed NVIDIA CUDA Toolkit'
    }

    $cudaVersionJsonPath = Join-Path $env:CUDA_PATH 'version.json'
    if (Test-Path -LiteralPath $cudaVersionJsonPath) {
        $cudaVersionJson = Get-Content -LiteralPath $cudaVersionJsonPath -Raw | ConvertFrom-Json
        if ($cudaVersionJson.cuda.version) {
            $cudaVersion = ([string]$cudaVersionJson.cuda.version).Split('.')[0..1] -join '.'
            $cudaMajor = ([string]$cudaVersionJson.cuda.version).Split('.')[0]
        }
    }

    $cudaBinCandidates = @(
        (Join-Path $env:CUDA_PATH 'bin\x64'),
        (Join-Path $env:CUDA_PATH 'bin')
    )
    $cudaBin = $cudaBinCandidates | Where-Object {
        Test-Path -LiteralPath (Join-Path $_ "cublas64_$cudaMajor.dll")
    } | Select-Object -First 1
    if (-not $cudaBin) {
        throw "Could not find cublas64_$cudaMajor.dll under $env:CUDA_PATH"
    }

    $cublasDll = Join-Path $cudaBin "cublas64_$cudaMajor.dll"
    $cublasLtDll = Join-Path $cudaBin "cublasLt64_$cudaMajor.dll"
    $cudaLicense = Join-Path $env:CUDA_PATH 'LICENSE'
    foreach ($requiredPath in $cublasDll, $cublasLtDll, $cudaLicense) {
        if (-not (Test-Path -LiteralPath $requiredPath)) {
            throw "Required CUDA Toolkit file missing: $requiredPath"
        }
    }
} elseif (-not $SkipBuild) {
    if (-not $env:VULKAN_SDK -or -not (Test-Path -LiteralPath $env:VULKAN_SDK)) {
        throw 'VULKAN_SDK environment variable must point to an installed Vulkan SDK'
    }
}

if (-not $SkipBuild) {
    if (-not $env:CMAKE_C_FLAGS_RELEASE) {
        $env:CMAKE_C_FLAGS_RELEASE = '/O2 /Ob2 /DNDEBUG /MD'
    }
    if (-not $env:CMAKE_CXX_FLAGS_RELEASE) {
        $env:CMAKE_CXX_FLAGS_RELEASE = '/O2 /Ob2 /DNDEBUG /MD'
    }
    if (-not $env:LIBCLANG_PATH -and (Test-Path -LiteralPath 'C:\Program Files\LLVM\bin')) {
        $env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
    }
    if ($Backend -eq 'cuda') {
        $env:CMAKE_CUDA_ARCHITECTURES = $CudaArchitectures
        $env:Path = "$cudaBin;$env:Path"
    } else {
        $vkBin = Join-Path $env:VULKAN_SDK 'Bin'
        if (Test-Path -LiteralPath $vkBin) {
            $env:Path = "$vkBin;$env:Path"
        }
    }

    Push-Location $workerCrateDir
    try {
        cargo build --locked --release --features $Backend --target-dir "target/$Backend"
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to build yap-gpu-worker with $Backend feature"
        }
    } finally {
        Pop-Location
    }
}

if (-not $WorkerPath) {
    $WorkerPath = Join-Path $workerCrateDir "target\$Backend\release\yap-gpu-worker.exe"
}
if (-not (Test-Path -LiteralPath $WorkerPath)) {
    throw "Worker executable not found: $WorkerPath"
}

# Verify DLL isolation (no CPU ONNX Runtime / Sherpa imports in GPU worker).
$dumpbin = Get-ChildItem 'C:\Program Files\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty FullName
if ($dumpbin) {
    $imports = & $dumpbin /dependents $WorkerPath | Select-String '\.dll' | ForEach-Object { $_.Line.Trim() }
    if ($imports | Where-Object { $_ -match 'onnxruntime|sherpa-onnx' }) {
        throw 'Isolation violation: yap-gpu-worker.exe imports CPU ONNX/Sherpa libraries'
    }
    if ($Backend -eq 'cuda') {
        if (-not ($imports | Where-Object { $_ -ieq "cublas64_$cudaMajor.dll" })) {
            throw "Expected yap-gpu-worker.exe to import cublas64_$cudaMajor.dll"
        }
    } else {
        if ($imports | Where-Object { $_ -match 'cublas|cudart|nvcuda' }) {
            throw 'Isolation violation: Vulkan worker must not import CUDA libraries'
        }
        if (-not ($imports | Where-Object { $_ -ieq 'vulkan-1.dll' })) {
            throw 'Expected Vulkan yap-gpu-worker.exe to import vulkan-1.dll'
        }
    }
}

if ($Backend -eq 'cuda') {
    # Verify NVIDIA's unmodified Authenticode signatures on cuBLAS DLLs.
    foreach ($dll in $cublasDll, $cublasLtDll) {
        $sig = Get-AuthenticodeSignature -LiteralPath $dll
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'O=NVIDIA Corporation') {
            throw "NVIDIA Authenticode signature check failed for $dll ($($sig.Status))"
        }
    }
}

$runtimeId = "whisper-$Backend"
$runtimeVersion = if ($Backend -eq 'cuda') { "$appVersion-cuda$cudaVersion" } else { "$appVersion-vulkan" }
$zipName = "yap-gpu-worker-$runtimeId-windows-x64.zip"
$manifestName = "yap-gpu-runtime-$runtimeId-windows-x64.json"

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$stagingDir = Join-Path $OutDir "staging-$Backend"
if (Test-Path -LiteralPath $stagingDir) {
    Remove-Item -LiteralPath $stagingDir -Recurse -Force
}
New-Item -ItemType Directory -Path $stagingDir -Force | Out-Null

$stagedWorker = Join-Path $stagingDir 'yap-gpu-worker.exe'
Copy-Item -LiteralPath $WorkerPath -Destination $stagedWorker
if ($Backend -eq 'cuda') {
    Copy-Item -LiteralPath $cublasDll -Destination (Join-Path $stagingDir (Split-Path -Leaf $cublasDll))
    Copy-Item -LiteralPath $cublasLtDll -Destination (Join-Path $stagingDir (Split-Path -Leaf $cublasLtDll))
    Copy-Item -LiteralPath $cudaLicense -Destination (Join-Path $stagingDir 'NVIDIA-CUDA-LICENSE.txt')
}

if ($Signed) {
    $signScript = Join-Path $PSScriptRoot 'sign.ps1'
    & $signScript -Path $stagedWorker
    if ($LASTEXITCODE -ne 0) {
        throw 'Failed to sign yap-gpu-worker.exe'
    }
}

$requiredEntries = @()
$installedBytes = [int64]0
$fileSpecs = @(
    @{ Name = 'yap-gpu-worker.exe'; Signer = if ($Signed) { 'Yap (Azure Artifact Signing)' } else { $null } }
)
if ($Backend -eq 'cuda') {
    $fileSpecs += @(
        @{ Name = (Split-Path -Leaf $cublasDll); Signer = 'NVIDIA Corporation' },
        @{ Name = (Split-Path -Leaf $cublasLtDll); Signer = 'NVIDIA Corporation' }
    )
}

foreach ($spec in $fileSpecs) {
    $filePath = Join-Path $stagingDir $spec.Name
    $info = Get-Item -LiteralPath $filePath
    $hash = (Get-FileHash -LiteralPath $filePath -Algorithm SHA256).Hash.ToLowerInvariant()
    $installedBytes += $info.Length
    $requiredEntries += [ordered]@{
        name   = $spec.Name
        bytes  = [int64]$info.Length
        sha256 = $hash
        signer = $spec.Signer
    }
}

$zipPath = Join-Path $OutDir $zipName
if (Test-Path -LiteralPath $zipPath) {
    Remove-Item -LiteralPath $zipPath -Force
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory(
    $stagingDir,
    $zipPath,
    [System.IO.Compression.CompressionLevel]::Optimal,
    $false
)

$zipInfo = Get-Item -LiteralPath $zipPath
$zipSha256 = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()

if (-not $DownloadUrl) {
    if ($LocalFileUrl) {
        $normalized = ($zipInfo.FullName -replace '\\', '/').TrimStart('/')
        $DownloadUrl = "file:///$normalized"
    } else {
        $DownloadUrl = "https://github.com/codyrowland/yap/releases/download/v$appVersion/$zipName"
    }
}

if ($Backend -eq 'cuda') {
    $label = 'Whisper NVIDIA CUDA runtime'
    $supportedDevices = @('NVIDIA GeForce / RTX GPUs (CUDA compute capability 7.5+)')
    $minDriver = if ([int]$cudaMajor -ge 13) { '580.00' } else { '525.60' }
    $signing = [ordered]@{
        workerSigner       = if ($Signed) { 'Yap (Azure Artifact Signing)' } else { 'Unsigned local build' }
        thirdPartySigner   = 'NVIDIA Corporation'
        licenseFile        = 'NVIDIA-CUDA-LICENSE.txt'
        redistributionNote = 'Unmodified NVIDIA CUDA cuBLAS redistributables bundled per CUDA Toolkit EULA Attachment A.'
    }
} else {
    $label = 'Whisper Vulkan GPU runtime'
    $supportedDevices = @('AMD, Intel, and NVIDIA GPUs with Vulkan 1.2+ drivers')
    $minDriver = ''
    $signing = [ordered]@{
        workerSigner       = if ($Signed) { 'Yap (Azure Artifact Signing)' } else { 'Unsigned local build' }
        thirdPartySigner   = $null
        licenseFile        = $null
        redistributionNote = 'Uses the system Vulkan loader (vulkan-1.dll) provided by your GPU driver.'
    }
}

$manifest = [ordered]@{
    schemaVersion    = 1
    id               = $runtimeId
    label            = $label
    version          = $runtimeVersion
    backend          = $Backend
    platform         = 'windows'
    arch             = 'x86_64'
    protocolVersion  = 1
    supportedDevices = $supportedDevices
    minDriverVersion = $minDriver
    minAppVersion    = $appVersion
    maxAppVersion    = $null
    downloadUrl      = $DownloadUrl
    downloadBytes    = [int64]$zipInfo.Length
    installedBytes   = [int64]$installedBytes
    sha256           = $zipSha256
    executable       = 'yap-gpu-worker.exe'
    requiredFiles    = $requiredEntries
    signing          = $signing
}

$manifestPath = Join-Path $OutDir $manifestName
$manifestJson = $manifest | ConvertTo-Json -Depth 6
[System.IO.File]::WriteAllText(
    $manifestPath,
    $manifestJson,
    (New-Object System.Text.UTF8Encoding $false)
)

Remove-Item -LiteralPath $stagingDir -Recurse -Force

Write-Host ''
Write-Host "Packaged optional GPU runtime ($runtimeVersion):"
Write-Host ("  Archive:    {0} ({1:N1} MB / {2} bytes)" -f $zipInfo.FullName, ($zipInfo.Length / 1MB), $zipInfo.Length)
Write-Host ("  Installed:  {0:N1} MB ({1} bytes across {2} required binaries)" -f ($installedBytes / 1MB), $installedBytes, $requiredEntries.Count)
Write-Host ("  SHA-256:    {0}" -f $zipSha256)
Write-Host ("  Manifest:   {0}" -f $manifestPath)
