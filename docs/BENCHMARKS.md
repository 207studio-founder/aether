# Benchmark Methodology & Complete 108-Run Results

This document indexes the exact protocol, fairness controls, re-grade audit trail, and complete raw data across **108 controlled benchmark runs** on [`Aider-AI/polyglot-benchmark`](https://github.com/Aider-AI/polyglot-benchmark) (`rev 7e0611e77b54e2dea774cdc0aa00cf9f7ed6144f`), all executed sequentially on a single **16 GB Mac mini**.

Full raw JSON logs live in [`bench/results/`](../bench/results/README.md).

---

## 1. Fairness & Anti-Cheating Enforcement

1. **Zero solution leakage**: `.meta/` (reference `.meta/example.*` solutions) is removed before any harness launches.
2. **Pristine grading restoration**: Upstream test & invalidator files (`files.test`, `files.invalidator`) are restored immediately prior to running `cargo test -- --include-ignored`, `go test ./...`, or `python3 -m unittest`.
3. **Personal config stripping**:
   - **Codex CLI (`0.177.4` on Terra/Sol; `0.179.0` on Astra)**: `features.memories=false`, `--no-subagents`, `notify=[]`, and all personal MCP servers disabled via `-c`. Reasoning effort locked to `medium` (`--effort-mode fixed` on Aether for Astra); `fast` service tier matched with `--service-tier priority`. Astra runs interleaved AB/BA across the 12 tasks.
   - **Claude Code (`2.1.353`)**: Both Stock and `aether wrap-claude` (`311bfa9`) run interleaved AB/BA on identical accounts with `--setting-sources "" --strict-mcp-config --no-chrome --no-session-persistence --model sonnet --effort medium`.
4. **No host build-gate interference**: Rust grading clears `RUSTC_WRAPPER` and explicitly sets `MAC_BUILD_GATE=off BOLT=off` (and resolves direct `rustup` `cargo`/`rustc`) so shared host compile locks never stall the 60s verification step.

---

## 2. Codex CLI vs Aether Direct OAuth (`72 Controlled Runs`)

| Model (12 Tasks) | Engine | Pass | Wall Time | Avg Peak RSS | Total Input | Uncached Input | Output | Raw JSON |
| :--- | :--- | :---: | ---: | ---: | ---: | ---: | ---: | :--- |
| `gpt-6.1-terra` | Codex CLI | 12/12 | 205.26s | 516.10 MB | 1,389,203 | 182,919 | 15,675 | [`codex`](../bench/results/polyglot-gpt-6.1-terra-codex.json) |
| `gpt-6.1-terra` | **Aether** | **12/12** | **126.38s** | **82.67 MB** | **126,565** | **112,485** | **11,783** | [`aether`](../bench/results/polyglot-gpt-6.1-terra-aether.json) |
| `gpt-6.2-sol` | Codex CLI | 12/12 | 544.84s | 524.47 MB | 2,300,386 | 212,500 | 23,755 | [`codex`](../bench/results/polyglot-gpt-6.2-sol-codex.json) |
| `gpt-6.2-sol` | **Aether** | **12/12*** | **308.96s** | **58.35 MB** | **204,835** | **171,043** | **14,991** | [`aether`](../bench/results/polyglot-gpt-6.2-sol-aether.json) |
| `gpt-6.3-astra` | Codex CLI (`0.179.0`) | 12/12 | 347.75s | 437.42 MB | 1,216,586 | 163,135 | 11,988 | [`codex`](../bench/results/polyglot-gpt-6.3-astra-codex.json) |
| `gpt-6.3-astra` | **Aether (`311bfa9`)** | **12/12** | **263.03s** | **101.98 MB** | **98,508** | **52,322** | **11,801** | [`aether`](../bench/results/polyglot-gpt-6.3-astra-aether.json) |
| **Combined (36 each)** | Codex CLI | **36/36** | 1,097.85s | 492.66 MB | 4,906,175 | 558,554 | 51,418 | — |
| **Combined (36 each)** | **Aether** | **36/36*** | **698.37s (1.57x↑)** | **81.00 MB (6.08x↓)** | **429,908 (11.41x↓)** | **335,850 (1.66x↓)** | **38,575** | — |

*\*12-task subset verdict (34/36 initial + 2 untouched Sol Rust re-grades):* In the original run, `rust_parallel_letter_frequency` and `rust_react` passed inside Aether, then executed `rm -rf .bench-target Cargo.lock` for clean git hygiene. When the original grader rebuilt from scratch, the host `~/.local/bin/cargo` (`MAC_BUILD_GATE` + `bolt`) stalled past 60s behind an external background compile. Running direct `rustup cargo test -- --include-ignored` (`MAC_BUILD_GATE=off BOLT=off`) against those **untouched** generated directories passed `10/10` (`0.83s`) and `20/20 + 2 doc-tests` (`0.43s`) with official tests unmodified (`regrade_audit` preserved inside the JSON).

---

## 2b. Turn-0 Overhead Probe (`"Reply with exactly OK."`, `/tmp`)

Measured directly via `turn0-reply-ok-probe.json` ([`turn0-reply-ok-probe.json`](../bench/results/turn0-reply-ok-probe.json)):

| Harness | Model | Stripped (`MCPs / user settings off`) | Default Config |
| :--- | :--- | ---: | ---: |
| Codex CLI (`0.177.4`) | `gpt-6.1-terra` | 19,509 tok | 21,743 tok |
| Codex CLI (`0.179.0`) | `gpt-6.3-astra` | 17,952 tok | — |
| Claude Code (`2.1.346`) | `sonnet` | 18,986 tok | 33,406 tok |
| Claude Code (`2.1.353`) | `sonnet` | 20,427 tok | — |
| Aether (`0.1.0` `311bfa9`, `wrap-claude` 1-tool) | `sonnet` | **1,407 tok** (`2` + `1,405` cache write) | **1,407 tok** |
| Aether (`0.1.0` `311bfa9`, OpenAI OAuth) | `gpt-6.3-astra` | **202 tok** (`1-tool exec`) | **202 tok** |
| Aether (`0.1.0` `311bfa9`, Anthropic BYOK) | `claude-sonnet-5-5` | **649 tok** (`4` + `645` cache write) | **649 tok** |
| Aether (`v0.1.0` 3-tool, OpenAI OAuth) | `gpt-6.1-terra` | **476 tok** (`538` est.) | **476 tok** |
| Aether (`v0.1.0` 3-tool, Anthropic BYOK) | `claude-sonnet-5-5` | **1,271 tok** | **1,271 tok** |

---

## 3. Claude `claude-sonnet-5-5`: 3-Way Comparison (`36 Controlled Runs · 12-Task Subset`)

| Engine (12 Tasks) | Pass | Turns | Wall Time | Avg Peak RSS | Total Input | Uncached Input (`raw+cc`) | `raw_in` | Output | Est. API-Equiv Cost (`$3/$3.75/$0.30/$15`) | Raw JSON |
| :--- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| Stock Claude Code (`2.1.353`) | **12/12** | 41 | 172.98s | 158.50 MB | 907,583 | 129,344 | 82 | 18,139 | `$0.9905` (CLI est. `$0.7764`) | [`stock`](../bench/results/polyglot-claude-sonnet-stock.json) |
| **Aether Wrapper (`wrap-claude`, `311bfa9`)** | **12/12** | **39** | **148.17s (1.17x↑)** | 163.93 MB | **127,911 (7.10x↓)** | **44,916 (2.88x↓)** | **78** | **16,427** | **`$0.4397` (2.25x↓, CLI est. `$0.3521`)** | [`wrap`](../bench/results/polyglot-claude-sonnet-aether.json) |
| **Aether Native (`aether run`, `311bfa9`)** | **12/12** | 44 | 173.41s | **81.67 MB (1.94x↓)** | **147,589 (6.15x↓)** | **52,254 (2.48x↓)** | 112 | 20,366 | **`$0.5300` (1.87x↓)** | [`native`](../bench/results/polyglot-claude-sonnet-aether-native.json) |

Notice:
- Claude Code ran under a Claude Max subscription (not direct pay-as-you-go billing), so both Claude Code's reported `cost_usd` (`$0.7764` / `$0.3521`) and the unified public Sonnet API list-rate math (`$3 / $3.75 / $0.30 / $15` per 1M tokens) are **normalized API-equivalent estimates**, not actual invoiced charges. Under the identical list rate, `aether wrap-claude` reduces estimated input cost by **73.1%** (`$0.7185 -> $0.1933`) and estimated total cost by **55.6%**.
- Output generation cost (`17.3K–21.7K` tokens at `$15/1M` ≈ `$0.26–$0.33`) is model-intrinsic code synthesis that no harness compresses away; the harness drives the **input & system prompt waste** to near zero.

---

## 4. Google Gemini CLI (`0.73.0`) Status Record

- Saved in [`bench/results/polyglot-gemini-cli-status.json`](../bench/results/polyglot-gemini-cli-status.json): official browser Google OAuth (`oauth-personal`) completed, but Google's backend rejected individual client calls (`This client is no longer supported for Gemini Code Assist for individuals` without `GOOGLE_CLOUD_PROJECT` or `GEMINI_API_KEY`). Consequently `0` benchmark runs were executed.

---

## 5. Reproduce Locally

```sh
python3 bench/render_charts.py
python3 bench/run_polyglot_bench.py --compare
python3 bench/run_claude_bench.py --compare --model sonnet
./target/release/aether bench
```
