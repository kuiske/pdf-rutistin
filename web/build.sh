#!/bin/sh
# Build the wasm bindings into web/pkg. Serve web/ with any static server, e.g.
#   python3 -m http.server -d web 8000
set -eu
cd "$(dirname "$0")/.."
cargo build --release -p pdf-rutistin-wasm --target wasm32-unknown-unknown
wasm-bindgen --target web --out-dir web/pkg --no-typescript \
  target/wasm32-unknown-unknown/release/pdf_rutistin_wasm.wasm
if command -v wasm-opt >/dev/null; then
  wasm-opt -O3 web/pkg/pdf_rutistin_wasm_bg.wasm -o web/pkg/pdf_rutistin_wasm_bg.wasm
fi
ls -l web/pkg
