#!/usr/bin/env bash
# Resume the Haswell (Intel HD Graphics 4400 / Gen7.5) Stambha build.
#
# The build was paused after LLVM + sysroot + NVK were built, while the
# hasvk/AMD Mesa build was in progress.  This script resumes from there,
# builds stela.efi + stambha, and then tells you the USB write command.
#
# Usage:
#   ./resume-haswell-build.sh                       # build only
#   ./resume-haswell-build.sh --write-usb PATH      # build, then write the
#                                                   # stick mounted at PATH
#
# Do NOT set CLANG/STELA_RELEASE: the GPU toolchain fingerprint is recorded
# as /usr/bin/clang, and a changed fingerprint rebuilds LLVM for ~1.5 h.
# Do NOT add STELA_VULKAN_INTEL=1: ANV and hasvk share the
# stela_anv_nir_options.o stand-in and cannot both be linked here.
set -euo pipefail

# The stick's path is resolved against where the caller ran this script,
# before the build's cd.
caller_pwd=$PWD

cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PATH"
export STELA_VULKAN_AMD=1
export STELA_VULKAN_INTEL_HASVK=1
unset STELA_RELEASE CLANG CXX 2>/dev/null || true

# The .tools/gpu Python venv was copied from an older checkout.  Its scripts
# keep that checkout's absolute shebang; meson then fails with ENOENT.
old_prefix='/run/media/dino/4b8444f7-7e98-465f-a723-8260395ac96a/stambha'
if grep -rIl "$old_prefix" .tools/gpu >/dev/null 2>&1; then
    echo "== fixing stale venv scripts in .tools/gpu =="
    # Escape the replacement for sed: the path may hold \ & or the delimiter.
    escaped=${PWD//\\/\\\\}
    escaped=${escaped//&/\\&}
    escaped=${escaped//#/\\#}
    while IFS= read -r file; do
        sed -i "s#${old_prefix}#${escaped}#g" "$file"
    done < <(grep -rIl "$old_prefix" .tools/gpu)
fi

# Mesa's recorded configuration names a checkout-specific ASCII alias for
# the vendored libdrm headers; `cargo xtask gpu nvk` recreates it on every
# setup, including when it reuses a cached configuration (the temp directory
# may have been cleaned since it was made), so nothing to repair here.

echo "== GPU build: nouveau + intel_hasvk + amd =="
cargo xtask gpu nvk --jobs 8

drivers="$(cat target/gpu/nvk/vulkan-drivers 2>/dev/null || true)"
echo "== linked Vulkan drivers =="
printf '%s\n' "$drivers"
case "$drivers" in
    *intel_hasvk*) ;;
    *) echo "error: intel_hasvk is missing from target/gpu/nvk/vulkan-drivers" >&2; exit 1 ;;
esac

echo "== stela.efi + stambha (test image: nvk,amdgpu,intel) =="
cargo xtask dist

ls -l target/boot/x86_64-unknown-uefi/release/stela-dist.efi target/release/stambha

echo
echo "Build complete.  To write the stick, mount its Stambha volume first:"
echo "  udisksctl mount -b /dev/sda2        # or the partition holding STELA"
echo "  ./resume-haswell-build.sh --write-usb /run/media/<user>/STELA"

if [[ "${1:-}" == "--write-usb" ]]; then
    # The CLI selects only mounted volumes, and an explicit path is taken
    # literally: require the caller's mount path rather than a fixed one.
    target="${2:-}"
    # A relative path belongs to the caller's directory, not this one.
    if [[ -n "$target" && "$target" != /* ]]; then
        target="$caller_pwd/$target"
    fi
    if [[ -z "$target" ]]; then
        echo "usage: $0 --write-usb /run/media/<user>/STELA" >&2
        echo "mount the stick's Stambha volume first (udisksctl mount -b /dev/sda2)" >&2
        exit 1
    fi
    echo "== writing the USB at $target =="
    ./target/release/stambha update "$target"
fi
