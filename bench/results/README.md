# Raw Benchmark Records (`bench/results/`)

Every raw JSON task log from the **108 controlled runs** reported in Aether's README and GitHub Pages is committed here (sanitized only to scrub local home directory strings).

## Hardware & Environment
- **Host**: Apple Mac mini (16 GB unified memory), macOS
- **Upstream Suite**: [`Aider-AI/polyglot-benchmark`](https://github.com/Aider-AI/polyglot-benchmark) pinned at commit `7e0611e77b54e2dea774cdc0aa00cf9f7ed6144f`
- **Selected Exercises (12 tasks across 3 languages)**:
  - **Rust (4)**: `forth`, `doubly-linked-list`, `parallel-letter-frequency`, `react` (`cargo test -- --include-ignored`)
  - **Go (4)**: `paasio`, `tree-building`, `react`, `forth` (`go test ./...`)
  - **Python (4)**: `sgf-parsing`, `rest-api`, `zebra-puzzle`, `react` (`python3 -m unittest discover -s . -p "*_test.py"`)
- **Fairness & Anti-Cheating Controls**:
  - `.meta/` (reference solutions) deleted from every workspace prior to starting either harness.
  - Pristine upstream test suites (`files.test` + `files.invalidator`) restored immediately prior to grading.
  - Personal MCP servers, user memories, and custom user setting sources stripped on Codex CLI (`features.memories=false`, `-c mcp_servers.<name>.enabled=false`) and Claude Code (`--setting-sources "" --strict-mcp-config --no-chrome --no-session-persistence`).
  - Identical reasoning effort (`medium`) and priority/fast inference tiers matched where supported.

---

## 1. OpenAI Models: Codex CLI (`0.177.4` / `0.179.0`) vs Aether Direct OAuth (`72 runs`)

| Model | Codex CLI Raw JSON | Aether Raw JSON | Result Summary |
|---|---|---|---|
| `gpt-6.1-terra` | [`polyglot-gpt-6.1-terra-codex.json`](./polyglot-gpt-6.1-terra-codex.json) | [`polyglot-gpt-6.1-terra-aether.json`](./polyglot-gpt-6.1-terra-aether.json) | **12/12 vs 12/12**, `10.98x` fewer input tokens, `6.24x` lower RSS, `1.62x` faster |
| `gpt-6.2-sol` | [`polyglot-gpt-6.2-sol-codex.json`](./polyglot-gpt-6.2-sol-codex.json) | [`polyglot-gpt-6.2-sol-aether.json`](./polyglot-gpt-6.2-sol-aether.json) | **12/12 vs 12/12*** (`10/12` initial + `2` untouched re-grades), `11.23x` fewer input tokens, `8.99x` lower RSS, `1.76x` faster |
| `gpt-6.3-astra` | [`polyglot-gpt-6.3-astra-codex.json`](./polyglot-gpt-6.3-astra-codex.json) | [`polyglot-gpt-6.3-astra-aether.json`](./polyglot-gpt-6.3-astra-aether.json) | **12/12 vs 12/12** (`codex-cli 0.179.0` vs `aether 0.1.0 (311bfa9)`, interleaved AB/BA), `12.35x` fewer input tokens (`3.12x` fewer uncached), `4.29x` lower RSS (`19.7x` on Python), `1.32x` faster (12/12 task sweep) |

### Direct Turn-0 `"Reply with exactly OK."` Probe Record
- [`turn0-reply-ok-probe.json`](./turn0-reply-ok-probe.json): Stripped `Codex CLI` (`17,952`–`19,509` tok) & stripped `Claude Code` (`18,986` tok; `33,406` tok with default user settings) vs `Aether 311bfa9` (`202` API tok OpenAI `gpt-6.3-astra`, `649` API tok Anthropic `claude-sonnet-5-5`; `v0.1.0` 3-tool build: `476` OpenAI / `1,271` Anthropic).

### Transparent Audit Note on `gpt-6.2-sol` Rust Re-grade
In the initial automated run of `polyglot-gpt-6.2-sol-aether.json`, two Rust tasks (`rust_parallel_letter_frequency`, `rust_react`) were initially logged as `GRADE_TIMEOUT after 60s` during `Compiling ...` — not due to model or Aether bugs, but because:
1. `gpt-6.2-sol` had already passed all tests inside Aether and then ran `rm -rf .bench-target Cargo.lock` to keep `git status` clean.
2. When the grader re-compiled from scratch, the host's local `~/.local/bin/cargo` wrapper (`MAC_BUILD_GATE` + `bolt`) queued behind another unrelated terminal build and exceeded the 60s grading cap.
3. Re-grading the **exact untouched workspace directories** directly with `rustup` `cargo` (`MAC_BUILD_GATE=off BOLT=off`, zero code or test edits) passed immediately:
   - `rust_parallel_letter_frequency`: **10/10 passed** in `0.83s`
   - `rust_react`: **20/20 + 2 doc-tests passed** in `0.43s`

Both tasks include a full `regrade_audit` object inside [`polyglot-gpt-6.2-sol-aether.json`](./polyglot-gpt-6.2-sol-aether.json), and `bench/run_polyglot_bench.py` now sets `MAC_BUILD_GATE=off BOLT=off` automatically.

---

## 2. Anthropic `claude-sonnet-5-5`: 3-Way Comparison (`36 runs`)

| Engine | Raw JSON | Pass | Wall | Avg Peak RSS | Total Input | Uncached Input | Est. API-Equiv Cost (`$3/$3.75/$0.30/$15`) |
|---|---|---:|---:|---:|---:|---:|---:|
| Stock Claude Code (`2.1.346`) | [`polyglot-claude-sonnet-stock.json`](./polyglot-claude-sonnet-stock.json) | **12/12** | 171.25s | 206.12 MB | 846,338 | 123,753 | `$0.9599` (CLI est. `$0.7532`) |
| Aether Wrapper (`aether wrap-claude`) | [`polyglot-claude-sonnet-aether.json`](./polyglot-claude-sonnet-aether.json) | **12/12** | 202.92s | 191.95 MB | **158,414 (5.34x↓)** | **44,929 (2.75x↓)** | **`$0.4616` (2.08x↓, -51.9%)** (CLI est. `$0.3637`) |
| Aether Native Rust (`aether run`) | [`polyglot-claude-sonnet-aether-native.json`](./polyglot-claude-sonnet-aether-native.json) | **12/12** | 249.70s* | **80.72 MB (2.55x↓)** | 202,926 (4.17x↓) | 52,949 (2.34x↓) | `$0.5685` (1.69x↓, -40.8%) |

- **Cost normalization disclosure (estimate, not invoiced billing):** `stock` and `wrap-claude` executed via a Claude Max subscription rather than pay-as-you-go billing, so both reported internal CLI `cost_usd` (`$0.7532 -> $0.3637`, -51.7%) and public list-rate (`$3 / $3.75 / $0.30 / $15` per 1M tokens) normalized totals (`$0.9599 -> $0.4616`, -51.9%) are **API-equivalent cost estimates**, not actual invoices. Under the identical list rate, `aether wrap-claude` cuts normalized input cost by **70.3%** (`$0.6808 -> $0.2025`).
- **Fixed rolling cache**: After fixing an off-by-one cache breakpoint (`messages.len() - 2` -> `messages.len().checked_sub(1)`) and marking the last tool definition `ephemeral`, uncached raw input across 51 turns dropped from `35,071` tokens to `126` tokens (`278x` reduction). Python tasks ran at **`21.0–21.4 MB` peak RSS** (`~9.5x` lower than Stock Claude Code).
- `*` Includes 429 API backoff waiting inside `go_tree_building` (`103.77s`, `11` turns); median latency on clean tasks matches or beats Stock Claude Code (e.g., `python_zebra_puzzle` `6.44s` vs `8.55s`, `go_paasio` `8.50s` vs `15.50s`).

---

## 3. Google Gemini CLI (`0.73.0`) Status Record

- Record: [`polyglot-gemini-cli-status.json`](./polyglot-gemini-cli-status.json)
- Official browser Google OAuth (`oauth-personal`) completed cleanly, after which Google's backend rejected individual client requests with:
  > `This client is no longer supported for Gemini Code Assist for individuals. To continue using Gemini, please migrate to the Antigravity suite of products: https://antigravity.google`
- Consequently `0` benchmark runs were executed against `gemini-cli`. Per Aether's security policy, first-party IDE credentials were never read or spoofed. Native `GoogleGenAi` SSE streaming & `<= 18 MB` `video/mp4` `inlineData` support remain implemented and unit-tested for BYOK `GEMINI_API_KEY` or `GOOGLE_CLOUD_PROJECT` users.
