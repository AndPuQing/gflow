#!/usr/bin/env bash
# Run the same three-account test locally and in CI. Only staged artifacts are
# mounted in the container. Never create users or install tools on the host.
set -euo pipefail
cd "$(dirname "$0")/../.."

if [[ $(uname -s) != Linux ]]; then
    echo 'The shared queue test needs a Linux wheel and Linux uv binary.' >&2
    exit 1
fi
for tool in docker uv cc; do
    command -v "$tool" >/dev/null || { echo "Missing test dependency: $tool" >&2; exit 1; }
done

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
# The mount must be traversable by all three container users. Keep its
# parent private on the host.
kit=$work/kit
mkdir -m 755 "$kit"
image=$(TMPDIR="$work" docker build --quiet - < tests/shared/Dockerfile)
install -m 755 "$(command -v uv)" "$kit/uv"
install -m 644 tests/shared/queue.py "$kit/"
cc -Wall -O2 -shared -fPIC -o "$kit/libnvidia-ml.so.1" tests/shared/nvml.c

if command -v maturin >/dev/null; then
    builder=(maturin)
else
    builder=(uvx --from 'maturin>=1.9,<2' maturin)
fi
"${builder[@]}" build --profile shared-test --locked --compatibility linux --out "$kit"
chmod 644 "$kit"/*.whl

docker run --rm --init --network none --read-only \
    --security-opt=no-new-privileges --cap-drop ALL \
    --cap-add SETUID --cap-add SETGID --cap-add KILL --cap-add DAC_OVERRIDE \
    --tmpfs /tmp:rw,nosuid,nodev,exec,mode=1777,size=2g \
    --mount "type=bind,src=$kit,dst=/kit,readonly" "$image"
