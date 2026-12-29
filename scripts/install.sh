#!/usr/bin/env bash
set -euo pipefail

# Builds a release binary from the current working tree and installs it to
# ~/.cargo/bin. The installed binary is identified by the short git hash
# embedded at compile time, so no version bump is required between formal
# releases. Intended for local dogfooding during active development.
#
# On macOS it is signed with the first Developer ID certificate in the
# keychain, so security tools see a known developer rather than a new
# anonymous program after every build. Without one it keeps the linker's ad hoc
# signature and still runs. A local build isn't notarised, so the signature
# carries no timestamp and needs no network.

BINARY="phase4"
INSTALL_DIR="${HOME}/.cargo/bin"
# Kept apart from the app and its engine service, which are com.rayboyd.Phase4
# and com.rayboyd.Phase4.Engine.
SIGNING_IDENTIFIER="com.rayboyd.Phase4.CLI"

# Prints the first Developer ID certificate's hash, or nothing without one. A
# hash stays unambiguous when two certificates share a name.
developer_id() {
    security find-identity -v -p codesigning \
        | awk '/"Developer ID Application: / && !found { print $2; found = 1 }'
}

echo "Building ${BINARY} (release)"
cargo build --release --locked

INSTALLED_PATH="${INSTALL_DIR}/${BINARY}"
mkdir -p "${INSTALL_DIR}"

# Prepared beside the old binary and then moved over it. macOS can stop a
# signed program whose file is rewritten in place, and a failed signature
# leaves the old one installed.
STAGED_PATH="$(mktemp "${INSTALL_DIR}/.${BINARY}.XXXXXX")"
trap 'rm -f "${STAGED_PATH}"' EXIT
cp "target/release/${BINARY}" "${STAGED_PATH}"
chmod 755 "${STAGED_PATH}"

if [[ "$(uname -s)" == "Darwin" ]]; then
    identity="$(developer_id)"
    if [[ -n "${identity}" ]]; then
        codesign --force --timestamp=none --identifier "${SIGNING_IDENTIFIER}" \
            --sign "${identity}" "${STAGED_PATH}"
        codesign --verify --strict "${STAGED_PATH}"
        echo "Signed with your Developer ID"
    else
        echo "No Developer ID certificate found, so it keeps its ad hoc signature"
    fi
fi

mv -f "${STAGED_PATH}" "${INSTALLED_PATH}"

echo ""
echo "Installed to ${INSTALLED_PATH}"
echo ""
"${INSTALLED_PATH}" --version
