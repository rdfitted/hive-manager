#!/usr/bin/env bash
# Install the pinned scanners on a GitHub Linux runner. Every download is checked against its hash.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
cd "$RUNNER_TEMP"
get() { curl --fail --silent --show-error --location --retry 3 "$1" --output "$2"; echo "$3  $2" | sha256sum --check --quiet; }
get https://github.com/gitleaks/gitleaks/releases/download/v8.30.1/gitleaks_8.30.1_linux_x64.tar.gz gitleaks.tar.gz \
  551f6fc83ea457d62a0d98237cbad105af8d557003051f41f3e7ca7b3f2470eb
get https://github.com/zizmorcore/zizmor/releases/download/v1.33.1/zizmor-x86_64-unknown-linux-gnu.tar.gz zizmor.tar.gz \
  3e6a301c7a820a2501915f5a9de8c0486da82bdec7965f068477538a98743d43
mkdir scanners
tar -xzf gitleaks.tar.gz -C scanners gitleaks
tar -xzf zizmor.tar.gz -C scanners
pip install --quiet --disable-pip-version-check --no-deps --only-binary :all: --require-hashes \
  --requirement "$here/bandit-requirements.txt"
echo "GITLEAKS_BIN=$(find "$PWD/scanners" -type f -name gitleaks)" >> "$GITHUB_ENV"
echo "ZIZMOR_BIN=$(find "$PWD/scanners" -type f -name zizmor)" >> "$GITHUB_ENV"
