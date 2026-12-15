# Benchmark Methodology & Full 72-Run Results

This document records the exact protocol, fairness controls, host microbenchmarks, and per-task raw metrics for **Aether v0.1.0** vs **Codex CLI (`0.177.4`)**.

---

## 1. Benchmark Environment & Pinning

- **Upstream Suite**: [`Aider-AI/polyglot-benchmark`](https://github.com/Aider-AI/polyglot-benchmark) pinned at commit **`7e0611e77b54e2dea774cdc0aa00cf9f7ed6144f`**
- **Models Evaluated (Exact Parity)**:
  - `gpt-6.1-terra`
  - `gpt-6.2-sol`
  - `gpt-6.3-astra`
- **Reasoning & Service Tier Parity**:
  - `reasoning_effort = "medium"` locked on both Aether (`--reasoning-effort medium`) and Codex CLI (`-c model_reasoning_effort="medium"`).
  - Priority/fast inference tier aligned across both harnesses (`--service-tier priority` on Aether; Codex `fast` config).
  - Personal Codex MCP servers (`node_repl`, `mobile-mcp`, `reasonmachines`, `ttoryeot`) and memory features (`features.memories=false`) disabled during Codex CLI runs to eliminate third-party prompt bloat.
- **Anti-Cheating Enforcement**:
  1. `.meta/` directories (including reference `.meta/example.*` solutions) are stripped prior to creating each clean Git workspace.
  2. Official test files (`files.test` and `files.invalidator` from `.meta/config.json`) are overwritten from the pristine upstream clone immediately before grading.
  3. Grading enforces a 60-second execution cap with `RUSTC_WRAPPER` cleared to prevent shared compiler-cache lock stalls.
- **Raw Data Files**:
  - [`bench/results-polyglot-gpt-6.1-terra-aether.json`](./../bench/results-polyglot-gpt-6.1-terra-aether.json) & [`codex`](./../bench/results-polyglot-gpt-6.1-terra-codex.json)
  - [`bench/results-polyglot-gpt-6.2-sol-aether.json`](./../bench/results-polyglot-gpt-6.2-sol-aether.json) & [`codex`](./../bench/results-polyglot-gpt-6.2-sol-codex.json)
  - [`bench/results-polyglot-gpt-6.3-astra-aether.json`](./../bench/results-polyglot-gpt-6.3-astra-aether.json) & [`codex`](./../bench/results-polyglot-gpt-6.3-astra-codex.json)

---

## 2. Ground-Truth Suite Verification

Running `python3 bench/run_polyglot_bench.py --verify-ground-truth` proves every one of the **12 selected exercises** (`4 Rust + 4 Go + 4 Python`) **FAILS** on the starter stub and **PASSES** with the reference example:

- **Rust (`cargo test -- --include-ignored`)**: `forth`, `doubly-linked-list`, `parallel-letter-frequency`, `react`
- **Go (`go test ./...`)**: `paasio`, `tree-building`, `react`, `forth`
- **Python (`python3 -m unittest discover -s . -p "*_test.py"`)**: `sgf-parsing`, `rest-api`, `zebra-puzzle`, `react`

---

## 3. Aggregate 3-Model Matrix (72 Runs)

| Model | Engine | Pass | Total Wall Time | Avg Peak RSS | Total Input Tokens | Uncached Input | Output Tokens |
| :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: |
| `gpt-6.1-terra` | Codex CLI | 12/12 | 205.26s | 516.10 MB | 1,389,203 | 182,919 | 15,675 |
| `gpt-6.1-terra` | **Aether** | **12/12** | **126.38s** | **82.67 MB** | **126,565** | **112,485** | **11,783** |
| `gpt-6.2-sol` | Codex CLI | 12/12 | 544.84s | 524.47 MB | 2,300,386 | 212,500 | 23,755 |
| `gpt-6.2-sol` | **Aether** | 10/12 | **308.96s** | **58.35 MB** | **204,835** | **171,043** | **14,991** |
| `gpt-6.3-astra` | Codex CLI | 12/12 | 383.15s | 514.54 MB | 1,392,574 | 163,308 | 14,352 |
| `gpt-6.3-astra` | **Aether** | **12/12** | **264.25s** | **84.63 MB** | **121,008** | **117,296** | **12,495** |
| **Combined (36 each)** | Codex CLI | 36/36 | 1,133.25s | 518.37 MB | 5,082,163 | 558,727 | 53,782 |
| **Combined (36 each)** | **Aether** | **34/36** | **699.59s** | **75.22 MB** | **452,408** | **400,824** | **39,269** |

---

## 4. Reproduce Locally

```sh
# Regenerate SVGs from JSON results
python3 bench/render_charts.py

# Print comparison tables from committed JSONs
python3 bench/run_polyglot_bench.py --compare

# Run host-level microbenchmarks
./target/release/aether bench
```
