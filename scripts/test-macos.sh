#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != Darwin ]]; then
    echo "Run the native keyboard takeover checks on macOS." >&2
    exit 1
fi

repo_dir="$(cd "$(dirname "$0")/.." && pwd -P)"
test_dir="$repo_dir/target/macos-tests"
mkdir -p "$test_dir"
cd "$repo_dir"
xcrun --sdk macosx swiftc -parse-as-library -warnings-as-errors \
    macos/PanelState.swift macos/KeyboardTakeover.swift macos/PointerActivity.swift macos/KeyboardControl.swift macos/PointerControl.swift \
    macos/tests/KeyboardTakeoverTests.swift \
    -o "$test_dir/keyboard-takeover-tests"
"$test_dir/keyboard-takeover-tests"

xcrun --sdk macosx swiftc -parse-as-library -warnings-as-errors \
    -import-objc-header macos/ProcessIdentity.h macos/PanelState.swift macos/LocalModelSetup.swift macos/tests/LocalModelAPITests.swift \
    -o "$test_dir/local-model-api-tests"
python3 macos/tests/local_model_fixture.py "$test_dir/local-model-api-tests"

xcrun --sdk macosx swiftc -parse-as-library -warnings-as-errors \
    macos/PanelReply.swift macos/tests/PanelStatusReplyTests.swift \
    -o "$test_dir/panel-status-reply-tests"
"$test_dir/panel-status-reply-tests"

xcrun --sdk macosx swiftc -parse-as-library -warnings-as-errors \
    macos/PanelReplyWriter.swift macos/tests/PanelReplyWriterTests.swift \
    -o "$test_dir/panel-reply-writer-tests"
"$test_dir/panel-reply-writer-tests"

xcrun --sdk macosx swiftc -parse-as-library -warnings-as-errors \
    macos/PanelState.swift macos/KeyboardTakeover.swift macos/PointerActivity.swift macos/KeyboardControl.swift macos/PointerControl.swift \
    macos/PanelReply.swift macos/WindowInspection.swift macos/tests/WindowInspectionTests.swift \
    -o "$test_dir/window-inspection-tests"
"$test_dir/window-inspection-tests"

xcrun --sdk macosx swiftc -parse-as-library -target "$(uname -m)-apple-macosx14.0" \
    macos/tests/InspectionForm.swift -o "$test_dir/inspection-form"
