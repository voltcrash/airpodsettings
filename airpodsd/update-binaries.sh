#!/bin/sh
# Replace the plugin's prebuilt helpers with the ones CI built for HEAD.
# Push first and wait for the "helper" workflow's build jobs to finish.
set -eu
cd "$(dirname -- "$0")/.."
sha=$(git rev-parse HEAD)
run=$(gh run list --workflow helper.yml --commit "$sha" --limit 1 --json databaseId -q '.[0].databaseId')
if [ -z "$run" ]; then
    echo "no helper workflow run for $sha yet" >&2
    exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gh run download "$run" --dir "$tmp"
# Check both builds before touching the plugin, so a run that is still going
# or failed before one upload can't leave bin/ half updated.
for arch in x86_64 aarch64; do
    if [ ! -f "$tmp/airpodsd-$arch/airpodsd-$arch" ] || [ ! -f "$tmp/airpodsd-$arch/source-sha256" ]; then
        echo "run $run has no $arch helper yet; wait for both build jobs" >&2
        exit 1
    fi
done
if ! cmp -s "$tmp/airpodsd-x86_64/source-sha256" "$tmp/airpodsd-aarch64/source-sha256"; then
    echo "run $run built the two helpers from different source" >&2
    exit 1
fi
for arch in x86_64 aarch64; do
    install -m 755 "$tmp/airpodsd-$arch/airpodsd-$arch" "airpods-control/bin/airpodsd-$arch"
done
install -m 644 "$tmp/airpodsd-x86_64/source-sha256" airpods-control/bin/airpodsd.source-sha256
if [ "$(cat airpods-control/bin/airpodsd.source-sha256)" != "$(airpodsd/source-hash.sh)" ]; then
    echo "warning: the working tree's helper source differs from what CI built for $sha" >&2
fi
echo "updated from run $run ($sha)"
