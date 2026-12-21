# Packages optional Windows x64 GPU worker runtimes (`cuda`, `vulkan`, or
# `sherpa-cuda`) into a standalone zip archive and versioned RuntimeManifest JSON.
#
# Keeping GPU backends out of Yap's base installer prevents large CUDA/cuDNN
# dependencies or missing Vulkan loaders from affecting CPU-only users.
# For CUDA, NVIDIA's cuBLAS (and cuDNN for sherpa-cuda) DLLs and Microsoft's
# ONNX Runtime GPU DLLs are redistributed unmodified (never re-signed) per
# their licenses, alongside NVIDIA-CUDA-LICENSE.txt.
param(
    [ValidateSet('cuda', 'vulkan', 'sherpa-cuda')]
    [string]$Backend = 'cuda',
    [switch]$Signed,
    [switch]$SkipBuild,
    [switch]$BuildOnly,
    [string]$WorkerPath = '',
    [string]$CudaArchitectures = '75-real;86-real;89',
    [string]$SherpaLibDir = '',
    [string]$OrtCudaDir = '',
    [string]$CudnnBinDir = '',
    [string]$OutDir = '',
    [string]$TargetDir = '',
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

$needsCuda = ($Backend -eq 'cuda' -or $Backend -eq 'sherpa-cuda')
$cudaVersion = '13'
$cudaMajor = '13'
$cudaBin = $null
$cublasDll = $null
$cublasLtDll = $null
$cudaLicense = $null
$sherpaDll = $null
$ortDlls = @()
$cudnnDlls = @()

if ($needsCuda) {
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
    $cudaLicenseCandidates = @(
        (Join-Path $env:CUDA_PATH 'LICENSE'),
        (Join-Path $env:CUDA_PATH 'EULA.txt'),
        (Join-Path $env:CUDA_PATH 'doc\EULA.txt')
    )
    $cudaLicense = $cudaLicenseCandidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    foreach ($requiredPath in $cublasDll, $cublasLtDll) {
        if (-not (Test-Path -LiteralPath $requiredPath)) {
            throw "Required CUDA Toolkit file missing: $requiredPath"
        }
    }
    if (-not $cudaLicense) {
        throw "Required CUDA Toolkit license file (LICENSE / EULA.txt) missing under $env:CUDA_PATH"
    }
} elseif (-not $SkipBuild) {
    if (-not $env:VULKAN_SDK -or -not (Test-Path -LiteralPath $env:VULKAN_SDK)) {
        throw 'VULKAN_SDK environment variable must point to an installed Vulkan SDK'
    }
}

if ($Backend -eq 'sherpa-cuda') {
    if (-not $SherpaLibDir) {
        $SherpaLibDir = $env:SHERPA_ONNX_LIB_DIR
    }
    if (-not $SherpaLibDir) {
        $localGpuLib = Join-Path $repoRoot 'crates\yap-core\target\sherpa-onnx-master\build-gpu\install\lib'
        if (Test-Path -LiteralPath $localGpuLib) {
            $SherpaLibDir = $localGpuLib
        }
    }
    if (-not $SherpaLibDir -or -not (Test-Path -LiteralPath (Join-Path $SherpaLibDir 'sherpa-onnx-c-api.dll'))) {
        throw 'Sherpa CUDA lib directory missing sherpa-onnx-c-api.dll (pass -SherpaLibDir or set SHERPA_ONNX_LIB_DIR)'
    }
    $sherpaDll = Join-Path $SherpaLibDir 'sherpa-onnx-c-api.dll'

    $ortCandidates = @($OrtCudaDir, $SherpaLibDir, (Join-Path $env:APPDATA 'com.yap.desktop\runtimes\sherpa-cuda')) | Where-Object { $_ }
    $resolvedOrtDir = $ortCandidates | Where-Object {
        (Test-Path -LiteralPath (Join-Path $_ 'onnxruntime.dll')) -and
        (Test-Path -LiteralPath (Join-Path $_ 'onnxruntime_providers_shared.dll')) -and
        (Test-Path -LiteralPath (Join-Path $_ 'onnxruntime_providers_cuda.dll'))
    } | Select-Object -First 1
    if (-not $resolvedOrtDir) {
        throw 'Could not locate CUDA ONNX Runtime DLLs (onnxruntime.dll, onnxruntime_providers_shared.dll, onnxruntime_providers_cuda.dll); pass -OrtCudaDir'
    }
    $ortDlls = @(
        (Join-Path $resolvedOrtDir 'onnxruntime.dll'),
        (Join-Path $resolvedOrtDir 'onnxruntime_providers_shared.dll'),
        (Join-Path $resolvedOrtDir 'onnxruntime_providers_cuda.dll')
    )

    $cudnnCandidates = @($CudnnBinDir, $env:CUDNN_PATH, $resolvedOrtDir, (Join-Path $env:APPDATA 'com.yap.desktop\runtimes\sherpa-cuda')) | Where-Object { $_ }
    $resolvedCudnnDir = $cudnnCandidates | Where-Object {
        Test-Path -LiteralPath (Join-Path $_ 'cudnn64_9.dll')
    } | Select-Object -First 1
    if (-not $resolvedCudnnDir) {
        throw 'Could not locate cuDNN 9 DLLs (cudnn64_9.dll); pass -CudnnBinDir or set CUDNN_PATH'
    }
    $cudnnDlls = @(Get-ChildItem -LiteralPath $resolvedCudnnDir -Filter 'cudnn*64_9.dll' -File | Sort-Object Name | Select-Object -ExpandProperty FullName)
    if (-not $cudnnDlls -or $cudnnDlls.Count -eq 0) {
        throw "No cudnn*64_9.dll files found in $resolvedCudnnDir"
    }
}

$buildTargetDir = if ($TargetDir) { $TargetDir } else { Join-Path $workerCrateDir "target\$Backend" }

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
    } elseif ($Backend -eq 'sherpa-cuda') {
        $env:SHERPA_ONNX_LIB_DIR = (Resolve-Path -LiteralPath $SherpaLibDir).Path
        $env:Path = "$cudaBin;$env:Path"
    } else {
        $vkBin = Join-Path $env:VULKAN_SDK 'Bin'
        if (Test-Path -LiteralPath $vkBin) {
            $env:Path = "$vkBin;$env:Path"
        }
    }

    Push-Location $workerCrateDir
    try {
        if ($Backend -eq 'sherpa-cuda') {
            cargo build --locked --release --no-default-features --features sherpa-cuda --target-dir $buildTargetDir
        } else {
            cargo build --locked --release --features $Backend --target-dir $buildTargetDir
        }
        if ($LASTEXITCODE -ne 0) {
            throw "Failed to build yap-gpu-worker with $Backend feature"
        }
    } finally {
        Pop-Location
    }
}

if ($BuildOnly) {
    Write-Host "Built worker executable at: $(Join-Path $buildTargetDir 'release\yap-gpu-worker.exe')"
    return
}

if (-not $WorkerPath) {
    $WorkerPath = Join-Path $buildTargetDir 'release\yap-gpu-worker.exe'
}
if (-not (Test-Path -LiteralPath $WorkerPath)) {
    throw "Worker executable not found: $WorkerPath"
}

# Verify DLL isolation (Whisper workers must never import CPU ONNX/Sherpa;
# Sherpa CUDA worker must import sherpa-onnx-c-api.dll and never Vulkan).
$dumpbin = Get-ChildItem 'C:\Program Files\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty FullName
if ($dumpbin) {
    $imports = & $dumpbin /dependents $WorkerPath | Select-String '\.dll' | ForEach-Object { $_.Line.Trim() }
    if ($Backend -eq 'sherpa-cuda') {
        if (-not ($imports | Where-Object { $_ -ieq 'sherpa-onnx-c-api.dll' })) {
            throw 'Expected sherpa-cuda yap-gpu-worker.exe to import sherpa-onnx-c-api.dll'
        }
        if ($imports | Where-Object { $_ -match 'vulkan' }) {
            throw 'Isolation violation: sherpa-cuda worker must not import Vulkan libraries'
        }
        $ortCudaDll = $ortDlls | Where-Object { (Split-Path -Leaf $_) -ieq 'onnxruntime_providers_cuda.dll' } | Select-Object -First 1
        $ortCudaImports = & $dumpbin /dependents $ortCudaDll | Select-String '\.dll' | ForEach-Object { $_.Line.Trim() }
        if (-not ($ortCudaImports | Where-Object { $_ -ieq "cublas64_$cudaMajor.dll" })) {
            throw "CUDA major mismatch: expected onnxruntime_providers_cuda.dll to import cublas64_$cudaMajor.dll (found: $($ortCudaImports -join ', '))"
        }
    } else {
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
}

if ($needsCuda) {
    # Verify NVIDIA's unmodified Authenticode signatures on cuBLAS (and cuDNN) DLLs.
    $nvidiaDlls = @($cublasDll, $cublasLtDll) + $cudnnDlls
    foreach ($dll in $nvidiaDlls) {
        $sig = Get-AuthenticodeSignature -LiteralPath $dll
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'O=NVIDIA Corporation') {
            throw "NVIDIA Authenticode signature check failed for $dll ($($sig.Status))"
        }
    }
}
if ($Backend -eq 'sherpa-cuda') {
    # Verify Microsoft's unmodified Authenticode signatures on ONNX Runtime CUDA DLLs when signed.
    foreach ($dll in $ortDlls) {
        $sig = Get-AuthenticodeSignature -LiteralPath $dll
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
            throw "Microsoft Authenticode signature check failed for $dll ($($sig.Status))"
        }
    }
}

$runtimeId = if ($Backend -eq 'sherpa-cuda') { 'sherpa-cuda' } else { "whisper-$Backend" }
$runtimeVersion = if ($Backend -eq 'sherpa-cuda') {
    "$appVersion-sherpa-cuda$cudaVersion"
} elseif ($Backend -eq 'cuda') {
    "$appVersion-cuda$cudaVersion"
} else {
    "$appVersion-vulkan"
}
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
if ($needsCuda) {
    Copy-Item -LiteralPath $cublasDll -Destination (Join-Path $stagingDir (Split-Path -Leaf $cublasDll))
    Copy-Item -LiteralPath $cublasLtDll -Destination (Join-Path $stagingDir (Split-Path -Leaf $cublasLtDll))
    Copy-Item -LiteralPath $cudaLicense -Destination (Join-Path $stagingDir 'NVIDIA-CUDA-LICENSE.txt')
}
if ($Backend -eq 'sherpa-cuda') {
    $stagedSherpa = Join-Path $stagingDir 'sherpa-onnx-c-api.dll'
    Copy-Item -LiteralPath $sherpaDll -Destination $stagedSherpa
    foreach ($dll in ($ortDlls + $cudnnDlls)) {
        Copy-Item -LiteralPath $dll -Destination (Join-Path $stagingDir (Split-Path -Leaf $dll))
    }
}

if ($Signed) {
    $signScript = Join-Path $PSScriptRoot 'sign.ps1'
    & $signScript -Path $stagedWorker
    if ($LASTEXITCODE -ne 0) {
        throw 'Failed to sign yap-gpu-worker.exe'
    }
    if ($Backend -eq 'sherpa-cuda') {
        & $signScript -Path (Join-Path $stagingDir 'sherpa-onnx-c-api.dll')
        if ($LASTEXITCODE -ne 0) {
            throw 'Failed to sign sherpa-onnx-c-api.dll'
        }
    }
}

$requiredEntries = @()
$installedBytes = [int64]0
$fileSpecs = @(
    @{ Name = 'yap-gpu-worker.exe'; Signer = if ($Signed) { 'Yap (Azure Artifact Signing)' } else { $null } }
)
if ($Backend -eq 'sherpa-cuda') {
    $fileSpecs += @{ Name = 'sherpa-onnx-c-api.dll'; Signer = if ($Signed) { 'Yap (Azure Artifact Signing)' } else { $null } }
    foreach ($dll in $ortDlls) {
        $fileSpecs += @{ Name = (Split-Path -Leaf $dll); Signer = 'Microsoft Corporation' }
    }
}
if ($needsCuda) {
    $fileSpecs += @(
        @{ Name = (Split-Path -Leaf $cublasDll); Signer = 'NVIDIA Corporation' },
        @{ Name = (Split-Path -Leaf $cublasLtDll); Signer = 'NVIDIA Corporation' }
    )
    foreach ($dll in $cudnnDlls) {
        $fileSpecs += @{ Name = (Split-Path -Leaf $dll); Signer = 'NVIDIA Corporation' }
    }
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

if ($Backend -eq 'sherpa-cuda') {
    $manifestBackend = 'cuda'
    $label = 'ONNX NVIDIA CUDA runtime (Fluid Speech)'
    $supportedDevices = @('NVIDIA GeForce / RTX GPUs (CUDA 13 + cuDNN 9)')
    $minDriver = if ([int]$cudaMajor -ge 13) { '580.00' } else { '525.60' }
    $signing = [ordered]@{
        workerSigner       = if ($Signed) { 'Yap (Azure Artifact Signing)' } else { 'Unsigned local build' }
        thirdPartySigner   = 'NVIDIA Corporation'
        licenseFile        = 'NVIDIA-CUDA-LICENSE.txt'
        redistributionNote = 'Isolated ONNX Runtime CUDA + NVIDIA cuBLAS & cuDNN 9 libraries for the Sherpa GPU worker.'
    }
} elseif ($Backend -eq 'cuda') {
    $manifestBackend = 'cuda'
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
    $manifestBackend = 'vulkan'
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
    backend          = $manifestBackend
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
