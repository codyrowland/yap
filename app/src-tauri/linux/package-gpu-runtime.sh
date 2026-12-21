#!/usr/bin/env bash
# Packages optional Linux x86_64 GPU worker runtimes (`cuda`, `vulkan`, or
# `sherpa-cuda`) into a standalone zip archive and versioned RuntimeManifest JSON.
#
# Keeping GPU backends out of Yap's base AppImage prevents large CUDA/cuDNN
# dependencies or missing Vulkan loaders from affecting CPU-only users.
# For CUDA, NVIDIA's cuBLAS (and cuDNN for sherpa-cuda) shared libraries are
# redistributed unmodified per their licenses, alongside NVIDIA-CUDA-LICENSE.txt.
set -euo pipefail

BACKEND="cuda"
SKIP_BUILD=0
WORKER_PATH=""
CUDA_ARCHITECTURES="75-real;86-real;89"
SHERPA_LIB_DIR="${SHERPA_ONNX_LIB_DIR:-}"
ORT_CUDA_DIR=""
CUDNN_LIB_DIR="${CUDNN_PATH:-}"
OUT_DIR=""
DOWNLOAD_URL=""
LOCAL_FILE_URL=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --backend)
      BACKEND="$2"
      shift 2
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --worker-path)
      WORKER_PATH="$2"
      shift 2
      ;;
    --cuda-architectures)
      CUDA_ARCHITECTURES="$2"
      shift 2
      ;;
    --sherpa-lib-dir)
      SHERPA_LIB_DIR="$2"
      shift 2
      ;;
    --ort-cuda-dir)
      ORT_CUDA_DIR="$2"
      shift 2
      ;;
    --cudnn-lib-dir)
      CUDNN_LIB_DIR="$2"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="$2"
      shift 2
      ;;
    --download-url)
      DOWNLOAD_URL="$2"
      shift 2
      ;;
    --local-file-url)
      LOCAL_FILE_URL=1
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [[ "$BACKEND" != "cuda" && "$BACKEND" != "vulkan" && "$BACKEND" != "sherpa-cuda" ]]; then
  echo "--backend must be 'cuda', 'vulkan', or 'sherpa-cuda'" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
APP_VERSION="$(jq -r .version "$REPO_ROOT/app/src-tauri/tauri.conf.json")"
WORKER_CRATE_DIR="$REPO_ROOT/crates/yap-gpu-worker"
OUT_DIR="${OUT_DIR:-$WORKER_CRATE_DIR/target/dist}"

NEEDS_CUDA=0
if [[ "$BACKEND" == "cuda" || "$BACKEND" == "sherpa-cuda" ]]; then
  NEEDS_CUDA=1
fi

CUDA_VERSION="13"
CUDA_MAJOR="13"
CUBLAS_SO=""
CUBLAS_LT_SO=""
CUDART_SO=""
CUDA_LICENSE=""

if [[ "$NEEDS_CUDA" -eq 1 ]]; then
  CUDA_ROOT="${CUDA_PATH:-/usr/local/cuda}"
  if [[ ! -d "$CUDA_ROOT" ]]; then
    echo "CUDA toolkit directory not found: $CUDA_ROOT (set CUDA_PATH)" >&2
    exit 1
  fi
  if [[ -f "$CUDA_ROOT/version.json" ]]; then
    FULL_VER="$(jq -r '.cuda.version // empty' "$CUDA_ROOT/version.json")"
    if [[ -n "$FULL_VER" ]]; then
      CUDA_MAJOR="${FULL_VER%%.*}"
      CUDA_VERSION="$(echo "$FULL_VER" | awk -F. '{print $1 "." $2}')"
    fi
  fi

  CUDA_LIB_DIR=""
  for candidate in "$CUDA_ROOT/lib64" "$CUDA_ROOT/targets/x86_64-linux/lib" "/usr/lib/x86_64-linux-gnu"; do
    if [[ -e "$candidate/libcublas.so.$CUDA_MAJOR" ]]; then
      CUDA_LIB_DIR="$candidate"
      break
    fi
  done
  if [[ -z "$CUDA_LIB_DIR" ]]; then
    echo "Could not find libcublas.so.$CUDA_MAJOR under $CUDA_ROOT" >&2
    exit 1
  fi

  CUBLAS_SO="$(readlink -f "$CUDA_LIB_DIR/libcublas.so.$CUDA_MAJOR")"
  CUBLAS_LT_SO="$(readlink -f "$CUDA_LIB_DIR/libcublasLt.so.$CUDA_MAJOR")"
  CUDART_SO="$(readlink -f "$CUDA_LIB_DIR/libcudart.so.$CUDA_MAJOR" || true)"
  CUDA_LICENSE=""
  for lic in "$CUDA_ROOT/LICENSE" "$CUDA_ROOT/EULA.txt" "$CUDA_ROOT/doc/EULA.txt" /usr/share/doc/cuda-documentation-*/copyright /usr/share/doc/cuda-cudart-*/copyright; do
    if [[ -f "$lic" ]]; then
      CUDA_LICENSE="$lic"
      break
    fi
  done
  for req in "$CUBLAS_SO" "$CUBLAS_LT_SO" "$CUDART_SO" "$CUDA_LICENSE"; do
    if [[ -z "$req" || ! -f "$req" ]]; then
      echo "Required CUDA Toolkit file missing: ${req:-CUDA LICENSE/EULA}" >&2
      exit 1
    fi
  done
fi

if [[ "$BACKEND" == "sherpa-cuda" ]]; then
  if [[ -z "$SHERPA_LIB_DIR" || ! -e "$SHERPA_LIB_DIR/libsherpa-onnx-c-api.so" ]]; then
    echo "Sherpa CUDA lib directory missing libsherpa-onnx-c-api.so (pass --sherpa-lib-dir or set SHERPA_ONNX_LIB_DIR)" >&2
    exit 1
  fi
  ORT_CUDA_DIR="${ORT_CUDA_DIR:-$SHERPA_LIB_DIR}"
  for ort_so in libonnxruntime.so libonnxruntime_providers_shared.so libonnxruntime_providers_cuda.so; do
    if [[ ! -e "$ORT_CUDA_DIR/$ort_so" ]]; then
      echo "Missing CUDA ONNX Runtime library $ort_so in $ORT_CUDA_DIR" >&2
      exit 1
    fi
  done
  if [[ -z "$CUDNN_LIB_DIR" || ! -e "$CUDNN_LIB_DIR/libcudnn.so.9" ]]; then
    echo "Missing cuDNN 9 libraries (libcudnn.so.9); pass --cudnn-lib-dir or set CUDNN_PATH" >&2
    exit 1
  fi
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  (
    cd "$WORKER_CRATE_DIR"
    export CMAKE_C_FLAGS_RELEASE="${CMAKE_C_FLAGS_RELEASE:--O3 -DNDEBUG}"
    export CMAKE_CXX_FLAGS_RELEASE="${CMAKE_CXX_FLAGS_RELEASE:--O3 -DNDEBUG}"
    if [[ "$BACKEND" == "cuda" ]]; then
      export CMAKE_CUDA_ARCHITECTURES="$CUDA_ARCHITECTURES"
      export PATH="${CUDA_PATH:-/usr/local/cuda}/bin:$PATH"
      cargo build --locked --release --features "$BACKEND" --target-dir "target/$BACKEND"
    elif [[ "$BACKEND" == "sherpa-cuda" ]]; then
      export SHERPA_ONNX_LIB_DIR="$(realpath "$SHERPA_LIB_DIR")"
      export PATH="${CUDA_PATH:-/usr/local/cuda}/bin:$PATH"
      cargo build --locked --release --no-default-features --features sherpa-cuda --target-dir "target/$BACKEND"
    else
      cargo build --locked --release --features "$BACKEND" --target-dir "target/$BACKEND"
    fi
  )
fi

WORKER_PATH="${WORKER_PATH:-$WORKER_CRATE_DIR/target/$BACKEND/release/yap-gpu-worker}"
if [[ ! -f "$WORKER_PATH" ]]; then
  echo "Worker executable not found: $WORKER_PATH" >&2
  exit 1
fi

# Verify shared-library isolation.
LDD_OUT="$(LD_LIBRARY_PATH="${SHERPA_LIB_DIR:+$SHERPA_LIB_DIR:}${ORT_CUDA_DIR:+$ORT_CUDA_DIR:}${VULKAN_SDK:+$VULKAN_SDK/lib:}${LD_LIBRARY_PATH:-}" ldd "$WORKER_PATH")"
if [[ "$BACKEND" == "sherpa-cuda" ]]; then
  if ! echo "$LDD_OUT" | grep -q 'libsherpa-onnx-c-api\.so'; then
    echo "Expected sherpa-cuda yap-gpu-worker to link libsherpa-onnx-c-api.so" >&2
    exit 1
  fi
  if echo "$LDD_OUT" | grep -Eiq 'libvulkan'; then
    echo "Isolation violation: sherpa-cuda worker must not link Vulkan libraries" >&2
    exit 1
  fi
  ORT_CUDA_LDD="$(LD_LIBRARY_PATH="$CUDA_LIB_DIR:$ORT_CUDA_DIR:$CUDNN_LIB_DIR:${LD_LIBRARY_PATH:-}" ldd "$ORT_CUDA_DIR/libonnxruntime_providers_cuda.so")"
  if ! echo "$ORT_CUDA_LDD" | grep -q "libcublas\.so\.$CUDA_MAJOR"; then
    echo "CUDA major mismatch: expected libonnxruntime_providers_cuda.so to link libcublas.so.$CUDA_MAJOR" >&2
    echo "$ORT_CUDA_LDD" >&2
    exit 1
  fi
else
  if echo "$LDD_OUT" | grep -Eiq 'libonnxruntime|libsherpa-onnx'; then
    echo "Isolation violation: yap-gpu-worker links CPU ONNX/Sherpa libraries" >&2
    exit 1
  fi
  if [[ "$BACKEND" == "cuda" ]]; then
    if ! echo "$LDD_OUT" | grep -q "libcublas\.so\.$CUDA_MAJOR"; then
      echo "Expected yap-gpu-worker to link libcublas.so.$CUDA_MAJOR" >&2
      exit 1
    fi
  else
    if echo "$LDD_OUT" | grep -Eiq 'libcublas|libcudart|libcuda'; then
      echo "Isolation violation: Vulkan worker must not link CUDA libraries" >&2
      exit 1
    fi
    if ! echo "$LDD_OUT" | grep -q 'libvulkan\.so\.1'; then
      echo "Expected Vulkan yap-gpu-worker to link libvulkan.so.1" >&2
      exit 1
    fi
  fi
fi

if [[ "$BACKEND" == "sherpa-cuda" ]]; then
  RUNTIME_ID="sherpa-cuda"
  RUNTIME_VERSION="$APP_VERSION-sherpa-cuda$CUDA_VERSION"
elif [[ "$BACKEND" == "cuda" ]]; then
  RUNTIME_ID="whisper-cuda"
  RUNTIME_VERSION="$APP_VERSION-cuda$CUDA_VERSION"
else
  RUNTIME_ID="whisper-vulkan"
  RUNTIME_VERSION="$APP_VERSION-vulkan"
fi
ZIP_NAME="yap-gpu-worker-$RUNTIME_ID-linux-x64.zip"
MANIFEST_NAME="yap-gpu-runtime-$RUNTIME_ID-linux-x64.json"

mkdir -p "$OUT_DIR"
STAGING_DIR="$OUT_DIR/staging-$BACKEND"
rm -rf "$STAGING_DIR"
mkdir -p "$STAGING_DIR"

cp "$WORKER_PATH" "$STAGING_DIR/yap-gpu-worker"
chmod 0755 "$STAGING_DIR/yap-gpu-worker"

REQUIRED_FILES_JSON="[]"
INSTALLED_BYTES=0

add_required_file() {
  local name="$1"
  local signer="$2"
  local file_path="$STAGING_DIR/$name"
  local bytes
  local hash
  bytes="$(stat -c '%s' "$file_path")"
  hash="$(sha256sum "$file_path" | awk '{print $1}')"
  INSTALLED_BYTES=$((INSTALLED_BYTES + bytes))
  if [[ -n "$signer" ]]; then
    REQUIRED_FILES_JSON="$(jq --arg name "$name" --argjson bytes "$bytes" --arg sha256 "$hash" --arg signer "$signer" \
      '. + [{name: $name, bytes: $bytes, sha256: $sha256, signer: $signer}]' <<<"$REQUIRED_FILES_JSON")"
  else
    REQUIRED_FILES_JSON="$(jq --arg name "$name" --argjson bytes "$bytes" --arg sha256 "$hash" \
      '. + [{name: $name, bytes: $bytes, sha256: $sha256, signer: null}]' <<<"$REQUIRED_FILES_JSON")"
  fi
}

add_required_file "yap-gpu-worker" ""

if [[ "$BACKEND" == "sherpa-cuda" ]]; then
  cp "$(readlink -f "$SHERPA_LIB_DIR/libsherpa-onnx-c-api.so")" "$STAGING_DIR/libsherpa-onnx-c-api.so"
  add_required_file "libsherpa-onnx-c-api.so" ""
  for ort_so in libonnxruntime.so libonnxruntime_providers_shared.so libonnxruntime_providers_cuda.so; do
    resolved_ort="$(readlink -f "$ORT_CUDA_DIR/$ort_so")"
    cp "$resolved_ort" "$STAGING_DIR/$ort_so"
    add_required_file "$ort_so" "Microsoft Corporation"
  done
  # The ONNX Runtime CUDA provider also links cuRAND.
  curand_so="$(readlink -f "$CUDA_LIB_DIR/libcurand.so.10" || true)"
  if [[ -z "$curand_so" || ! -f "$curand_so" ]]; then
    echo "Missing libcurand.so.10 in $CUDA_LIB_DIR" >&2
    exit 1
  fi
  cp "$curand_so" "$STAGING_DIR/libcurand.so.10"
  add_required_file "libcurand.so.10" "NVIDIA Corporation"
  for cudnn_path in "$CUDNN_LIB_DIR"/libcudnn*.so.9; do
    cudnn_name="$(basename "$cudnn_path")"
    cp "$(readlink -f "$cudnn_path")" "$STAGING_DIR/$cudnn_name"
    add_required_file "$cudnn_name" "NVIDIA Corporation"
  done
fi

if [[ "$NEEDS_CUDA" -eq 1 ]]; then
  # Copy resolved libraries under their SONAMEs so LD_LIBRARY_PATH finds them directly.
  cp "$CUBLAS_SO" "$STAGING_DIR/libcublas.so.$CUDA_MAJOR"
  cp "$CUBLAS_LT_SO" "$STAGING_DIR/libcublasLt.so.$CUDA_MAJOR"
  cp "$CUDART_SO" "$STAGING_DIR/libcudart.so.$CUDA_MAJOR"
  cp "$CUDA_LICENSE" "$STAGING_DIR/NVIDIA-CUDA-LICENSE.txt"
  add_required_file "libcublas.so.$CUDA_MAJOR" "NVIDIA Corporation"
  add_required_file "libcublasLt.so.$CUDA_MAJOR" "NVIDIA Corporation"
  add_required_file "libcudart.so.$CUDA_MAJOR" "NVIDIA Corporation"
fi

# Every library the package links must be bundled or come from the OS or GPU
# driver. This machine has the CUDA Toolkit installed; users' machines do not.
for staged in "$STAGING_DIR"/*; do
  while read -r needed; do
    case "$needed" in
      libc.so.6 | libm.so.6 | libdl.so.2 | librt.so.1 | libpthread.so.0 | ld-linux-x86-64.so.2) ;;
      libstdc++.so.6 | libgcc_s.so.1 | libz.so.1 | libcuda.so.1 | libvulkan.so.1) ;;
      *)
        if [[ ! -f "$STAGING_DIR/$needed" ]]; then
          echo "Incomplete package: $(basename "$staged") needs $needed, which is not bundled" >&2
          exit 1
        fi
        ;;
    esac
  done < <(readelf -d "$staged" 2>/dev/null | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p')
done

ZIP_PATH="$OUT_DIR/$ZIP_NAME"
rm -f "$ZIP_PATH"
(
  cd "$STAGING_DIR"
  zip -q -9 "$ZIP_PATH" ./*
)

ZIP_BYTES="$(stat -c '%s' "$ZIP_PATH")"
ZIP_SHA256="$(sha256sum "$ZIP_PATH" | awk '{print $1}')"

if [[ -z "$DOWNLOAD_URL" ]]; then
  if [[ "$LOCAL_FILE_URL" -eq 1 ]]; then
    DOWNLOAD_URL="file://$(realpath "$ZIP_PATH")"
  else
    DOWNLOAD_URL="https://github.com/codyrowland/yap/releases/download/runtimes-v1/$ZIP_NAME"
  fi
fi

MANIFEST_PATH="$OUT_DIR/$MANIFEST_NAME"

if [[ "$BACKEND" == "sherpa-cuda" ]]; then
  MIN_DRIVER="525.60"
  if [[ "$CUDA_MAJOR" -ge 13 ]]; then
    MIN_DRIVER="580.00"
  fi
  jq -n \
    --arg id "$RUNTIME_ID" \
    --arg version "$RUNTIME_VERSION" \
    --arg minDriver "$MIN_DRIVER" \
    --arg minApp "$APP_VERSION" \
    --arg url "$DOWNLOAD_URL" \
    --argjson downloadBytes "$ZIP_BYTES" \
    --argjson installedBytes "$INSTALLED_BYTES" \
    --arg sha256 "$ZIP_SHA256" \
    --argjson requiredFiles "$REQUIRED_FILES_JSON" \
    '{
      schemaVersion: 1,
      id: $id,
      label: "ONNX NVIDIA CUDA runtime (Fluid Speech)",
      version: $version,
      backend: "cuda",
      platform: "linux",
      arch: "x86_64",
      protocolVersion: 1,
      supportedDevices: ["NVIDIA GeForce / RTX GPUs (CUDA 13 + cuDNN 9)"],
      minDriverVersion: $minDriver,
      minAppVersion: $minApp,
      maxAppVersion: null,
      downloadUrl: $url,
      downloadBytes: $downloadBytes,
      installedBytes: $installedBytes,
      sha256: $sha256,
      executable: "yap-gpu-worker",
      requiredFiles: $requiredFiles,
      signing: {
        workerSigner: "Yap release build (SHA-256 verified)",
        thirdPartySigner: "NVIDIA Corporation",
        licenseFile: "NVIDIA-CUDA-LICENSE.txt",
        redistributionNote: "Isolated ONNX Runtime CUDA + NVIDIA cuBLAS & cuDNN 9 libraries for the Sherpa GPU worker."
      }
    }' > "$MANIFEST_PATH"
elif [[ "$BACKEND" == "cuda" ]]; then
  MIN_DRIVER="525.60"
  if [[ "$CUDA_MAJOR" -ge 13 ]]; then
    MIN_DRIVER="580.00"
  fi
  jq -n \
    --arg id "$RUNTIME_ID" \
    --arg version "$RUNTIME_VERSION" \
    --arg minDriver "$MIN_DRIVER" \
    --arg minApp "$APP_VERSION" \
    --arg url "$DOWNLOAD_URL" \
    --argjson downloadBytes "$ZIP_BYTES" \
    --argjson installedBytes "$INSTALLED_BYTES" \
    --arg sha256 "$ZIP_SHA256" \
    --argjson requiredFiles "$REQUIRED_FILES_JSON" \
    '{
      schemaVersion: 1,
      id: $id,
      label: "Whisper NVIDIA CUDA runtime",
      version: $version,
      backend: "cuda",
      platform: "linux",
      arch: "x86_64",
      protocolVersion: 1,
      supportedDevices: ["NVIDIA GeForce / RTX GPUs (CUDA compute capability 7.5+)"],
      minDriverVersion: $minDriver,
      minAppVersion: $minApp,
      maxAppVersion: null,
      downloadUrl: $url,
      downloadBytes: $downloadBytes,
      installedBytes: $installedBytes,
      sha256: $sha256,
      executable: "yap-gpu-worker",
      requiredFiles: $requiredFiles,
      signing: {
        workerSigner: "Yap release build (SHA-256 verified)",
        thirdPartySigner: "NVIDIA Corporation",
        licenseFile: "NVIDIA-CUDA-LICENSE.txt",
        redistributionNote: "Unmodified NVIDIA CUDA cuBLAS redistributables bundled per CUDA Toolkit EULA Attachment A."
      }
    }' > "$MANIFEST_PATH"
else
  jq -n \
    --arg id "$RUNTIME_ID" \
    --arg version "$RUNTIME_VERSION" \
    --arg minApp "$APP_VERSION" \
    --arg url "$DOWNLOAD_URL" \
    --argjson downloadBytes "$ZIP_BYTES" \
    --argjson installedBytes "$INSTALLED_BYTES" \
    --arg sha256 "$ZIP_SHA256" \
    --argjson requiredFiles "$REQUIRED_FILES_JSON" \
    '{
      schemaVersion: 1,
      id: $id,
      label: "Whisper Vulkan GPU runtime",
      version: $version,
      backend: "vulkan",
      platform: "linux",
      arch: "x86_64",
      protocolVersion: 1,
      supportedDevices: ["AMD, Intel, and NVIDIA GPUs with Vulkan 1.2+ drivers"],
      minDriverVersion: "",
      minAppVersion: $minApp,
      maxAppVersion: null,
      downloadUrl: $url,
      downloadBytes: $downloadBytes,
      installedBytes: $installedBytes,
      sha256: $sha256,
      executable: "yap-gpu-worker",
      requiredFiles: $requiredFiles,
      signing: {
        workerSigner: "Yap release build (SHA-256 verified)",
        thirdPartySigner: null,
        licenseFile: null,
        redistributionNote: "Uses the system Vulkan loader (libvulkan.so.1) provided by your GPU driver."
      }
    }' > "$MANIFEST_PATH"
fi

rm -rf "$STAGING_DIR"

echo ""
echo "Packaged optional Linux GPU runtime ($RUNTIME_VERSION):"
echo "  Archive:   $ZIP_PATH ($ZIP_BYTES bytes)"
echo "  Installed: $INSTALLED_BYTES bytes"
echo "  SHA-256:   $ZIP_SHA256"
echo "  Manifest:  $MANIFEST_PATH"
