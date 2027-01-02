#!/usr/bin/env bash
# Build precompiled mobile asset bundle (Android & iOS)
# Output: <out-dir>/rime-shared/ containing:
#   - build/rime_ice.hdict   (precompiled v3 HDICT, --mobile compact profile, zero-copy mmap)
#   - default.yaml, heng.yaml, *.schema.yaml
#   - en_dicts/, opencc/, custom_phrase.txt, symbols_v.yaml, symbols_caps_v.yaml, radical_pinyin.dict.yaml
# Deliberately omits raw cn_dicts/*.yaml (already baked into .hdict) and desktop-only assets.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
SRC_DIR="${1:-$ROOT_DIR/runtime/rime-shared}"
OUT_DIR="${2:-$ROOT_DIR/build/mobile-assets/rime-shared}"
CLI_BIN="$ROOT_DIR/target/release/heng-engine-cli"

echo "[mobile-assets] ensuring heng-engine-cli (release) is up to date..."
cargo build --release --offline -p heng-engine --bin heng-engine-cli --manifest-path "$ROOT_DIR/Cargo.toml"

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR/build" "$OUT_DIR/en_dicts" "$OUT_DIR/opencc"

echo "[mobile-assets] compiling prebuilt mobile .hdict..."
"$CLI_BIN" compile "$SRC_DIR" "$OUT_DIR/build/rime_ice.hdict" --mobile
MAGIC="$(head -c 8 "$OUT_DIR/build/rime_ice.hdict")"
if [[ "$MAGIC" != "HDICT003" ]]; then
  echo "[mobile-assets] ERROR: unexpected hdict magic: $MAGIC (expected HDICT003)" >&2
  exit 1
fi

echo "[mobile-assets] copying lightweight runtime configs & aux assets..."
for f in default.yaml heng.yaml custom_phrase.txt symbols_v.yaml symbols_caps_v.yaml radical_pinyin.dict.yaml; do
  [[ -f "$SRC_DIR/$f" ]] && cp "$SRC_DIR/$f" "$OUT_DIR/$f"
done

for f in "$SRC_DIR"/*.schema.yaml; do
  [[ -f "$f" ]] && cp "$f" "$OUT_DIR/"
done

cp -R "$SRC_DIR/en_dicts/." "$OUT_DIR/en_dicts/"
cp -R "$SRC_DIR/opencc/." "$OUT_DIR/opencc/"

python3 "$ROOT_DIR/tools/build-mobile-predictions.py" "$SRC_DIR" "$OUT_DIR/next_words.tsv"

cp "$ROOT_DIR"/tools/mobile-keyboard/{emoji.tsv,symbols.tsv,UNICODE-LICENSE.txt} "$OUT_DIR/"

# Write asset version stamp so Android/iOS can detect asset upgrades cheaply
cat "$OUT_DIR/build/rime_ice.hdict" "$OUT_DIR/next_words.tsv" "$OUT_DIR/emoji.tsv" "$OUT_DIR/symbols.tsv" | shasum -a 256 | awk '{print $1}' > "$OUT_DIR/asset_version.txt"

echo "[mobile-assets] ready at $OUT_DIR"
du -sh "$OUT_DIR" "$OUT_DIR/build/rime_ice.hdict"
