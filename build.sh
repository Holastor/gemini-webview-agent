#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT_DIR"

CONFIGURATION="Release"
RUN_TESTS=0
RUN_CLIPPY=0
RUN_CHECK_FORMAT=0
RUN_CLEAN=0
RUN_APP=0

usage() {
    cat <<'EOF'
Usage: ./build.sh [options]

Options:
  --release        Build the release profile (default).
  --debug          Build the debug profile.
  --all            Run formatting check, Clippy, and Rust tests, then build.
  --check-format   Run: cargo fmt --all -- --check
  --clippy         Run: cargo clippy --all-targets -- -D warnings
  --tests          Run: cargo test --all-targets
  --clean          Run: cargo clean before building.
  --run            Start the copied executable in the background after building.
  -h, --help       Show this help.

Artifacts:
  Release -> dist/aistudio-local-agent
  Debug   -> dist/debug/aistudio-local-agent

The script does not install Rust or system packages. See README.md.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release)
            CONFIGURATION="Release"
            ;;
        --debug)
            CONFIGURATION="Debug"
            ;;
        --all)
            RUN_CHECK_FORMAT=1
            RUN_CLIPPY=1
            RUN_TESTS=1
            ;;
        --check-format)
            RUN_CHECK_FORMAT=1
            ;;
        --clippy)
            RUN_CLIPPY=1
            ;;
        --tests)
            RUN_TESTS=1
            ;;
        --clean)
            RUN_CLEAN=1
            ;;
        --run)
            RUN_APP=1
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

if [[ ! -f Cargo.toml ]]; then
    echo "Cargo.toml was not found in '$ROOT_DIR'." >&2
    exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo 'cargo was not found on PATH. Install Rust from https://rustup.rs and reopen the terminal.' >&2
    exit 1
fi

run_cargo() {
    printf '==> cargo'
    printf ' %q' "$@"
    printf '\n'
    cargo "$@"
}

if [[ "$RUN_CLEAN" -eq 1 ]]; then
    run_cargo clean
fi
if [[ "$RUN_CHECK_FORMAT" -eq 1 ]]; then
    run_cargo fmt --all -- --check
fi
if [[ "$RUN_CLIPPY" -eq 1 ]]; then
    run_cargo clippy --all-targets -- -D warnings
fi
if [[ "$RUN_TESTS" -eq 1 ]]; then
    run_cargo test --all-targets
fi

if [[ "$CONFIGURATION" == "Release" ]]; then
    run_cargo build --release
    PROFILE_FOLDER="release"
    DIST_DIR="$ROOT_DIR/dist"
else
    run_cargo build
    PROFILE_FOLDER="debug"
    DIST_DIR="$ROOT_DIR/dist/debug"
fi

TARGET_ROOT="${CARGO_TARGET_DIR:-$ROOT_DIR/target}"
if [[ "$TARGET_ROOT" != /* ]]; then
    TARGET_ROOT="$ROOT_DIR/$TARGET_ROOT"
fi

BINARY="$TARGET_ROOT/$PROFILE_FOLDER/aistudio-local-agent"
if [[ ! -f "$BINARY" ]]; then
    echo "The build finished, but the executable was not found at '$BINARY'." >&2
    exit 1
fi

mkdir -p "$DIST_DIR"
ARTIFACT="$DIST_DIR/aistudio-local-agent"
cp "$BINARY" "$ARTIFACT"
chmod +x "$ARTIFACT"

echo
echo "Built: $ARTIFACT"
echo "Profile: $CONFIGURATION"

if [[ "$RUN_APP" -eq 1 ]]; then
    nohup "$ARTIFACT" >/dev/null 2>&1 &
    echo "The application was started in the background (PID $!)."
fi
