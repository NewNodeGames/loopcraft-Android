#!/usr/bin/env bash
# Builds LoopCraft for Android: cross-compiles libloopcraft_android.so with cargo-ndk and packages
# the APK via Gradle. Requires Rust >= 1.95, Android NDK r27+, Android SDK API 35, and cargo-ndk.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
MODE="${1:-debug}"
ABIS="${LOOPCRAFT_ANDROID_ABIS:-arm64-v8a}"
JNILIBS="$ROOT/android/app/src/main/jniLibs"

case "$MODE" in
  debug|release) ;;
  *)
    echo "usage: $0 [debug|release]" >&2
    exit 1
    ;;
esac

if ! command -v cargo-ndk >/dev/null 2>&1; then
  echo "error: cargo-ndk not found. Install with: cargo install cargo-ndk --locked" >&2
  exit 1
fi

NDK_ARGS=()
IFS=',' read -r -a ABI_ARRAY <<< "$ABIS"
for abi in "${ABI_ARRAY[@]}"; do
  NDK_ARGS+=(-t "$abi")
done

CARGO_FLAGS=(-p loopcraft-android --lib)
GRADLE_TASK="assembleDebug"
if [[ "$MODE" == "release" ]]; then
  CARGO_FLAGS+=(--release)
  GRADLE_TASK="assembleRelease"
fi

echo "==> Building libloopcraft_android.so ($MODE) for: $ABIS"
# Ensure 16 KB ELF LOAD alignment on Android 15+ even when building with NDK r27 (NDK r28+ defaults to 16 KB).
export CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS="${CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS:+$CARGO_TARGET_AARCH64_LINUX_ANDROID_RUSTFLAGS }-C link-arg=-Wl,-z,max-page-size=16384"
(cd "$ROOT" && cargo ndk "${NDK_ARGS[@]}" -o "$JNILIBS" --platform 26 build "${CARGO_FLAGS[@]}")

echo "==> Packaging APK with Gradle ($GRADLE_TASK)"
if [[ -x "$ROOT/android/gradlew" ]]; then
  (cd "$ROOT/android" && ./gradlew "$GRADLE_TASK" "-PrustAbis=$ABIS")
elif command -v gradle >/dev/null 2>&1; then
  (cd "$ROOT/android" && gradle "$GRADLE_TASK" "-PrustAbis=$ABIS")
else
  echo "error: neither android/gradlew nor system gradle found." >&2
  exit 1
fi

APK="$ROOT/android/app/build/outputs/apk/$MODE/app-$MODE.apk"
echo "==> Done: $APK"
