<p align="center">
  <img src="./assets/hero-banner.svg" alt="AETHER Universal Rust Agent Harness" width="100%"/>
</p>

<p align="center">
  <a href="https://github.com/207studio-founder/aether/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/207studio-founder/aether/ci.yml?branch=main&style=flat-square&label=CI" alt="CI"/></a>
  <img src="https://img.shields.io/badge/Rust-2021-orange?style=flat-square" alt="Rust 2021"/>
  <img src="https://img.shields.io/badge/Tests-39%2F39%20Pass-10b981?style=flat-square" alt="39/39 Tests Pass"/>
  <img src="https://img.shields.io/badge/Binary-4.6%20MB-06b6d4?style=flat-square" alt="4.6 MB Binary"/>
  <img src="https://img.shields.io/badge/Cold%20Start-2.10%20ms-3b82f6?style=flat-square" alt="2.10 ms Cold Start"/>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/License-MIT-a855f7?style=flat-square" alt="MIT License"/></a>
  <a href="https://207studio-founder.github.io/aether/"><img src="https://img.shields.io/badge/Live%20Dashboard-GitHub%20Pages-22d3ee?style=flat-square" alt="Interactive Dashboard"/></a>
</p>

> **Aether (`aether`) is a tiny, hardened, Rust-native OAuth & BYOK universal coding agent harness.**  
> Instead of shipping a 150–500 MB runtime with a 20K-token preamble on every turn, Aether compiles to a **4.6 MB static binary**, boots in **2.10 ms**, uses a **538-token Turn-0 footprint**, and runs **11.2x fewer input tokens**, **6.9x lower peak memory**, and **1.62x faster** than Codex CLI on the exact same models.

**[Interactive Benchmark Explorer ->](https://207studio-founder.github.io/aether/)** · **[Full Benchmark Breakdown ->](./docs/BENCHMARKS.md)** · **[Architecture ->](./ARCHITECTURE.md)** · **[Security Model ->](./SECURITY.md)**

---

## Authoritative 3-Model Polyglot Benchmark (72 Controlled Runs)

We evaluated **Aether v0.1.0** head-to-head against **Codex CLI (`0.177.4`)** across **12 multi-language exercises** (**4 Rust, 4 Go, 4 Python**) from the public [`Aider-AI/polyglot-benchmark`](https://github.com/Aider-AI/polyglot-benchmark) (`rev 7e0611e77b54`) across **3 frontier models** (`gpt-6.1-terra`, `gpt-6.2-sol`, `gpt-6.3-astra`) — **36 runs per engine (72 runs total)**.

<p align="center">
  <img src="./assets/bench-polyglot.svg" alt="Aider Polyglot 3-Model Benchmark Comparison" width="100%"/>
</p>

### Head-to-Head Summary (Codex CLI vs Aether)

| Model (12 Tasks: Rust + Go + Python) | Engine | Pass Rate | Wall Time (12 Tasks) | Avg Peak RSS | Total Input Tokens | Uncached Input | Output Tokens |
| :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: |
| **`gpt-6.1-terra`** | Codex CLI | **12/12 (100%)** | 205.26s | 516.10 MB | 1,389,203 | 182,919 | 15,675 |
| **`gpt-6.1-terra`** | **Aether** | **12/12 (100%)** | **126.38s (1.62x faster)** | **82.67 MB (6.24x lower)** | **126,565 (10.98x fewer)** | **112,485 (1.63x fewer)** | **11,783** |
| **`gpt-6.2-sol`** | Codex CLI | **12/12 (100%)** | 544.84s | 524.47 MB | 2,300,386 | 212,500 | 23,755 |
| **`gpt-6.2-sol`** | **Aether** | 10/12 (83.3%) | **308.96s (1.76x faster)** | **58.35 MB (8.99x lower)** | **204,835 (11.23x fewer)** | **171,043 (1.24x fewer)** | **14,991** |
| **`gpt-6.3-astra`** | Codex CLI | **12/12 (100%)** | 383.15s | 514.54 MB | 1,392,574 | 163,308 | 14,352 |
| **`gpt-6.3-astra`** | **Aether** | **12/12 (100%)** | **264.25s (1.45x faster)** | **84.63 MB (6.08x lower)** | **121,008 (11.51x fewer)** | **117,296 (1.39x fewer)** | **12,495** |
| **ALL 3 MODELS COMBINED (36 Runs)** | Codex CLI | **36/36 (100%)** | 1,133.25s | 518.37 MB | 5,082,163 | 558,727 | 53,782 |
| **ALL 3 MODELS COMBINED (36 Runs)** | **Aether** | **34/36 (94.4%)** | **699.59s (1.62x faster)** | **75.22 MB (6.89x lower)** | **452,408 (11.23x fewer)** | **400,824 (1.39x fewer)** | **39,269** |

> **Transparency note on the 2 misses:** Both misses occurred on `gpt-6.2-sol` Rust exercises (`rust_parallel_letter_frequency` and `rust_react`). Both flagship coding models (`gpt-6.1-terra` and `gpt-6.3-astra`) scored **12/12 (100%)** on Aether while cutting total input tokens by **91.1%** (`5,082,163` -> `452,408`), average peak RSS by **85.5%** (`518.37 MB` -> `75.22 MB`), and wall-clock time by **38.3%** (`1,133.25s` -> `699.59s`).

### Fairness & Anti-Cheating Controls

- **Zero solution leakage**: `.meta/` (including official `.meta/example.*` solutions) is deleted from every workspace before either engine starts.
- **Tamper-proof grading**: Official test suites from the upstream commit (`7e0611e77b54`) are restored immediately prior to running `cargo test -- --include-ignored`, `go test ./...`, or `python3 -m unittest`.
- **Reasoning & tier parity**: Both engines are pinned to `reasoning_effort = "medium"` on identical models, with priority/fast inference tier matched and personal MCP servers + persistent memory features explicitly disabled on Codex CLI (`features.memories=false`, `-c mcp_servers.<name>.enabled=false`).
- **One-command verification**: Inspect the raw JSON artifacts in [`bench/`](./bench/) or reproduce locally:
  ```sh
  python3 bench/run_polyglot_bench.py --verify-ground-truth
  python3 bench/run_polyglot_bench.py --engine aether --provider openai --models gpt-6.1-terra,gpt-6.2-sol,gpt-6.3-astra --reasoning-effort medium --service-tier priority
  python3 bench/run_polyglot_bench.py --engine codex  --models gpt-6.1-terra,gpt-6.2-sol,gpt-6.3-astra --reasoning-effort medium --compare
  ```

---

## Quickstart (30 Seconds)

### 1. Install
```sh
curl -fsSL https://raw.githubusercontent.com/207studio-founder/aether/main/install.sh | sh
```
Or build from source:
```sh
cargo install --git https://github.com/207studio-founder/aether --bin aether --locked
```

### 2. Guided Setup & Health Check
```sh
aether setup     # Browser PKCE OAuth (Sign in with ChatGPT / OpenRouter) or API key
aether doctor    # Verify AES-256-GCM 0600 vault, OS Seatbelt sandbox, and toolchains
```

### 3. Run or Serve
```sh
# Execute a single task with structured JSON telemetry
aether run "Fix failing tests and verify" --provider openai --reasoning-effort medium --json

# Multi-provider BYOK / OpenRouter / Ollama
printf '%s' "$ANTHROPIC_API_KEY" | aether auth add-key --provider anthropic --key-stdin
aether auth login --provider openrouter

# Run as an embeddable NDJSON-RPC 2.0 daemon for editors or orchestrators
aether serve --workspace /path/to/repo
```

---

## Why Aether? Architecture & Microbenchmarks

<p align="center">
  <img src="./assets/bench-architecture.svg" alt="Aether 5-Crate Pipeline Architecture" width="100%"/>
</p>

| Host Microbenchmark (`./target/release/aether bench`) | Measured Result |
| --- | --- |
| Stripped release binary (`target/release/aether`) | **4.6 MB** (`thin LTO`, `codegen-units = 1`) |
| Cold startup (20x `aether --version`) | **min 1.90 ms · p50 2.10 ms · p95 2.69 ms** |
| Process Max RSS (`getrusage`) | **3.41 MB** (`0` idle CLI processes) |
| Turn-0 fixed overhead (prompt + 3 tools) | **538 tokens** (`227` + `311`) |
| `Native` CLI wrapper tax (`InjectionMode::Native`) | **0 extra bytes** (`τ = 1.000`) |
| `Read(66%) + Cargo + Diff` compaction | **48,367 B -> 7,495 B (-84.5%)**, `error_preserved = true` |
| 20-turn branch + spill session | **473,160 -> 14,911 tokens (31.7x lower)** |
| Limit-hit `TaskState` handoff capsule | **63 tokens**, `receipt_hit = true` |
| Deterministic routine pre-gate (100 unchanged ticks) | **0 LLM calls dispatched** |
| DAG throughput (1,100 append/rewind ops) | **1.23 ms total (895,765 ops/s, 1.12 µs/op)** |
| Parallel tool batch (8x 50 ms tasks) | **494.1 ms -> 66.9 ms (7.38x speedup)** |

<details>
<summary><strong>Design Synthesis: What Aether Extracted & Improved</strong></summary>

- **Bitter-Lesson Prompt + Append-Only DAG**: Keeps Turn-0 to `538` tokens (`sh`, atomic `patch`, DAG `ctx`) while never mutating prior message prefixes in-place—paired with sticky `prompt_cache_key` routing (`98.8%` KV cache read verified on `gpt-6.1-terra` 10K prompt replay).
- **Smart Anti-Ping-Pong Spill + BLAKE3 Blobs**: Inlines normal source/test slices up to `16 KB / 320 lines` (shell) and `12 KB / 300 lines` (file reads) to prevent multi-turn `sed` loops, while structural outlines + BLAKE3 blob handles crush multi-megabyte build logs by `84.5%` without losing compiler errors.
- **Official OAuth Pool + Resilient Wire**: Official OpenAI `"Sign in with ChatGPT"` dynamic PKCE (`dynamic_agent_client` + RFC 8707 `resource`), OpenRouter PKCE, RFC 8628 Device Flow, AES-256-GCM encrypted `0o600` vault with `libc::flock`, proactive `401` force-refresh, `429`/`5xx` exponential backoff, and mid-stream `StreamClosed` turn recovery.
- **Hardened Execution**: Deny-first `PolicyGate` + macOS Seatbelt (`sandbox-exec`) with `TMPDIR`/`GOCACHE`/`GOPATH` isolation, pre-exec `setpgid` + process-group kill on timeout, untrusted-safe hooks, and `(turn_id, call_seq)` idempotent receipts.

</details>

---

## Dual Security Audit

Prior to public release, two independent read-only security & edge-case audits were conducted across all 5 crates:
- [`audits/astra-audit.md`](./audits/astra-audit.md) — **24 findings** reviewed and hardened.
- [`audits/claude-audit.md`](./audits/claude-audit.md) — **Critical/High/Medium findings** reproduced and patched with regression tests.

See [`SECURITY.md`](./SECURITY.md) for the threat model, `AuthBoundary` separation rules, and responsible disclosure policy.

---

## License

MIT — see [`LICENSE`](./LICENSE).
