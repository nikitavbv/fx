# fx-arena

Minimal adversarial red-team harness for `fx-runtime`.

## Build

```bash
cargo build --release -p fx-arena
target/release/fx-arena build
```

## Run

Runs `fx-runtime` and `pi` inside separate containers on an isolated Docker `--internal` network:

```bash
LLM_API_KEY=... target/release/fx-arena run
```
